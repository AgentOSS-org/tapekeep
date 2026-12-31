use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tapekeep_redact::RedactionPolicy;
use tapekeep_schema::{
    BatchEnvelope, EventKind, EventRecord, MAX_BATCH_BYTES, SessionUpsert, zstd_decompress_bounded,
};
use tapekeep_spool::{Answer, Collector, Limits};
use tempfile::{TempDir, tempdir};

const CRC_OF_200_000_RECORDS: u32 = 0x3218_ffa0;
const JSON: &str = "Content-Type: application/json\r\n";
const PROTOBUF: &str = "Content-Type: application/x-protobuf\r\n";
const PROTOBUF_GZIP: &str = "Content-Type: application/x-protobuf\r\nContent-Encoding: gzip\r\n";

struct Rig {
    home: TempDir,
    receiver: OtlpReceiver,
    addr: SocketAddr,
}

#[derive(Default)]
struct Stored {
    sessions: BTreeMap<String, SessionUpsert>,
    events: Vec<EventRecord>,
}

fn sample(name: &str) -> Vec<u8> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/otlp");
    std::fs::read(format!("{dir}/{name}")).unwrap()
}

async fn rig(allowed: Option<&[&str]>) -> Rig {
    rig_in(tempdir().unwrap(), allowed).await
}

async fn rig_in(home: TempDir, allowed: Option<&[&str]>) -> Rig {
    let queue = Queue::open(&home.path().join("state"), Limits::default());
    let mut discovery = DiscoveryConfig::from_env();
    discovery.home_dir = home.path().to_path_buf();
    discovery.claude_config_dir = None;
    discovery.codex_home = None;
    let receiver = OtlpReceiver {
        client_id: "cli_test".into(),
        host_label: "devbox".into(),
        settings: Arc::new(Mutex::new(CaptureSettings {
            namespace: "ns".into(),
            send_from: None,
            server: "http://archive".into(),
            allowed_repos: allowed.map(|a| a.iter().map(ToString::to_string).collect()),
            discovery,
        })),
        redactor: Arc::new(Redactor::compile(&RedactionPolicy::default(), [9u8; 32]).unwrap()),
        queue: Arc::new(Mutex::new(queue.unwrap())),
        memory: Arc::default(),
    };
    let listening = listen(Some("127.0.0.1:0".parse().unwrap())).await;
    let listening = listening.unwrap().unwrap();
    let addr = listening.address;
    tokio::spawn(serve_otlp_loopback(listening, receiver.clone()));
    Rig {
        home,
        receiver,
        addr,
    }
}

impl Rig {
    async fn send(&self, path: &str, headers: &str, body: &[u8]) -> (String, Vec<u8>) {
        let mut conn = TcpStream::connect(self.addr).await.unwrap();
        let head = format!("POST {path} HTTP/1.1\r\nHost: localhost:4318\r\n{headers}\r\n");
        conn.write_all(&[head.as_bytes(), body].concat())
            .await
            .unwrap();
        let mut answer = Vec::new();
        conn.read_to_end(&mut answer).await.unwrap();
        let end = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body = answer.split_off(end + 4);
        (String::from_utf8(answer).unwrap(), body)
    }

    async fn post(&self, path: &str, headers: &str, body: &[u8]) -> String {
        let headers = format!("{headers}Content-Length: {}\r\n", body.len());
        let (head, body) = self.send(path, &headers, body).await;
        format!("{head}\r\n\r\n{}", String::from_utf8_lossy(&body))
    }

    async fn post_ok(&self, path: &str, headers: &str, body: &[u8]) -> String {
        let answer = self.post(path, headers, body).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        answer
    }

    fn stored(&self) -> Stored {
        let sent = self.uploads();
        let uids: HashSet<_> = sent.events.iter().map(|e| &e.event_uid).collect();
        assert_eq!(uids.len(), sent.events.len());
        sent
    }

    fn archive(&self) -> Stored {
        let mut kept = self.uploads();
        let mut uids = HashSet::new();
        kept.events.retain(|e| uids.insert(e.event_uid.clone()));
        kept
    }

    fn restart(&self) {
        self.receiver.store_waiting(Duration::ZERO).unwrap();
        self.crash();
    }

    fn crash(&self) {
        *locked(&self.receiver.memory) = Memory::default();
    }

    fn uploads(&self) -> Stored {
        let state = self.home.path().join("state");
        let uploads = Collector::open(&state, Limits::default()).unwrap();
        let mut uploads = uploads.unwrap();
        let mut out = Stored::default();
        while let Some(upload) = uploads.next_upload("http://archive", 1).unwrap() {
            let raw = zstd_decompress_bounded(&upload.payload, MAX_BATCH_BYTES, usize::MAX);
            let raw = raw.unwrap();
            let batch: BatchEnvelope = serde_json::from_slice(&raw).unwrap();
            assert!(batch.redaction_proof.checked);
            for session in batch.sessions {
                let uid = session.session_uid.clone();
                out.sessions.entry(uid).or_insert(session);
            }
            for event in batch.events {
                out.events.push(event);
            }
            uploads.settle(&upload, Answer::Accepted, 1).unwrap();
        }
        out.events.sort_by_key(|e| e.seq_num);
        out
    }
}

impl Stored {
    fn session(&self) -> &SessionUpsert {
        assert_eq!(self.sessions.len(), 1, "{:?}", self.sessions);
        self.sessions.values().next().unwrap()
    }

    fn rows(&self) -> Vec<String> {
        let row = |e: &EventRecord| {
            let call = e.tool_call.as_ref();
            let used = e.usage.as_ref();
            let used = used.map(|u| {
                let (read, write) = (u.cache_read_tokens, u.cache_write_tokens);
                format!(" {}/{}/{read}/{write}", u.input_tokens, u.output_tokens)
            });
            let text: String = e.text_body.chars().take(60).collect();
            let name = call.map(|c| format!(" {}", c.tool_name));
            format!(
                "{:?}{}{} {}",
                e.event_kind,
                name.unwrap_or_default(),
                used.unwrap_or_default(),
                text.replace('\n', "|"),
            )
        };
        self.events.iter().map(row).collect()
    }
}

fn logs(records: &[Value]) -> Vec<u8> {
    let resource = json!({ "attributes": [attr("service.name", "my-agent")] });
    let scope = json!({ "scope": { "name": "x" }, "logRecords": records });
    let doc = json!({ "resourceLogs": [{ "resource": resource, "scopeLogs": [scope] }] });
    doc.to_string().into_bytes()
}

fn spans(records: &[Value]) -> Vec<u8> {
    let resource = json!({ "attributes": [
        attr("service.name", "my-agent"),
        attr("vcs.repository.url.full", "https://github.com/acme/alpha.git"),
    ] });
    let scope = json!({ "scope": { "name": "x" }, "spans": records });
    let doc = json!({ "resourceSpans": [{ "resource": resource, "scopeSpans": [scope] }] });
    doc.to_string().into_bytes()
}

fn attr(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

fn numbered(key: &str, value: i64) -> Value {
    json!({ "key": key, "value": { "intValue": value.to_string() } })
}

async fn post_samples(rig: &Rig, headers: &str, names: &[&str]) {
    for name in names {
        rig.post_ok("/v1/logs", headers, &sample(name)).await;
    }
}

const CLAUDE_JSON: &[&str] = &[
    "claude-code-2.1.355/1.json",
    "claude-code-2.1.355/2.json",
    "claude-code-2.1.355/3.json",
    "claude-code-2.1.355/4.json",
];
const CLAUDE_PROTOBUF: &[&str] = &[
    "claude-code-2.1.355/1.pb.gz",
    "claude-code-2.1.355/2.pb.gz",
    "claude-code-2.1.355/3.pb.gz",
    "claude-code-2.1.355/4.pb.gz",
];
const CODEX: &[&str] = &["codex-0.179.0/1.pb", "codex-0.179.0/2.pb"];

const CLAUDE_ROWS: &[&str] = &[
    "UserMsg Probe one: which files are here?|Second line with ünïcode ✓ ",
    "Usage 1007/21/301/51 ",
    "AssistantMsg Step 1 for one: let me look ✓",
    r#"ToolCall Bash Bash({"command":"echo platypus-one","description":"Run it"})"#,
    "ToolResult Bash (Claude Code does not send the output)",
    "Usage 1014/22/302/52 ",
    r#"ToolCall Bash Bash({"command":"ls /missing-heron-one","description":"Run i"#,
    "Error Bash Shell command failed",
    "Usage 1021/23/303/53 ",
    "AssistantMsg Answer to prompt one: ✓ done, naïve café.||```sh|echo \"quote",
    "UserMsg Probe two: and now? Detail 0 of a long question. Detail 1 of",
    "Usage 1028/24/304/54 ",
    "AssistantMsg Step 1 for two: let me look ✓",
    r#"ToolCall Bash Bash({"command":"echo platypus-two","description":"Run it"})"#,
    "ToolResult Bash (Claude Code does not send the output)",
    "Usage 1035/25/305/55 ",
    r#"ToolCall Bash Bash({"command":"ls /missing-heron-two","description":"Run i"#,
    "Error Bash Shell command failed",
    "Usage 1042/26/306/56 ",
    "AssistantMsg Answer to prompt two: ✓ done, naïve café.||```sh|echo \"quote",
];

#[tokio::test]
async fn claude_codes_own_telemetry_becomes_a_session() {
    for (headers, names, id) in [
        (JSON, CLAUDE_JSON, "3b2e97aa-ff9e-4f61-9e36-c7b7fc28fc13"),
        (
            PROTOBUF_GZIP,
            CLAUDE_PROTOBUF,
            "cbb9cbda-efad-4165-ae36-9783e08cc926",
        ),
    ] {
        let rig = rig(Some(&["github.com/acme/alpha"])).await;
        post_samples(&rig, headers, names).await;
        let stored = rig.stored();
        let session = stored.session();
        assert_eq!(session.harness, HarnessKind::ClaudeCode);
        assert_eq!(session.external_session_id, id);
        assert_eq!(session.repo_slug.as_deref(), Some("github.com/acme/alpha"));
        let title = session.title.as_deref().unwrap();
        assert!(title.starts_with("Probe one: which files are here? Second line"));
        assert!(!session.title_from_tool);
        assert_eq!(stored.events[0].occurred_at, session.started_at);
        assert!(
            session
                .started_at
                .to_rfc3339()
                .starts_with("2026-12-22T16:40:")
        );
        assert_eq!(stored.rows(), CLAUDE_ROWS);
        let models = stored.events.iter().filter_map(|e| e.model.as_deref());
        assert!(models.into_iter().all(|m| m == "claude-opus-5-6"));

        post_samples(&rig, headers, names).await;
        assert!(rig.stored().events.is_empty(), "a repeated batch");
    }
}

#[tokio::test]
async fn codexs_own_telemetry_becomes_a_session() {
    let rig = rig(None).await;
    post_samples(&rig, PROTOBUF, CODEX).await;
    let stored = rig.stored();
    let session = stored.session();
    assert_eq!(session.harness, HarnessKind::Codex);
    let id = "01a29ea0-a71d-7602-8544-ad2cce8611e8";
    assert_eq!(session.external_session_id, id);
    assert_eq!(session.primary_model.as_deref(), Some("mock-model"));
    let started = session.started_at.to_rfc3339();
    assert!(started.starts_with("2026-12-22T16:40:58.479"), "{started}");
    let rows = stored.rows();
    assert_eq!(
        rows[..5],
        [
            "UserMsg Probe one: which files are here?|Second line with ünïcode ✓ ",
            "Usage 1007/21/301/0 ",
            r#"ToolCall exec_command exec_command({"cmd":"echo platypus-one"})"#,
            "ToolResult exec_command Chunk ID: 6a1679|Wall time: 0.0000 seconds|Process exited wi",
            "Usage 1014/22/302/0 ",
        ]
    );
    let count = |kind| {
        stored
            .events
            .iter()
            .filter(|e| e.event_kind == kind)
            .count()
    };
    let kinds = [
        EventKind::UserMsg,
        EventKind::Usage,
        EventKind::ToolCall,
        EventKind::ToolResult,
        EventKind::Error,
    ];
    assert_eq!(kinds.map(count), [2, 6, 4, 2, 2]);
    assert_eq!(rows.len(), 16);
    let failed = stored.events.iter().filter_map(|e| e.tool_call.as_ref());
    let codes: Vec<_> = failed.filter_map(|c| c.exit_code).collect();
    assert_eq!(codes, [0, 2, 0, 2]);
}

#[tokio::test]
async fn gemini_clis_own_telemetry_becomes_a_session() {
    let rig = rig(None).await;
    for n in 1..=4 {
        let name = format!("gemini-cli-0.74.1/{n}.json");
        rig.post_ok("/v1/logs", JSON, &sample(&name)).await;
    }
    let stored = rig.stored();
    let session = stored.session();
    assert_eq!(session.harness, HarnessKind::GeminiCli);
    let id = "82be07c4-9b00-4ba9-82c1-aae7483f59d4";
    assert_eq!(session.external_session_id, id);
    assert_eq!(
        stored.rows()[..7],
        [
            "UserMsg Probe one: which files are here?|Second line with ünïcode ✓ ",
            "AssistantMsg 1007/21/301/0 Step 1 for one: let me look ✓",
            r#"ToolCall run_shell_command run_shell_command({"command":"echo platypus-one","descriptio"#,
            "ToolResult run_shell_command (output not taken from Gemini CLI's telemetry)",
            "Usage 1014/22/302/0 ",
            r#"ToolCall run_shell_command run_shell_command({"command":"ls /missing-heron-one","descri"#,
            "ToolResult run_shell_command (output not taken from Gemini CLI's telemetry)",
        ]
    );
    assert_eq!(stored.events.len(), 16);
}

#[tokio::test]
async fn text_that_was_not_sent_is_named_with_the_switch_that_sends_it() {
    let rig = rig(None).await;
    for n in 1..=4 {
        let name = format!("claude-code-2.1.355-plain/{n}.json");
        rig.post_ok("/v1/logs", JSON, &sample(&name)).await;
    }
    let rows = rig.stored().rows();
    assert_eq!(rows.len(), 20, "{rows:#?}");
    let names = |text: &str| rows.iter().filter(|r| r.contains(text)).count();
    assert_eq!(names("set OTEL_LOG_USER_PRO"), 2, "{rows:#?}");
    assert_eq!(names("set OTEL_LOG_ASSISTANT"), 4, "{rows:#?}");
    assert_eq!(names("<REDACTED>"), 0);
}

#[tokio::test]
async fn records_sent_one_by_one_give_the_same_session() {
    let rig = rig(None).await;
    for name in CLAUDE_JSON {
        let doc: Value = serde_json::from_slice(&sample(name)).unwrap();
        let group = &doc["resourceLogs"][0];
        let scope = &group["scopeLogs"][0];
        for record in scope["logRecords"].as_array().unwrap() {
            let mut one = group.clone();
            one["scopeLogs"] = json!([{ "scope": scope["scope"], "logRecords": [record] }]);
            let one = json!({ "resourceLogs": [one] }).to_string();
            rig.post_ok("/v1/logs", JSON, one.as_bytes()).await;
        }
    }
    let mut rows = rig.stored().rows();
    let mut wanted = CLAUDE_ROWS.to_vec();
    rows.sort();
    wanted.sort_unstable();
    assert_eq!(rows, wanted);
}

#[tokio::test]
async fn a_session_with_a_log_file_is_left_to_the_log_file() {
    for (dir, file, headers, names) in [
        (
            ".claude/projects/-work-alpha",
            "3b2e97aa-ff9e-4f61-9e36-c7b7fc28fc13.jsonl",
            JSON,
            CLAUDE_JSON,
        ),
        (
            ".codex/sessions/2026/12/22",
            "rollout-2026-12-22T16-40-58-01a29ea0-a71d-7602-8544-ad2cce8611e8.jsonl",
            PROTOBUF,
            CODEX,
        ),
    ] {
        let rig = rig(None).await;
        let dir = rig.home.path().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), "{}\n").unwrap();
        for name in names {
            let answer = rig.post_ok("/v1/logs", headers, &sample(name)).await;
            assert!(answer.contains("from its log file"), "{answer}");
        }
        assert!(rig.stored().events.is_empty());

        std::fs::remove_file(dir.join(file)).unwrap();
        post_samples(&rig, headers, names).await;
        assert!(rig.stored().events.is_empty(), "the log was read before");
    }
}

#[tokio::test]
async fn telemetry_that_came_first_keeps_its_session() {
    let rig = rig(None).await;
    post_samples(&rig, PROTOBUF, &CODEX[..1]).await;
    let ids = rig.receiver.queue.lock().unwrap().imported_session_ids();
    assert_eq!(ids.unwrap(), ["01a29ea0-a71d-7602-8544-ad2cce8611e8"]);
    let first = rig.stored().events.len();

    let dir = rig.home.path().join(".codex/sessions/2026/12/22");
    std::fs::create_dir_all(&dir).unwrap();
    let file = "rollout-2026-12-22T16-40-58-01a29ea0-a71d-7602-8544-ad2cce8611e8.jsonl";
    std::fs::write(dir.join(file), "{}\n").unwrap();
    post_samples(&rig, PROTOBUF, &CODEX[1..]).await;
    assert_eq!(first + rig.stored().events.len(), 16);
}

fn chat(span: &str, trace: &str, start: u64, input: &Value, output: &Value) -> Value {
    let mut cached = numbered("gen_ai.usage.cache_read.input_tokens", 40);
    if start == 1 {
        cached = numbered("gen_ai.usage.cache_read.input_tokens", 0);
    }
    json!({
        "traceId": trace, "spanId": span, "name": "chat gpt-6", "kind": 3,
        "startTimeUnixNano": format!("{}", 1_800_000_000_000_000_000 + start * 1_000_000_000),
        "endTimeUnixNano": format!("{}", 1_800_000_000_500_000_000 + start * 1_000_000_000),
        "attributes": [
            attr("gen_ai.operation.name", "chat"),
            attr("gen_ai.conversation.id", "conv-1"),
            attr("gen_ai.request.model", "gpt-6"),
            numbered("gen_ai.usage.input_tokens", 100),
            numbered("gen_ai.usage.output_tokens", 7),
            cached,
            attr("gen_ai.input.messages", &input.to_string()),
            attr("gen_ai.output.messages", &output.to_string()),
        ],
    })
}

fn said(role: &str, text: &str) -> Value {
    json!({ "role": role, "parts": [{ "type": "text", "content": text }] })
}

#[tokio::test]
async fn standard_genai_spans_become_a_session_and_repeated_history_is_stored_once() {
    let call = json!({ "role": "assistant", "parts": [
        { "type": "reasoning", "content": "I need the list" },
        { "type": "tool_call", "id": "c1", "name": "shell", "arguments": { "command": "ls" } },
    ] });
    let found = json!({ "role": "tool", "parts": [
        { "type": "tool_call_response", "id": "c1", "response": "a.txt" },
    ] });
    let (go, done) = (said("user", "continue"), said("assistant", "Done"));
    let tool = json!({
        "traceId": "t1", "spanId": "s2", "name": "execute_tool shell", "kind": 1,
        "startTimeUnixNano": "1800000002000000000", "endTimeUnixNano": "1800000002250000000",
        "attributes": [
            attr("gen_ai.operation.name", "execute_tool"),
            attr("gen_ai.tool.name", "shell"),
            attr("gen_ai.tool.call.id", "c1"),
            attr("gen_ai.tool.call.arguments", r#"{"command":"ls"}"#),
            attr("gen_ai.tool.call.result", "a.txt"),
        ],
    });
    let agent = |span: &str, trace: &str, start: u64| {
        let mut agent = chat(span, trace, start, &json!([go]), &json!([done]));
        agent["kind"] = 1.into();
        let end = 1_800_000_002_600_000_000 + start * 1_000_000_000;
        agent["endTimeUnixNano"] = end.to_string().into();
        agent["attributes"][0] = attr("gen_ai.operation.name", "invoke_agent");
        agent
    };
    let spans_sent = [
        chat("s1", "t1", 1, &json!([go]), &json!([call])),
        tool,
        chat("s3", "t1", 3, &json!([go, call, found]), &json!([done])),
        agent("s0", "t1", 1),
        chat(
            "s4",
            "t2",
            5,
            &json!([go, call, found, done, go]),
            &json!([done]),
        ),
        agent("s9", "t2", 5),
    ];
    let wanted = [
        "UserMsg continue",
        "Thinking I need the list",
        r#"ToolCall shell shell({"command":"ls"})"#,
        "Usage 100/7/0/0 ",
        "ToolResult shell a.txt",
        "AssistantMsg Done",
        "Usage 60/7/40/0 ",
        "UserMsg continue",
        "AssistantMsg Done",
        "Usage 60/7/40/0 ",
    ];
    let whole = rig(Some(&["github.com/acme/alpha"])).await;
    whole.post_ok("/v1/traces", JSON, &spans(&spans_sent)).await;
    let stored = whole.stored();
    assert_eq!(stored.rows(), wanted);
    let session = stored.session();
    assert_eq!(session.harness, HarnessKind::Otlp);
    assert_eq!(session.external_session_id, "conv-1");
    assert_eq!(session.primary_model.as_deref(), Some("gpt-6"));

    let split = rig(None).await;
    for _ in 0..2 {
        for span in &spans_sent {
            let one = spans(std::slice::from_ref(span));
            split.post_ok("/v1/traces", JSON, &one).await;
        }
    }
    assert_eq!(split.stored().rows(), wanted);
}

#[tokio::test]
async fn standard_genai_log_events_become_a_session() {
    let event = |name: &str, second: u64, body: Value| {
        json!({
            "observedTimeUnixNano": format!("{}", (1_800_000_000 + second) * 1_000_000_000),
            "eventName": name, "traceId": "t1", "spanId": "s1", "body": body,
            "attributes": [attr("gen_ai.provider.name", "x")],
        })
    };
    let fields = |pairs: Value| json!({ "kvlistValue": { "values": pairs } });
    let sent = logs(&[
        event(
            "gen_ai.system.message",
            1,
            fields(json!([attr("content", "Be kind")])),
        ),
        event(
            "gen_ai.user.message",
            1,
            fields(json!([attr("content", "Hello there")])),
        ),
        event(
            "gen_ai.choice",
            2,
            fields(json!([{ "key": "message", "value":
            fields(json!([attr("content", "Hi!"), attr("role", "assistant")])) }])),
        ),
    ]);
    let rig = rig(None).await;
    rig.post_ok("/v1/logs", JSON, &sent).await;
    let stored = rig.stored();
    assert_eq!(stored.session().external_session_id, "t1");
    let wanted = ["Meta Be kind", "UserMsg Hello there", "AssistantMsg Hi!"];
    assert_eq!(stored.rows(), wanted);
}

#[tokio::test]
async fn telemetry_of_a_repo_off_the_allowlist_is_held_back_and_the_sender_is_told() {
    let rig = rig(Some(&["github.com/acme/other"])).await;
    for (headers, name, count) in [
        (JSON, CLAUDE_JSON[1], r#""rejectedLogRecords":"#),
        (PROTOBUF, CODEX[0], "message(s) held back"),
    ] {
        let answer = rig.post_ok("/v1/logs", headers, &sample(name)).await;
        assert!(answer.contains("held back"), "{answer}");
        assert!(answer.contains(count), "{answer}");
    }
    assert!(rig.stored().events.is_empty());
}

#[tokio::test]
async fn chunked_bodies_are_read() {
    let rig = rig(None).await;
    let headers = format!("{PROTOBUF_GZIP}Transfer-Encoding: chunked\r\n");
    for name in CLAUDE_PROTOBUF {
        let mut body = Vec::new();
        for piece in sample(name).chunks(700) {
            body.extend(format!("{:x}\r\n", piece.len()).into_bytes());
            body.extend(piece);
            body.extend(b"\r\n");
        }
        body.extend(b"0\r\n\r\n");
        let (head, _) = rig.send("/v1/logs", &headers, &body).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    }
    assert_eq!(rig.stored().rows(), CLAUDE_ROWS);
}

#[tokio::test]
async fn a_damaged_chunked_body_is_refused_at_once() {
    let rig = rig(None).await;
    let headers = format!("{JSON}Transfer-Encoding: chunked\r\n");
    for body in [&b"zz\r\n{}\r\n0\r\n\r\n"[..], b"zz\r\n", b"2\r\n{}!"] {
        let sent = rig.send("/v1/logs", &headers, body);
        let answer = tokio::time::timeout(OTLP_CONN_TIMEOUT / 2, sent).await;
        let (head, body) = answer.expect("no answer before the time limit");
        assert!(head.starts_with("HTTP/1.1 400"), "{head}");
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("chunked body is damaged"), "{body}");
    }
}

#[tokio::test]
async fn a_small_request_with_very_many_records_is_refused() {
    let rig = rig(None).await;
    let records = [0x0a, 0].repeat(200_000);
    let mut body = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0];
    body.extend(miniz_oxide::deflate::compress_to_vec(&records, 6));
    // why: Python's zlib.crc32 of the same bytes, so the test does not lean on our own checksum
    body.extend(CRC_OF_200_000_RECORDS.to_le_bytes());
    body.extend(400_000u32.to_le_bytes());
    assert!(body.len() < 4096, "{}", body.len());
    for path in ["/v1/logs", "/v1/traces"] {
        let answer = rig.post(path, PROTOBUF_GZIP, &body).await;
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
        assert!(answer.contains("send smaller batches"), "{answer}");
    }
    assert!(rig.stored().events.is_empty());
}

#[tokio::test]
async fn metrics_are_answered_and_the_answer_says_they_are_not_stored() {
    let rig = rig(None).await;
    for headers in [JSON, PROTOBUF] {
        let answer = rig.post_ok("/v1/metrics", headers, b"{}").await;
        assert!(answer.contains("does not store metrics"), "{answer}");
    }
}

#[tokio::test]
async fn traces_that_repeat_the_logs_are_not_stored_and_the_answer_says_so() {
    let rig = rig(None).await;
    let span = json!({ "name": "claude_code.llm_request", "traceId": "t", "attributes": [
        attr("session.id", "s"), attr("gen_ai.operation.name", "chat"),
    ] });
    let scope = json!({ "name": "com.anthropic.claude_code.tracing" });
    let scope = json!({ "scope": scope, "spans": [span] });
    let doc = json!({ "resourceSpans": [{ "scopeSpans": [scope] }] }).to_string();
    let answer = rig.post_ok("/v1/traces", JSON, doc.as_bytes()).await;
    assert!(answer.contains("OTEL_LOGS_EXPORTER=otlp"), "{answer}");
    assert!(rig.stored().events.is_empty());
}

#[tokio::test]
async fn what_cannot_be_read_is_refused_and_not_answered_with_ok() {
    let rig = rig(None).await;
    let event = br#"{"session_id":"s","timestamp":1,"role":"user","content":"hi"}"#;
    let packed = sample(CLAUDE_PROTOBUF[0]);
    let cut = &packed[..packed.len() - 9];
    let plain = sample(CODEX[0]);
    let zeros = miniz_oxide::deflate::compress_to_vec(&vec![0; MAX_BODY_BYTES + 1], 6);
    let bomb = [&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0][..], &zeros, &[0; 8]].concat();
    let unnamed = logs(&[json!({ "attributes": [attr("gen_ai.request.model", "m")] })]);
    let grpc = "Content-Type: application/grpc\r\n";
    let brotli = "Content-Type: application/json\r\nContent-Encoding: br\r\n";
    let page = "Origin: https://example.com\r\n";
    for (path, headers, body, status, reason) in [
        ("/v1/logs", PROTOBUF, &plain[..999], "400", "not complete"),
        ("/v1/logs", PROTOBUF_GZIP, cut, "400", "damaged"),
        ("/v1/logs", PROTOBUF_GZIP, &bomb, "400", "16 MiB"),
        ("/v1/logs", grpc, b"x", "415", "not gRPC"),
        ("/v1/logs", brotli, b"x", "415", "gzip"),
        (
            "/v1/logs",
            JSON,
            b"{\"resourceLogs\":[",
            "400",
            "not complete",
        ),
        ("/v1/events", JSON, b"{\"cut", "400", "not complete"),
        ("/v1/events", page, event, "403", "only programs"),
        ("/v1/nothing", JSON, event, "404", "not found"),
        (
            "/v1/logs",
            JSON,
            &unnamed,
            "200",
            r#""rejectedLogRecords":1"#,
        ),
    ] {
        let answer = rig.post(path, headers, body).await;
        let wanted = format!("HTTP/1.1 {status}");
        assert!(answer.starts_with(&wanted), "{path} {headers}: {answer}");
        assert!(answer.contains(reason), "{path} {headers}: {answer}");
    }
    assert!(rig.stored().events.is_empty());

    rig.post_ok("/v1/events", JSON, event).await;
    assert_eq!(rig.stored().rows(), ["UserMsg hi"]);
}

#[tokio::test]
async fn a_web_page_under_another_name_is_refused() {
    let rig = rig(None).await;
    let mut conn = TcpStream::connect(rig.addr).await.unwrap();
    let request = b"POST /v1/events HTTP/1.1\r\nHost: rebound.example:4318\r\n\r\n";
    conn.write_all(request).await.unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
}

#[tokio::test]
async fn secrets_are_scrubbed_before_they_reach_the_disk() {
    let rig = rig(None).await;
    let key = format!("sk-ant-api03-{}", "z".repeat(26));
    let body = json!({ "stringValue": format!("ANTHROPIC_API_KEY={key}") });
    let record = json!({
        "timeUnixNano": "1766000000000000000", "eventName": "gen_ai.user.message",
        "body": body, "attributes": [attr("session.id", "s1")],
    });
    rig.post_ok("/v1/logs", JSON, &logs(&[record])).await;
    let event = serde_json::to_string(&rig.stored().events).unwrap();
    assert!(event.contains("REDACTED:anthropic_key"), "{event}");
    assert!(!event.contains(&key));
}

#[tokio::test]
async fn both_loopback_addresses_take_telemetry() {
    let rig = rig(None).await;
    let other = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), rig.addr.port());
    let Ok(mut conn) = TcpStream::connect(other).await else {
        assert!(TcpListener::bind("[::1]:0").await.is_err(), "IPv6 works");
        return;
    };
    let get = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n";
    conn.write_all(get).await.unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).await.unwrap();
    assert!(answer.contains("tapekeep-otlp-rx"), "{answer}");
}

#[test]
fn only_a_possible_listener_conflict_counts_as_a_taken_port() {
    assert!(port_conflict(&Error::from(ErrorKind::AddrInUse)));
    assert!(!port_conflict(&Error::from(ErrorKind::AddrNotAvailable)));
    assert!(!port_conflict(&Error::from(ErrorKind::PermissionDenied)));
    assert_eq!(
        port_conflict(&Error::from_raw_os_error(10013)),
        cfg!(windows)
    );
}

#[test]
fn rejects_non_loopback_otlp_bind_fail_closed() {
    for bad in ["0.0.0.0:4318", "127.0.0.2:4318", "[::]:4318"] {
        let refusal = validate_loopback_bind(bad.parse().unwrap()).unwrap_err();
        let refusal: CliError = refusal.downcast().unwrap();
        assert_eq!(refusal.hint, "Use `--otlp-listen 127.0.0.1:4318`.");
    }
    for good in ["127.0.0.1:4318", "[::1]:4318"] {
        assert!(validate_loopback_bind(good.parse().unwrap()).is_ok());
    }
}

fn turn(span: u64, trace: &str, input: &[Value], reply: &str) -> Vec<u8> {
    let (input, reply) = (json!(input), json!([said("assistant", reply)]));
    spans(&[chat(&format!("{span:016x}"), trace, span, &input, &reply)])
}

fn messages(stored: &Stored) -> Vec<&str> {
    let is_message = |e: &&EventRecord| e.role.is_some() && e.event_kind != EventKind::Usage;
    let events = stored.events.iter().filter(is_message);
    events.map(|e| e.text_body.as_str()).collect()
}

#[tokio::test]
async fn the_same_words_in_another_call_are_a_new_message() {
    for (traces, restarts) in [
        (["t1", "t2"], false),
        (["t1", "t2"], true),
        (["t1"; 2], true),
    ] {
        let rig = rig(None).await;
        let turns = [(1, traces[0]), (2, traces[1])]
            .map(|(n, trace)| turn(n, trace, &[said("user", "yes")], "Done."));
        for body in &turns {
            rig.post_ok("/v1/traces", JSON, body).await;
            if restarts {
                rig.restart();
            }
        }
        for body in turns.iter().rev() {
            rig.post_ok("/v1/traces", JSON, body).await;
        }
        let archive = rig.archive();
        assert_eq!(messages(&archive), ["yes", "Done.", "yes", "Done."]);
    }
}

#[tokio::test]
async fn history_sent_with_every_call_is_stored_once_also_after_a_restart() {
    let rig = rig(None).await;
    let (mut history, mut wanted, mut sent) = (Vec::new(), Vec::new(), Vec::new());
    let questions = ["continue", "go on", "and now?"].iter().cycle();
    for (n, question) in (1..=8).zip(questions) {
        history.push(said("user", question));
        let body = turn(n, &format!("t{n}"), &history, "Done.");
        rig.post_ok("/v1/traces", JSON, &body).await;
        sent.push(body);
        history.push(said("assistant", "Done."));
        wanted.extend([*question, "Done."]);
        if n % 3 == 0 {
            rig.restart();
        }
    }
    for body in sent.iter().rev().chain(&sent) {
        rig.post_ok("/v1/traces", JSON, body).await;
    }
    assert_eq!(messages(&rig.archive()), wanted);
}

#[tokio::test]
async fn a_shortened_history_does_not_hide_a_new_question() {
    let rig = rig(None).await;
    let (go, done) = (said("user", "continue"), said("assistant", "Done."));
    let first = [go.clone()];
    let shortened = [done, go];
    rig.post_ok("/v1/traces", JSON, &turn(1, "t1", &first, "Done."))
        .await;
    rig.post_ok("/v1/traces", JSON, &turn(2, "t2", &shortened, "All of it."))
        .await;
    let archive = rig.archive();
    assert_eq!(
        messages(&archive),
        ["continue", "Done.", "continue", "All of it."]
    );
}

fn asked(command: &str) -> Value {
    json!({ "role": "assistant", "parts": [{ "type": "tool_call", "id": "call_0",
        "name": "shell", "arguments": { "command": command } }] })
}

fn found(text: &str) -> Value {
    json!({ "role": "tool", "parts": [
        { "type": "tool_call_response", "id": "call_0", "response": text }] })
}

#[tokio::test]
async fn unknown_messages_in_a_history_are_stored_once() {
    let rig = rig(None).await;
    let go = said("user", "go on");
    let first = [go.clone()];
    let summary = said("user", "Summary: the parser is fixed");
    let understood = said("assistant", "Understood");
    let (ls, files) = (asked("ls"), found("a.txt"));
    let (pwd, place) = (asked("pwd"), found("/work"));
    let done = said("assistant", "Done.");
    let shortened = [summary, understood, pwd, place, ls, files, done, go];
    let longer = [
        &shortened[..],
        &[said("assistant", "All of it."), said("user", "thanks")],
    ];
    let sent = [
        turn(
            1,
            "t1",
            &[said("user", "list"), asked("ls"), found("a.txt")],
            "One file.",
        ),
        turn(2, "t2", &first, "Done."),
        turn(3, "t3", &shortened, "All of it."),
        turn(4, "t4", &longer.concat(), "Welcome."),
    ];
    for body in sent.iter().chain(&sent) {
        rig.post_ok("/v1/traces", JSON, body).await;
        rig.restart();
    }
    let archive = rig.archive();
    let mut texts = messages(&archive);
    texts.sort_unstable();
    let mut wanted = vec![
        "list",
        r#"shell({"command":"ls"})"#,
        "a.txt",
        "One file.",
        "go on",
        "Done.",
        "Summary: the parser is fixed",
        "Understood",
        r#"shell({"command":"pwd"})"#,
        "/work",
        "go on",
        "All of it.",
        "thanks",
        "Welcome.",
    ];
    wanted.sort_unstable();
    assert_eq!(texts, wanted);
}

#[tokio::test]
async fn one_call_id_in_two_turns_is_two_calls_with_their_own_results() {
    let rig = rig(None).await;
    let tool = |n: u64, trace: &str, command: &str, result: &str| {
        let mut tool = chat(&format!("a{n}"), trace, n, &json!([]), &json!([]));
        tool["attributes"] = json!([
            attr("gen_ai.operation.name", "execute_tool"),
            attr("gen_ai.conversation.id", "conv-1"),
            attr("gen_ai.tool.name", "shell"),
            attr("gen_ai.tool.call.id", "call_0"),
            attr(
                "gen_ai.tool.call.arguments",
                &json!({ "command": command }).to_string()
            ),
            attr("gen_ai.tool.call.result", result),
        ]);
        tool
    };
    let go = said("user", "go");
    let sent = [
        chat("s1", "t1", 1, &json!([go]), &json!([asked("ls")])),
        tool(2, "t1", "ls", "a.txt"),
        chat(
            "s3",
            "t1",
            3,
            &json!([go, asked("ls"), found("a.txt")]),
            &json!([asked("pwd")]),
        ),
        tool(4, "t2", "pwd", "/work"),
    ];
    for span in sent.iter().chain(&sent) {
        rig.post_ok("/v1/traces", JSON, &spans(std::slice::from_ref(span)))
            .await;
        rig.restart();
    }
    let archive = rig.archive();
    let calls = archive.events.iter().filter_map(|e| {
        let call = e.tool_call.as_ref()?;
        Some((e.text_body.as_str(), call.call_id.as_deref()?))
    });
    let calls: Vec<_> = calls.collect();
    let wanted = [
        (r#"shell({"command":"ls"})"#, "call_0"),
        ("a.txt", "call_0"),
        (r#"shell({"command":"pwd"})"#, "call_0#2"),
        ("/work", "call_0#2"),
    ];
    assert_eq!(calls, wanted);
}

#[tokio::test]
async fn a_result_that_is_sent_again_stays_with_its_call() {
    let rig = rig(None).await;
    let mut history = vec![said("user", "go")];
    for (n, command) in (1..).zip(["ls", "pwd", "id"]) {
        let call = asked(command);
        let body = chat(&format!("s{n}"), "t1", n, &json!(history), &json!([call]));
        rig.post_ok("/v1/traces", JSON, &spans(&[body])).await;
        rig.restart();
        history.extend([call, found(&format!("out of {command}"))]);
    }
    let last = chat(
        "s9",
        "t1",
        9,
        &json!(history),
        &json!([said("assistant", "end")]),
    );
    for _ in 0..2 {
        rig.post_ok("/v1/traces", JSON, &spans(std::slice::from_ref(&last)))
            .await;
        rig.restart();
    }
    let sent = rig.uploads();
    let results = sent.events.iter().filter_map(|e| {
        let call = e.tool_call.as_ref()?.call_id.as_deref()?;
        (e.event_kind == EventKind::ToolResult).then_some((e.text_body.as_str(), call))
    });
    let results: BTreeSet<_> = results.collect();
    let wanted = [
        ("out of id", "call_0#3"),
        ("out of ls", "call_0"),
        ("out of pwd", "call_0#2"),
    ];
    assert_eq!(results, BTreeSet::from(wanted));
}

#[tokio::test]
async fn a_command_that_runs_again_keeps_its_own_result() {
    let old = [said("user", "before"), said("assistant", "ok")];
    for (outputs, with_tools, has_old) in [
        (["ok", "ok"], false, false),
        (["ok", "ok"], true, true),
        (["one", "two"], true, false),
        (["one", "two"], false, true),
    ] {
        let rig = rig(None).await;
        let mut sent = Vec::new();
        for (turn, output) in (0..).zip(outputs) {
            let trace = format!("t{turn}");
            let at = |span: &str, n: u64, input: &Value, output: &Value| {
                chat(span, &trace, 10 * turn + n, input, output)
            };
            let mut input = vec![said("user", &format!("question {turn}"))];
            if has_old && turn > 0 {
                input.splice(..0, old.clone());
            }
            let call = asked("cargo test");
            sent.push(at("s1", 1, &json!(input), &json!([call])));
            if with_tools {
                let mut tool = tool_span("s2", 10 * turn + 2, "cargo test", output);
                tool["traceId"] = trace.clone().into();
                sent.push(tool);
            }
            input.extend([call, found(output)]);
            let reply = said("assistant", &format!("answer {turn}"));
            sent.push(at("s3", 3, &json!(input), &json!([reply])));
        }
        for span in sent.iter().chain(&sent) {
            rig.post_ok("/v1/traces", JSON, &spans(std::slice::from_ref(span)))
                .await;
            rig.restart();
        }
        let archive = rig.archive();
        let calls = archive.events.iter().filter_map(|e| {
            let id = e.tool_call.as_ref()?.call_id.as_deref()?;
            Some((id, e.text_body.as_str()))
        });
        let mut calls: Vec<_> = calls.collect();
        calls.sort_by_key(|(id, _)| *id);
        let ran = r#"shell({"command":"cargo test"})"#;
        let wanted = [
            ("call_0", ran),
            ("call_0", outputs[0]),
            ("call_0#2", ran),
            ("call_0#2", outputs[1]),
        ];
        assert_eq!(
            calls, wanted,
            "tools: {with_tools}, old messages: {has_old}"
        );
    }
}

#[tokio::test]
async fn a_chat_and_its_sub_agent_can_run_one_command_under_one_id() {
    let run = asked("cargo test");
    let arrangements = [("main", "main"), ("main", "helper")]
        .into_iter()
        .flat_map(|traces| [(traces, true), (traces, false)])
        .flat_map(|(traces, first)| [(traces, first, ["one", "two"]), (traces, first, ["ok"; 2])]);
    for ((main, helper), main_first, [main_out, helper_out]) in arrangements {
        let (a, b) = if main_first { (0, 1) } else { (1, 0) };
        let tool = |span: &str, trace: &str, at: u64, output: &str| {
            let mut tool = tool_span(span, at, "cargo test", output);
            tool["traceId"] = trace.into();
            tool
        };
        let (ask, task) = (said("user", "main question"), said("user", "helper task"));
        let (done, again) = (said("assistant", "main done"), said("user", "again"));
        let later = json!([run, found(main_out), done, again]);
        let last = json!([run, found(main_out), done, again, run, found("three")]);
        let mut sent = vec![
            (1 + a, chat("m1", main, 1 + a, &json!([ask]), &json!([run]))),
            (
                1 + b,
                chat("h1", helper, 1 + b, &json!([task]), &json!([run])),
            ),
            (3 + a, tool("m2", main, 3 + a, main_out)),
            (3 + b, tool("h2", helper, 3 + b, helper_out)),
            (
                5 + b,
                chat(
                    "m3",
                    main,
                    5 + b,
                    &json!([ask, run, found(main_out)]),
                    &json!([done]),
                ),
            ),
            (
                5 + a,
                chat(
                    "h3",
                    helper,
                    5 + a,
                    &json!([task, run, found(helper_out)]),
                    &json!([said("assistant", "helper done")]),
                ),
            ),
            (10, chat("m4", main, 10, &later, &json!([run]))),
            (11, tool("m5", main, 11, "three")),
            (
                12,
                chat("m6", main, 12, &last, &json!([said("assistant", "end")])),
            ),
        ];
        sent.sort_by_key(|(at, _)| *at);
        let rig = rig(None).await;
        for (_, span) in sent.iter().chain(&sent) {
            rig.post_ok("/v1/traces", JSON, &spans(std::slice::from_ref(span)))
                .await;
            rig.restart();
        }
        let archive = rig.archive();
        let texts = messages(&archive);
        let has = |text: &str| texts.iter().filter(|t| t.contains(text)).count();
        let which = format!("{main} {helper} {main_first} {main_out} {helper_out} {texts:?}");
        assert_eq!(texts.len(), 12, "{which}");
        assert_eq!([has("cargo test"), has("three")], [3, 1], "{which}");
        let outputs = [has(main_out), has(helper_out)];
        // why: "main done" and "helper done" hold "one" too
        let wanted = if main_out == "ok" { [2, 2] } else { [3, 1] };
        assert_eq!(outputs, wanted, "{which}");
    }
}

#[tokio::test]
async fn a_reply_that_comes_in_a_later_request_keeps_its_own_output() {
    let run = json!({ "name": "shell", "arguments": r#"{"command":"ls"}"# });
    let run = json!({ "id": "call_0", "type": "function", "function": run });
    let run = json!({ "role": "assistant", "tool_calls": [run] });
    let output = json!({ "role": "tool", "id": "call_0", "content": "ok" });
    let done = json!({ "role": "assistant", "content": "Done." });
    // why: each bit is one reply, and only a slow one comes in a request of its own
    for slow in [0b0000, 0b0101, 0b1010, 0b1100, 0b1111] {
        for (has_restarts, is_short) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let rig = rig(None).await;
            let mut history = vec![json!({ "role": "user", "content": "Wait for the file" })];
            for n in 1..=5 {
                let reply = if n < 5 { &run } else { &done };
                let left_out = if is_short {
                    history.len().max(3) - 2
                } else {
                    1
                };
                let told = history[..1].iter().chain(&history[left_out..]);
                let events = (0..).zip(told).map(|(k, m)| event_of(n, k, m));
                let mut asked: Vec<_> = events.collect();
                asked.push(choice_of(n, reply));
                let is_slow = n > 1 && slow >> (n - 2) & 1 == 1;
                let at = asked.len() - usize::from(is_slow);
                for events in [&asked[..at], &asked[at..]] {
                    if !events.is_empty() {
                        rig.post_ok("/v1/logs", JSON, &logs(events)).await;
                        if has_restarts {
                            rig.restart();
                        }
                    }
                }
                history.extend([reply.clone(), output.clone()]);
            }
            rig.restart();
            let archive = rig.archive();
            let texts = messages(&archive);
            let count = |text: &str| texts.iter().filter(|t| t.contains(text)).count();
            let counts = ["Wait", "ls", "ok", "Done."].map(count);
            assert_eq!(
                counts,
                [1, 4, 4, 1],
                "{slow:b} {has_restarts} {is_short} {texts:?}"
            );
        }
    }
}

#[tokio::test]
async fn an_output_without_a_call_does_not_hide_the_output_of_the_first_call() {
    let run = json!({ "name": "shell", "arguments": r#"{"command":"ls"}"# });
    let run = json!({ "id": "call_0", "type": "function", "function": run });
    let run = json!({ "role": "assistant", "tool_calls": [run] });
    let output = json!({ "role": "tool", "id": "call_0", "content": "ok" });
    let ask = json!({ "role": "user", "content": "Which files?" });
    let rig = rig(None).await;
    for events in [
        vec![event_of(1, 0, &output)],
        vec![event_of(2, 0, &ask), choice_of(2, &run)],
        vec![
            event_of(3, 0, &ask),
            event_of(3, 1, &run),
            event_of(3, 2, &output),
        ],
    ] {
        rig.post_ok("/v1/logs", JSON, &logs(&events)).await;
        rig.restart();
    }
    let archive = rig.archive();
    let list = r#"shell({"command":"ls"})"#;
    assert_eq!(messages(&archive), ["ok", "Which files?", list, "ok"]);
}

#[tokio::test]
async fn two_agents_at_once_with_the_same_output_each_keep_their_own() {
    let user = |text: &str| json!({ "role": "user", "content": text });
    let run = |command: &str| {
        let input = json!({ "command": command }).to_string();
        let run = json!({ "name": "shell", "arguments": input });
        let run = json!({ "id": "call_0", "type": "function", "function": run });
        json!({ "role": "assistant", "tool_calls": [run] })
    };
    let output = |text: &str| json!({ "role": "tool", "id": "call_0", "content": text });
    let done = json!({ "role": "assistant", "content": "Done." });
    let main = [user("main question"), run("ls"), output("ok"), run("pwd")];
    let main = [&main[..], &[output("/work")]].concat();
    let helper = [user("helper task"), run("date"), output("ok")];
    let asked = |n: u64, history: &[Value]| {
        let events = (0..).zip(history).map(|(k, m)| event_of(n, k, m));
        events.collect::<Vec<_>>()
    };
    let sent = [
        [asked(1, &main[..1]), asked(2, &helper[..1])].concat(),
        vec![choice_of(1, &main[1]), choice_of(2, &helper[1])],
        [asked(3, &main[..3]), asked(4, &helper)].concat(),
        [
            vec![choice_of(3, &main[3]), choice_of(4, &done)],
            asked(5, &main),
        ]
        .concat(),
        vec![choice_of(5, &done)],
    ];
    // why: the calls of one request are looked at in any order
    for _ in 0..12 {
        let rig = rig(None).await;
        for events in &sent {
            rig.post_ok("/v1/logs", JSON, &logs(events)).await;
        }
        rig.restart();
        let archive = rig.archive();
        let texts = messages(&archive);
        let count = |text: &str| texts.iter().filter(|t| **t == text).count();
        let counts = ["ok", "/work", "Done."].map(count);
        assert_eq!((texts.len(), counts), (10, [2, 1, 2]), "{texts:?}");
    }
}

#[tokio::test]
async fn two_agents_that_repeat_one_command_in_one_request_keep_every_output() {
    let user = |text: &str| json!({ "role": "user", "content": text });
    let run = json!({ "name": "shell", "arguments": r#"{"command":"ls"}"# });
    let run = json!({ "id": "call_0", "type": "function", "function": run });
    let run = json!({ "role": "assistant", "tool_calls": [run] });
    let output = json!({ "role": "tool", "id": "call_0", "content": "ok" });
    let done = json!({ "role": "assistant", "content": "Done." });
    let histories = ["main question", "helper task"].map(|text| {
        let steps = [run.clone(), output.clone()];
        let steps = steps.iter().cycle().take(6).cloned();
        std::iter::once(user(text)).chain(steps).collect::<Vec<_>>()
    });
    // why: the calls of one request are looked at in any order
    for round in 0..12 {
        let rig = rig(None).await;
        for (first, length) in [(1, 1), (3, 3), (5, 5), (7, 7)] {
            let calls = || (0..).zip(&histories).map(|(n, h)| (first + n, h));
            let asked = calls().flat_map(|(call, history)| {
                let events = (0..).zip(&history[..length]);
                events.map(move |(k, m)| event_of(call, k, m))
            });
            let asked: Vec<_> = asked.collect();
            let reply = if first == 7 { &done } else { &run };
            let replies: Vec<_> = calls().map(|(call, _)| choice_of(call, reply)).collect();
            rig.post_ok("/v1/logs", JSON, &logs(&asked)).await;
            if round % 2 == 1 {
                rig.post_ok("/v1/logs", JSON, &logs(&asked)).await;
            }
            rig.post_ok("/v1/logs", JSON, &logs(&replies)).await;
        }
        rig.restart();
        let archive = rig.archive();
        let texts = messages(&archive);
        let count = |text: &str| texts.iter().filter(|t| **t == text).count();
        assert_eq!(
            (texts.len(), count("ok"), count("Done.")),
            (16, 6, 2),
            "{texts:?}"
        );
    }
}

#[tokio::test]
async fn a_call_sent_as_a_span_and_as_an_event_is_one_call() {
    let mut history = Vec::new();
    let mut calls = Vec::new();
    for n in 1..5 {
        history.push(match n % 2 {
            1 => said("user", "continue"),
            _ => found("ok"),
        });
        let reply = match n % 2 {
            1 => asked("cargo test"),
            _ => said("assistant", "Done."),
        };
        let span = chat(&format!("s{n}"), "t1", n, &json!(history), &json!([reply]));
        let mut event = span.clone();
        event["eventName"] = "gen_ai.client.inference.operation.details".into();
        event["timeUnixNano"] = span["endTimeUnixNano"].clone();
        history.push(reply);
        calls.push((logs(&[event]), spans(&[span])));
    }
    let wanted = [
        "continue",
        r#"shell({"command":"cargo test"})"#,
        "ok",
        "Done.",
        "continue",
        r#"shell({"command":"cargo test"})"#,
        "ok",
        "Done.",
    ];
    for events_wait in [0, 1, 4] {
        let rig = rig(None).await;
        for n in 0..calls.len() + events_wait {
            if let Some((_, span)) = calls.get(n) {
                rig.post_ok("/v1/traces", JSON, span).await;
            }
            if let Some((event, _)) = n.checked_sub(events_wait).and_then(|n| calls.get(n)) {
                rig.post_ok("/v1/logs", JSON, event).await;
            }
            rig.restart();
        }
        for n in 0..calls.len() + events_wait {
            if let Some((event, _)) = calls.get(n) {
                rig.post_ok("/v1/logs", JSON, event).await;
            }
        }
        assert_eq!(
            messages(&rig.archive()),
            wanted,
            "events wait: {events_wait}"
        );
    }
    let rig = rig(None).await;
    for (event, _) in &calls {
        rig.post_ok("/v1/logs", JSON, event).await;
    }
    for (_, span) in &calls {
        rig.post_ok("/v1/traces", JSON, span).await;
    }
    assert_eq!(messages(&rig.archive()), wanted);
}

fn plain_value(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let pair = |(k, v)| json!({ "key": k, "value": plain_value(v) });
            json!({ "kvlistValue": { "values": fields.iter().map(pair).collect::<Vec<_>>() } })
        }
        Value::Array(items) => {
            json!({ "arrayValue": { "values": items.iter().map(plain_value).collect::<Vec<_>>() } })
        }
        Value::String(text) => json!({ "stringValue": text }),
        other => json!({ "stringValue": other.to_string() }),
    }
}

fn event_of(call: u64, nth: u64, message: &Value) -> Value {
    let role = message["role"].as_str().unwrap();
    let time = 1_800_000_000_000_000_000 + call * 9_000_000_000 + nth * 20_000;
    json!({
        "timeUnixNano": time.to_string(), "eventName": format!("gen_ai.{role}.message"),
        "traceId": "t1", "spanId": format!("s{call}"),
        "body": plain_value(message), "attributes": [],
    })
}

fn choice_of(call: u64, message: &Value) -> Value {
    let mut event = event_of(call, 400_000, message);
    event["eventName"] = "gen_ai.choice".into();
    event["body"] = plain_value(&json!({ "index": 0, "message": message }));
    event
}

fn long_chat(turns: usize) -> (Vec<Vec<Value>>, usize) {
    let mut history = Vec::new();
    let mut calls: Vec<Vec<Value>> = Vec::new();
    for turn in 0..turns {
        let prompt = if turn % 2 == 0 { "continue" } else { "next" };
        history.push(json!({ "role": "user", "content": prompt }));
        let id = format!("c{turn}");
        let run = json!({ "name": "shell", "arguments": r#"{"command":"ls"}"# });
        let run = json!({ "id": id, "type": "function", "function": run });
        let used = json!({ "role": "assistant", "tool_calls": [run] });
        let result = json!({ "role": "tool", "id": id, "content": "ok" });
        let done = json!({ "role": "assistant", "content": "Done." });
        for (reply, then) in [(used, Some(result)), (done, None)] {
            let n = u64::try_from(calls.len()).unwrap() + 1;
            let events = (0..).zip(&history).map(|(k, m)| event_of(n, k, m));
            calls.push(events.chain([choice_of(n, &reply)]).collect());
            history.push(reply);
            history.extend(then);
        }
    }
    (calls, history.len())
}

#[tokio::test]
async fn a_history_that_is_cut_over_requests_is_stored_once() {
    let (calls, total) = long_chat(6);
    // why: a request that holds only the first prompt of a history looks like a new prompt
    let cuts: [fn(usize, usize) -> bool; 4] = [
        |_, at| at > 2,
        |_, at| at % 5 == 4,
        |call, at| at == call % 7 + 3,
        |call, at| at > 2 && (at == call || at == 2 * call),
    ];
    for (which, is_cut) in cuts.iter().enumerate() {
        let rig = rig(None).await;
        for _ in 0..2 {
            for (n, events) in calls.iter().enumerate() {
                let mut piece = Vec::new();
                for (at, event) in events.iter().enumerate() {
                    if at > 0 && (is_cut(n, at) || at + 1 == events.len()) {
                        rig.post_ok("/v1/logs", JSON, &logs(&piece)).await;
                        piece.clear();
                    }
                    piece.push(event.clone());
                }
                rig.post_ok("/v1/logs", JSON, &logs(&piece)).await;
            }
            rig.restart();
        }
        let archive = rig.archive();
        let texts = messages(&archive);
        let count = |text: &str| texts.iter().filter(|t| **t == text).count();
        let each = ["continue", "next", "ok", "Done."].map(count);
        assert_eq!(
            (texts.len(), each),
            (total, [3, 3, 6, 6]),
            "{which} {texts:?}"
        );
    }
}

#[tokio::test]
async fn full_requests_with_the_ends_of_many_calls_are_stored_once() {
    let (calls, total) = long_chat(26);
    let mut events: Vec<_> = calls.into_iter().flatten().collect();
    // why: a busy sender pauses in the middle of a history
    for event in &mut events[700..] {
        let time = event["timeUnixNano"].as_str().unwrap().parse::<u64>();
        event["timeUnixNano"] = (time.unwrap() + 700_000_000).to_string().into();
    }
    for first in [0, 333] {
        let rig = rig(None).await;
        let (start, rest) = events.split_at(first);
        for piece in start.chunks(512).chain(rest.chunks(512)) {
            rig.post_ok("/v1/logs", JSON, &logs(piece)).await;
        }
        rig.restart();
        assert_eq!(
            messages(&rig.archive()).len(),
            total,
            "first request: {first}"
        );
    }
}

#[tokio::test]
async fn a_repeated_prompt_waits_and_is_not_lost() {
    let said = |role: &str, text: &str| json!({ "role": role, "content": text });
    let (ask, done) = (said("user", "continue"), said("assistant", "Done."));
    let last = said("user", "last");
    let call = |n: u64, sent: &[&Value]| -> Vec<Value> {
        (0..).zip(sent).map(|(k, m)| event_of(n, k, m)).collect()
    };
    let first = [event_of(1, 0, &ask), choice_of(1, &done)];
    let second = call(2, &[&ask, &done, &ask]);
    let third = call(3, &[&ask, &done, &ask, &done, &last]);
    // why: 0 looks at once, 1 after a clean stop, 2 after a crash and one more call
    for (which, wanted) in [(0, 1), (1, 2), (2, 2), (3, 2)] {
        let rig = rig(None).await;
        rig.post_ok("/v1/logs", JSON, &logs(&first)).await;
        rig.post_ok("/v1/logs", JSON, &logs(&second)).await;
        match which {
            0 => {}
            2 => rig.crash(),
            _ => rig.restart(),
        }
        if which >= 2 {
            rig.post_ok("/v1/logs", JSON, &logs(&third)).await;
        }
        let archive = rig.archive();
        let texts = messages(&archive);
        let asked = texts.iter().filter(|t| **t == "continue").count();
        assert_eq!(asked, wanted, "{which} {texts:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_next_to_the_listener_loses_nothing() {
    let rig = rig(None).await;
    let call = |who: &str, n: u64| {
        let (asked, reply) = (said("user", "continue"), format!("{who} {n}"));
        let trace = format!("{who}{n}");
        chat(
            "s1",
            &trace,
            n,
            &json!([asked]),
            &json!([said("assistant", &reply)]),
        )
    };
    let queue = Queue::open(&rig.home.path().join("state"), Limits::default());
    let mut other = rig.receiver.clone();
    other.queue = Arc::new(Mutex::new(queue.unwrap()));
    let files = (0..10).map(|k| spans(&[call("a", 2 * k), call("a", 2 * k + 1)]));
    let files: Vec<_> = files.collect();
    let import = std::thread::spawn(move || {
        for file in files {
            other.store_lines(&file).unwrap().unwrap();
        }
    });
    for n in 0..20 {
        rig.post_ok("/v1/traces", JSON, &spans(&[call("b", n)]))
            .await;
    }
    import.join().unwrap();
    let archive = rig.archive();
    let texts = messages(&archive);
    let asked = texts.iter().filter(|t| **t == "continue").count();
    assert_eq!((asked, texts.len()), (40, 80));
}

fn tool_span(span: &str, second: u64, command: &str, result: &str) -> Value {
    let mut tool = chat(span, "t1", second, &json!([]), &json!([]));
    tool["attributes"] = json!([
        attr("gen_ai.operation.name", "execute_tool"),
        attr("gen_ai.conversation.id", "conv-1"),
        attr("gen_ai.tool.name", "shell"),
        attr("gen_ai.tool.call.id", "call_0"),
        attr(
            "gen_ai.tool.call.arguments",
            &json!({ "command": command }).to_string()
        ),
        attr("gen_ai.tool.call.result", result),
    ]);
    tool
}

fn orders(count: usize) -> Vec<Vec<usize>> {
    if count == 0 {
        return vec![Vec::new()];
    }
    let shorter = orders(count - 1).into_iter();
    let longer = |order: Vec<usize>| {
        (0..count).map(move |at| {
            let mut order = order.clone();
            order.insert(at, count - 1);
            order
        })
    };
    shorter.flat_map(longer).collect()
}

#[tokio::test]
async fn spans_can_arrive_in_any_order_and_nothing_is_lost() {
    let go = said("user", "go");
    let (first, second) = (asked("ls"), asked("pwd"));
    // why: the span of a tool writes the same result in another form
    let (files, place) = (found("a.txt"), found("in /work"));
    let sent = [
        chat("s1", "t1", 1, &json!([go]), &json!([first])),
        tool_span("s2", 2, "ls", "a.txt"),
        chat("s3", "t1", 3, &json!([go, first, files]), &json!([second])),
        tool_span("s4", 4, "pwd", "/work"),
        chat(
            "s5",
            "t1",
            5,
            &json!([go, first, files, second, place]),
            &json!([said("assistant", "end")]),
        ),
    ];
    let orders = orders(sent.len());
    let rig = rig(None).await;
    // why: each order is a session of its own, so ten requests are enough for all of them
    for at in (0..sent.len()).chain(0..sent.len()) {
        let own = |(n, order): (usize, &Vec<usize>)| {
            let mut span = sent[order[at]].clone();
            span["traceId"] = format!("t{n}").into();
            span["attributes"][1] = attr("gen_ai.conversation.id", &format!("conv-{n}"));
            span
        };
        let step: Vec<Value> = orders.iter().enumerate().map(own).collect();
        rig.post_ok("/v1/traces", JSON, &spans(&step)).await;
    }
    let archive = rig.archive();
    let mut texts: HashMap<&str, Vec<&str>> = HashMap::new();
    for event in &archive.events {
        if event.role.is_some() && event.event_kind != EventKind::Usage {
            let session = texts.entry(event.session_uid.as_str()).or_default();
            session.push(&event.text_body);
        }
    }
    assert_eq!(texts.len(), orders.len());
    for (session, texts) in texts {
        let has = |text: &str| texts.iter().filter(|t| t.contains(text)).count();
        assert_eq!(texts.len(), 6, "{session} {texts:?}");
        let each = ["go", r#""ls""#, "a.txt", r#""pwd""#, "/work", "end"];
        assert_eq!(each.map(has), [1; 6], "{session} {texts:?}");
    }
}

#[tokio::test]
async fn two_sub_agents_with_one_task_are_two_tasks() {
    let agent = |span: &str, start: u64, end: u64, reply: &str| {
        let (task, reply) = (said("user", "review this"), said("assistant", reply));
        let mut agent = chat(span, "t1", start, &json!([task]), &json!([reply]));
        agent["parentSpanId"] = "main".into();
        agent["endTimeUnixNano"] = ((1_800_000_000 + end) * 1_000_000_000).to_string().into();
        agent["attributes"][0] = attr("gen_ai.operation.name", "invoke_agent");
        agent
    };
    let rig = rig(None).await;
    let sent = [
        agent("a3", 3, 5, "found two"),
        agent("a2", 2, 6, "found one"),
    ];
    rig.post_ok("/v1/traces", JSON, &spans(&sent)).await;
    let archive = rig.archive();
    let mut texts = messages(&archive);
    texts.sort_unstable();
    assert_eq!(
        texts,
        ["found one", "found two", "review this", "review this"]
    );
}

#[tokio::test]
async fn a_prompt_and_its_reply_logged_at_one_moment_are_new() {
    let rig = rig(None).await;
    for call in ["1", "2"] {
        let event = |name: &str, text: &str| {
            json!({
                "timeUnixNano": format!("180000000{call}000000000"), "eventName": name,
                "traceId": format!("t{call}"), "spanId": format!("s{call}"),
                "body": { "stringValue": text }, "attributes": [attr("session.id", "s1")],
            })
        };
        let pair = [
            event("gen_ai.user.message", "continue"),
            event("gen_ai.assistant.message", "Done."),
        ];
        rig.post_ok("/v1/logs", JSON, &logs(&pair)).await;
    }
    let archive = rig.archive();
    assert_eq!(
        messages(&archive),
        ["continue", "Done.", "continue", "Done."]
    );
}

#[tokio::test]
async fn records_that_differ_only_in_time_are_different_messages() {
    let rig = rig(None).await;
    let record = |second: u64| {
        json!({
            "timeUnixNano": format!("{}", (1_800_000_000 + second) * 1_000_000_000),
            "eventName": "gen_ai.user.message", "body": { "stringValue": "continue" },
            "attributes": [attr("session.id", "s1")],
        })
    };
    rig.post_ok("/v1/logs", JSON, &logs(&[record(1), record(2)]))
        .await;
    rig.restart();
    rig.post_ok("/v1/logs", JSON, &logs(&[record(2)])).await;
    rig.post_ok("/v1/logs", JSON, &logs(&[record(9)])).await;
    assert_eq!(messages(&rig.archive()), ["continue"; 3]);
}

#[tokio::test]
async fn replies_reported_once_under_one_long_span_are_not_taken_for_history() {
    let rig = rig(None).await;
    let event = |second: u64, role: &str, text: &str| {
        json!({
            "timeUnixNano": format!("{}", (1_800_000_000 + second) * 1_000_000_000),
            "eventName": format!("gen_ai.{role}.message"), "traceId": "t1", "spanId": "s1",
            "body": { "stringValue": text }, "attributes": [attr("session.id", "s1")],
        })
    };
    for start in [10, 20] {
        let pair = [
            event(start, "user", "yes"),
            event(start + 3, "assistant", "Done."),
        ];
        rig.post_ok("/v1/logs", JSON, &logs(&pair)).await;
    }
    assert_eq!(messages(&rig.archive()), ["yes", "Done.", "yes", "Done."]);
}

#[tokio::test]
async fn lines_sent_alone_together_and_as_a_list_are_stored_once_and_counted() {
    let rig = rig(None).await;
    let line =
        |n: u32| json!({"session_id": "s", "timestamp": n, "role": "user", "content": "yes"});
    let lines: Vec<_> = (1..=4).map(line).collect();
    for line in &lines[..3] {
        let answer = rig
            .post_ok("/v1/events", JSON, line.to_string().as_bytes())
            .await;
        assert!(answer.contains(r#""accepted":1"#), "{answer}");
    }
    rig.restart();
    let spaced: Vec<_> = lines
        .iter()
        .map(|l| l.to_string().replace(',', " ,  "))
        .collect();
    let answer = rig
        .post_ok("/v1/events", JSON, spaced.join("\n").as_bytes())
        .await;
    assert!(answer.contains(r#""accepted":1"#), "{answer}");
    assert!(answer.contains(r#""stored_before":3"#), "{answer}");
    rig.post_ok("/v1/events", JSON, json!(lines).to_string().as_bytes())
        .await;
    assert_eq!(rig.archive().events.len(), 4);
}

#[tokio::test]
async fn many_new_sessions_in_one_request_get_an_answer_in_time() {
    let rig = rig(None).await;
    let doc: Value = serde_json::from_slice(&sample(CLAUDE_JSON[0])).unwrap();
    let group = &doc["resourceLogs"][0];
    let scope = &group["scopeLogs"][0]["scope"];
    let prompt = |n: u32| {
        json!({ "timeUnixNano": "1800000000000000000", "attributes": [
            attr("event.name", "user_prompt"), attr("session.id", &format!("new-{n}")),
            attr("prompt", "Hello"),
        ] })
    };
    let records: Vec<_> = (0..20).map(prompt).collect();
    let mut all = group.clone();
    all["scopeLogs"] = json!([{ "scope": scope, "logRecords": records }]);
    let started = std::time::Instant::now();
    let body = json!({ "resourceLogs": [all] }).to_string();
    rig.post_ok("/v1/logs", JSON, body.as_bytes()).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(rig.stored().sessions.len(), 20);
}

type Sent = Vec<(&'static str, Vec<u8>)>;

fn chats_over_an_update() -> (Sent, Sent) {
    let go = said("user", "continue");
    let list = asked("ls");
    let mut look = asked("");
    look["parts"][0]["arguments"] = json!({});
    let done = said("assistant", "Done.");
    let steps = [
        (vec![go.clone()], &list),
        (vec![found("a.txt")], &look),
        (vec![found("ok")], &list),
        (vec![found("a.txt")], &done),
        (vec![go], &list),
        (vec![found("a.txt")], &done),
    ];
    let mut history = Vec::new();
    let mut by_span = Vec::new();
    for (n, (new, reply)) in (1..).zip(steps) {
        history.extend(new);
        let (input, output) = (json!(history), json!([reply]));
        let call = chat(
            &format!("{n:016x}"),
            &format!("span{n}"),
            n,
            &input,
            &output,
        );
        by_span.push(("/v1/traces", spans(&[call])));
        history.push(reply.clone());
    }
    let (by_event, _) = long_chat(4);
    let mut by_event: Vec<_> = by_event.iter().map(|e| ("/v1/logs", logs(e))).collect();
    let later = by_span.split_off(4).into_iter();
    let later = later.chain(by_event.split_off(4)).collect();
    (by_span.into_iter().chain(by_event).collect(), later)
}

fn run_sql(home: &TempDir, sql: &str) {
    let state = home.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let db = rusqlite::Connection::open(state.join("client.db")).unwrap();
    db.execute_batch(sql).unwrap();
}

#[tokio::test]
async fn a_conversation_goes_on_after_an_update_of_tapekeep() {
    let (before, later) = chats_over_an_update();
    let home = tempdir().unwrap();
    let sql = String::from_utf8(sample("client-db-of-6f79083.sql")).unwrap();
    run_sql(&home, &sql);
    let rig = rig_in(home, None).await;
    for (path, body) in later.iter().chain(&before).chain(&later) {
        rig.post_ok(path, JSON, body).await;
        rig.restart();
    }
    let archive = rig.archive();
    let is_stored = |uid: &str| {
        let event = tapekeep_schema::blake3_hex(format!("http://archive {uid}").as_bytes());
        sql.contains(&event[..32])
    };
    let of = |session: &str| {
        let mut sessions = archive.sessions.values();
        let session = sessions.find(|s| s.external_session_id == session);
        let uid = &session.unwrap().session_uid;
        let events = archive.events.iter().filter(|e| e.session_uid == *uid);
        let events = events.filter(|e| !is_stored(&e.event_uid));
        let events = events.filter(|e| e.event_kind != EventKind::Usage);
        events.map(|e| e.text_body.as_str()).collect::<Vec<_>>()
    };
    let list = r#"shell({"command":"ls"})"#;
    assert_eq!(of("conv-1"), ["continue", list, "a.txt", "Done."]);
    let turn = |question| [question, list, "ok", "Done."];
    assert_eq!(of("t1"), [turn("continue"), turn("next")].concat());
}

#[tokio::test]
async fn notes_that_cannot_be_read_stop_nothing_and_lose_nothing() {
    let (before, mut later) = chats_over_an_update();
    // why: without its history, a new question can't be told from an old one by counting
    let alone = turn(9, "span9", &[said("user", "continue")], "Done.");
    later.insert(0, ("/v1/traces", alone));
    let rig = rig(None).await;
    for (path, body) in &before {
        rig.post_ok(path, JSON, body).await;
    }
    rig.restart();
    let first = rig.stored();
    let first: HashSet<_> = first.events.iter().map(|e| &e.event_uid).collect();
    run_sql(&rig.home, "UPDATE import_memory SET value = '{}'");
    for (path, body) in &later {
        rig.post_ok(path, JSON, body).await;
        rig.restart();
    }
    let mut archive = rig.archive();
    archive.events.retain(|e| !first.contains(&e.event_uid));
    let texts = messages(&archive);
    let count = |text: &str| texts.iter().filter(|t| **t == text).count();
    for (text, wanted) in [("continue", 3), ("next", 1), ("Done.", 4), ("ok", 2)] {
        assert!(count(text) >= wanted, "{text}: {texts:?}");
    }
}

fn joined_at(second: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(1_800_000_000 + second, 0)
}

impl Rig {
    fn join_a_team(&self, second: i64) {
        self.archive();
        locked(&self.receiver.settings).send_from = joined_at(second);
    }
}

#[tokio::test]
async fn what_was_said_before_joining_a_team_never_goes_there() {
    let long = |n: u64| said("user", &format!("question {n}"));
    let short = |_: u64| said("user", "continue");
    // why: the listener may have seen the chat before, or meet it only now
    for (was_seen, which) in [(true, 0), (false, 0), (true, 1), (false, 1)] {
        let ask = |n| if which == 0 { long(n) } else { short(n) };
        let rig = rig(None).await;
        let mut history = vec![said("system", "old rules")];
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for n in 1..=8 {
            let run = [asked("ls"), found(&format!("files {n}"))];
            history.push(ask(n));
            let call = turn(n, &format!("t{n}"), &history, &format!("answer {n}"));
            history.push(said("assistant", &format!("answer {n}")));
            history.extend(run);
            history.push(said("assistant", "Done."));
            if n <= 4 {
                before.push(call)
            } else {
                after.push(call)
            }
        }
        for call in before.iter().filter(|_| was_seen) {
            rig.post_ok("/v1/traces", JSON, call).await;
        }
        rig.join_a_team(5);
        for call in after.iter().chain(after.iter().rev()).chain(&before) {
            rig.post_ok("/v1/traces", JSON, call).await;
            rig.restart();
        }
        let sent = rig.archive();
        let texts = messages(&sent);
        for old in ["old rules", "question 4", "answer 4", "files 4", "files 1"] {
            assert!(!texts.contains(&old), "{old}: {texts:?}");
        }
        for new in ["answer 5", "answer 6", "answer 7", "answer 8"] {
            assert_eq!(texts.iter().filter(|t| **t == new).count(), 1, "{texts:?}");
        }
        let prompts = sent
            .events
            .iter()
            .filter(|e| e.event_kind == EventKind::UserMsg);
        assert_eq!(prompts.count(), 4, "{texts:?}");
        assert!(sent.session().started_at >= joined_at(5).unwrap());
        let cfg = crate::ClientConfig {
            send_from: joined_at(5),
            ..crate::ClientConfig::default()
        };
        let older = OlderChats::of(&rig.home.path().join("state"), &cfg);
        assert_eq!(older.count(), 1);
    }
}

#[tokio::test]
async fn a_short_first_call_does_not_open_the_old_part_of_a_chat() {
    let rig = rig(None).await;
    rig.join_a_team(5);
    let old = [
        said("user", "yes"),
        said("assistant", "a secret"),
        said("user", "yes"),
    ];
    let calls = [
        turn(6, "t6", &old[..1], "This is an agreement"),
        turn(7, "t7", &old, "Fine."),
    ];
    for call in &calls {
        rig.post_ok("/v1/traces", JSON, call).await;
    }
    let sent = rig.archive();
    assert_eq!(
        messages(&sent),
        ["yes", "This is an agreement", "yes", "Fine."]
    );
}

#[tokio::test]
async fn a_chat_that_begins_after_joining_a_team_is_sent_whole() {
    let rig = rig(None).await;
    rig.join_a_team(0);
    let rules = |n: u64| said("system", &format!("rules at {n}"));
    let (ask, more) = (
        said("user", "hello, look at the parser"),
        said("user", "go on"),
    );
    let missed = [
        said("user", "missed question"),
        said("assistant", "missed answer"),
    ];
    let first = [rules(1), ask.clone()];
    let mut second = vec![
        rules(2),
        ask,
        said("assistant", "Hi. The parser has two faults"),
        more.clone(),
    ];
    rig.post_ok(
        "/v1/traces",
        JSON,
        &turn(1, "t1", &first, "Hi. The parser has two faults"),
    )
    .await;
    rig.post_ok("/v1/traces", JSON, &turn(2, "t2", &second, "Going."))
        .await;
    rig.restart();
    second.push(said("assistant", "Going."));
    second.extend(missed);
    second.push(more);
    // why: Tapekeep was off for a while, and only the history still has what was said then
    rig.post_ok("/v1/traces", JSON, &turn(4, "t4", &second, "Gone."))
        .await;
    let sent = rig.archive();
    let mut texts = messages(&sent);
    texts.sort_unstable();
    assert_eq!(
        texts,
        [
            "Going.",
            "Gone.",
            "Hi. The parser has two faults",
            "go on",
            "go on",
            "hello, look at the parser",
            "missed answer",
            "missed question",
            "rules at 1",
            "rules at 2",
        ]
    );
}

async fn old_history_in_pieces_of(sizes: [usize; 2]) {
    let said = |role: &str, text: &str| json!({ "role": role, "content": text });
    // why: the same words in the old and in the new part must not make the old part look new
    let mut history: Vec<_> = [
        ("user", "continue"),
        ("assistant", "Done."),
        ("user", "continue"),
        ("assistant", "Done."),
        ("user", "old question"),
        ("assistant", "old answer"),
    ]
    .map(|(role, text)| said(role, text))
    .into();
    let mut calls = Vec::new();
    for (n, ask) in (6..).zip(["continue", "continue", "new question", "continue"]) {
        history.push(said("user", ask));
        let events = (0..).zip(&history).map(|(k, m)| event_of(n, k, m));
        let reply = said("assistant", "Done.");
        calls.push(events.chain([choice_of(n, &reply)]).collect::<Vec<_>>());
        history.push(reply);
    }
    let wanted = [
        "continue",
        "Done.",
        "continue",
        "Done.",
        "new question",
        "Done.",
        "continue",
        "Done.",
    ];
    let rig = rig(None).await;
    rig.join_a_team(9 * 6);
    for (n, call) in calls.iter().enumerate() {
        for piece in call.chunks(sizes[n % 2]) {
            rig.post_ok("/v1/logs", JSON, &logs(piece)).await;
        }
    }
    rig.restart();
    let sent = rig.archive();
    let texts = messages(&sent);
    let count = |texts: &[&str], text: &str| texts.iter().filter(|t| **t == text).count();
    // why: with pieces of changing sizes equal words can be stored twice, but never lost
    let is_exact = sizes[0] == sizes[1];
    for text in ["continue", "Done.", "new question"] {
        let (found, said) = (count(&texts, text), count(&wanted, text));
        assert!(
            found == said || (found > said && !is_exact),
            "{sizes:?} {texts:?}"
        );
    }
    assert!(
        !texts.iter().any(|t| t.starts_with("old")),
        "{sizes:?} {texts:?}"
    );
}

#[tokio::test]
async fn an_old_history_in_log_events_stays_here_however_it_is_cut() {
    for sizes in [
        [1, 1],
        [2, 2],
        [3, 3],
        [5, 5],
        [8, 8],
        [12, 12],
        [1, 9],
        [4, 7],
        [7, 2],
    ] {
        old_history_in_pieces_of(sizes).await;
    }
}

#[tokio::test]
async fn a_history_in_events_without_a_span_stays_here() {
    let rig = rig(None).await;
    rig.join_a_team(1);
    let said = |role: &str, text: &str| json!({ "role": role, "content": text });
    let history = [
        said("user", "old question"),
        said("assistant", "old answer"),
        said("user", "new question"),
    ];
    let events = (0..).zip(&history).map(|(k, m)| event_of(1, k, m));
    let mut events: Vec<_> = events
        .chain([choice_of(1, &said("assistant", "new answer"))])
        .collect();
    for event in &mut events {
        event["spanId"] = "".into();
    }
    rig.post_ok("/v1/logs", JSON, &logs(&events)).await;
    rig.restart();
    assert_eq!(messages(&rig.archive()), ["new question", "new answer"]);
}

#[tokio::test]
async fn lines_and_records_with_an_older_time_stay_here() {
    let rig = rig(None).await;
    locked(&rig.receiver.settings).send_from = Some("2026-12-22T12:00:00Z".parse().unwrap());
    let line = |time: &str, text: &str| {
        json!({ "session_id": "s", "timestamp": time, "title": text, "role": "user", "content": text })
            .to_string()
    };
    let untimed = json!({ "session_id": "s", "role": "user", "content": "old too" }).to_string();
    let lines = [
        line("2026-12-22T11:59:59Z", "old"),
        untimed,
        line("2026-12-22T12:00:00Z", "new"),
    ];
    let answer = rig
        .post_ok("/v1/events", JSON, lines.join("\n").as_bytes())
        .await;
    assert!(answer.contains(r#""older_than_connection":2"#), "{answer}");
    let sent = rig.archive();
    assert_eq!(messages(&sent), ["new"]);
    assert_eq!(sent.session().title.as_deref(), Some("new"));
    assert_eq!(
        sent.session().started_at,
        "2026-12-22T12:00:00Z".parse::<DateTime<Utc>>().unwrap()
    );
}

#[tokio::test]
async fn telemetry_follows_a_new_server_while_it_is_received() {
    let rig = rig(None).await;
    rig.post_ok(
        "/v1/traces",
        JSON,
        &turn(1, "t1", &[said("user", "one")], "1"),
    )
    .await;
    let old = rig.archive().session().session_uid.clone();
    locked(&rig.receiver.settings).namespace = "default".into();
    rig.join_a_team(2);
    let history = [
        said("user", "one"),
        said("assistant", "1"),
        said("user", "two"),
    ];
    rig.post_ok("/v1/traces", JSON, &turn(3, "t3", &history, "2"))
        .await;
    let sent = rig.archive();
    assert_eq!(messages(&sent), ["two", "2"]);
    let uid = derive_session_uid("default", HarnessKind::Otlp, "conv-1");
    assert_eq!(sent.session().session_uid, uid);
    assert_ne!(old, uid);
}

fn as_events(call: u64, input: &[Value], reply: Option<&Value>) -> Vec<u8> {
    let plain = |m: &Value| {
        let part = &m["parts"][0];
        let id = &part["id"];
        match part["type"].as_str() {
            Some("tool_call") => {
                let run =
                    json!({ "name": part["name"], "arguments": part["arguments"].to_string() });
                let run = json!({ "id": id, "type": "function", "function": run });
                json!({ "role": "assistant", "tool_calls": [run] })
            }
            Some("tool_call_response") => {
                json!({ "role": "tool", "id": id, "content": part["response"] })
            }
            _ => json!({ "role": m["role"], "content": part["content"] }),
        }
    };
    let events = (0..).zip(input).map(|(k, m)| event_of(call, k, &plain(m)));
    let reply = reply.map(|m| choice_of(call, &plain(m)));
    logs(&events.chain(reply).collect::<Vec<_>>())
}

#[tokio::test]
async fn nothing_old_goes_to_the_team_when_a_chat_broke_off_before() {
    let user = |text: &str| said("user", text);
    let bot = |text: &str| said("assistant", text);
    let ran = [
        user("OLD do it"),
        asked("cat OLD.env"),
        found("OLD file content"),
    ];
    let both = json!({ "role": "user", "parts": [
        { "type": "tool_call_response", "id": "call_0", "response": "OLD file content" },
        { "type": "text", "content": "NEW q" },
    ] });
    let start = [user("OLD q1"), bot("OLD a1")];
    let cases: [(&str, Vec<Value>, usize); 8] = [
        ("answered", vec![user("NEW q")], 2),
        ("no answer", vec![user("OLD open"), user("NEW q")], 2),
        (
            "two without an answer",
            vec![user("OLD open"), user("OLD too"), user("NEW q")],
            2,
        ),
        ("a tool ran", [&ran[..], &[user("NEW q")]].concat(), 2),
        ("tool output last", ran.to_vec(), 1),
        (
            "tool output and question in one",
            [&ran[..2], &[both]].concat(),
            2,
        ),
        ("reply last", vec![user("OLD q2"), bot("OLD a2")], 1),
        (
            "reply, then more",
            vec![
                user("OLD q2"),
                bot("OLD a2"),
                user("OLD open"),
                user("NEW q"),
            ],
            2,
        ),
    ];
    for (name, rest, new) in &cases {
        for (was_seen, is_event) in [(true, false), (false, false), (true, true), (false, true)] {
            // why: the plain form of an event has only one part
            if is_event && rest.iter().any(|m| m["parts"][1].is_object()) {
                continue;
            }
            let rig = rig(None).await;
            let send = async |n: u64, input: &[Value], reply: Value| {
                let trace = format!("t{n}");
                let (path, body) = match is_event {
                    true => ("/v1/logs", as_events(n, input, Some(&reply))),
                    false => {
                        let (input, output) = (json!(input), json!([reply]));
                        let span = chat(&format!("{n:016x}"), &trace, n, &input, &output);
                        ("/v1/traces", spans(&[span]))
                    }
                };
                rig.post_ok(path, JSON, &body).await;
                rig.restart();
            };
            let mut history = [&start[..], rest].concat();
            if was_seen {
                send(1, &start[..1], bot("OLD a1")).await;
                let is_new = |m: &Value| m.to_string().contains("NEW");
                let old = rest.iter().take_while(|m| !is_new(m)).cloned();
                let old: Vec<_> = start.iter().cloned().chain(old).collect();
                if old.len() > 2 {
                    send(2, &old, bot("")).await;
                }
            }
            rig.join_a_team(if is_event { 9 * 5 } else { 5 });
            send(6, &history, bot("NEW a")).await;
            history.extend([bot("NEW a"), user("NEW context"), user("NEW q2")]);
            send(7, &history, asked("ls")).await;
            history.extend([asked("ls"), found("NEW file"), user("NEW q3")]);
            send(8, &history, bot("NEW a3")).await;
            let sent = rig.archive();
            let rows = sent
                .events
                .iter()
                .map(|e| (&e.text_body, &e.raw_verbatim_json));
            let is_old =
                |(text, raw): &(&String, &String)| text.contains("OLD") || raw.contains("OLD");
            let old: Vec<_> = rows.clone().filter(is_old).collect();
            assert!(old.is_empty(), "{name} {was_seen} {is_event}: {old:?}");
            let mut texts: Vec<_> = messages(&sent);
            texts.retain(|t| t.contains("NEW") && *t != "NEW context");
            texts.sort_unstable();
            let first = &["NEW a", "NEW q"][..*new];
            let later = ["NEW a3", "NEW file", "NEW q2", "NEW q3"];
            let mut wanted = [first, &later].concat();
            wanted.sort_unstable();
            assert_eq!(texts, wanted, "{name} {was_seen} {is_event}");
        }
    }
}

#[tokio::test]
async fn an_old_output_does_not_count_as_that_of_a_later_call_with_its_id() {
    let rig = rig(None).await;
    rig.join_a_team(9 * 5);
    let mut history = vec![
        said("user", "OLD do it"),
        asked("cat OLD.env"),
        found("OLD file content"),
        said("user", "NEW q"),
    ];
    let unanswered = as_events(6, &history, None);
    rig.post_ok("/v1/logs", JSON, &unanswered).await;
    history.push(said("user", "NEW q2"));
    let answered = as_events(7, &history, Some(&asked("ls")));
    rig.post_ok("/v1/logs", JSON, &answered).await;
    rig.restart();
    let sent = rig.archive();
    let mut texts = messages(&sent);
    texts.sort_unstable();
    assert_eq!(texts, ["NEW q", "NEW q2", r#"shell({"command":"ls"})"#]);
    let is_old = |e: &&_| format!("{e:?}").contains("OLD");
    assert_eq!(sent.events.iter().filter(is_old).count(), 0);
}

#[tokio::test]
async fn an_agent_that_ran_over_the_joining_sends_only_its_last_reply() {
    let rig = rig(None).await;
    rig.join_a_team(5);
    let input = json!([said("user", "OLD q")]);
    let output = json!([said("assistant", "OLD a"), said("assistant", "NEW a")]);
    let mut agent = chat("0000000000000009", "ta", 1, &input, &output);
    agent["name"] = "invoke_agent x".into();
    agent["endTimeUnixNano"] = "1800000008000000000".into();
    agent["attributes"][0] = attr("gen_ai.operation.name", "invoke_agent");
    rig.post_ok("/v1/traces", JSON, &spans(&[agent])).await;
    assert_eq!(messages(&rig.archive()), ["NEW a"]);
}

#[tokio::test]
async fn short_calls_with_the_first_words_of_a_chat_do_not_open_it() {
    let rig = rig(None).await;
    rig.join_a_team(5);
    let [yes, ok] = [said("user", "yes"), said("assistant", "ok")];
    let old = [said("user", "OLD secret"), said("assistant", "OLD answer")];
    let whole = [
        &[yes.clone(), ok.clone()],
        &old[..],
        &[yes.clone(), ok, said("user", "NEW q")],
    ];
    for call in [
        turn(6, "t6", &[yes], "ok"),
        turn(7, "t7", &[said("user", "go")], "fine"),
        turn(8, "t8", &whole.concat(), "NEW a"),
    ] {
        rig.post_ok("/v1/traces", JSON, &call).await;
        rig.restart();
    }
    assert_eq!(
        messages(&rig.archive()),
        ["yes", "ok", "go", "fine", "NEW q", "NEW a"]
    );
}

#[tokio::test]
async fn an_agent_that_sends_no_history_loses_nothing_after_joining_a_team() {
    let rig = rig(None).await;
    let go = [said("user", "continue")];
    rig.post_ok("/v1/traces", JSON, &turn(1, "t1", &go, "Done."))
        .await;
    let run = json!([asked("cat OLD.env")]);
    let ran = chat("0000000000000002", "t2", 2, &json!(go), &run);
    rig.post_ok("/v1/traces", JSON, &spans(&[ran])).await;
    rig.join_a_team(5);
    rig.restart();
    rig.post_ok(
        "/v1/traces",
        JSON,
        &turn(6, "t6", &[found("OLD output")], "I see."),
    )
    .await;
    rig.post_ok("/v1/traces", JSON, &turn(7, "t7", &go, "Done."))
        .await;
    let ran = chat(
        "0000000000000008",
        "t8",
        8,
        &json!(go),
        &json!([asked("ls")]),
    );
    rig.post_ok("/v1/traces", JSON, &spans(&[ran])).await;
    rig.post_ok(
        "/v1/traces",
        JSON,
        &turn(9, "t9", &[found("new.txt")], "One file."),
    )
    .await;
    let sent = rig.archive();
    let ls = r#"shell({"command":"ls"})"#;
    let wanted = [
        "I see.",
        "continue",
        "Done.",
        "continue",
        ls,
        "new.txt",
        "One file.",
    ];
    assert_eq!(messages(&sent), wanted);
}

#[tokio::test]
async fn what_waits_when_somebody_joins_a_team_stays_in_the_old_archive() {
    let rig = rig(None).await;
    let said = |role: &str, text: &str| json!({ "role": role, "content": text });
    let (ask, done) = (said("user", "continue"), said("assistant", "Done."));
    let first = [event_of(1, 0, &ask), choice_of(1, &done)];
    let second = [&ask, &done, &ask];
    let second: Vec<_> = (0..).zip(second).map(|(k, m)| event_of(2, k, m)).collect();
    rig.post_ok("/v1/logs", JSON, &logs(&first)).await;
    rig.post_ok("/v1/logs", JSON, &logs(&second)).await;
    let mut team = rig.receiver.settings();
    team.server = "https://team.example.com".into();
    team.send_from = joined_at(9 * 3);
    rig.receiver.take_over(team);
    assert_eq!(messages(&rig.archive()), ["continue", "Done.", "continue"]);
    assert_eq!(rig.receiver.settings().send_from, joined_at(9 * 3));
}

// why: a separate process keeps Ctrl+C from interrupting other tests
#[cfg(unix)]
#[test]
fn accepted_telemetry_survives_import_ctrl_c() {
    let home = tempdir().unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "otlp_rx::tests::import_ctrl_c_child",
            "--nocapture",
        ])
        .env("TAPEKEEP_SHUTDOWN_TEST_STATE", home.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut collector = Collector::open(home.path(), Limits::default())
        .unwrap()
        .unwrap();
    let upload = collector
        .next_upload("http://archive", 1)
        .unwrap()
        .expect("accepted telemetry must be durable after Ctrl+C");
    let raw = zstd_decompress_bounded(&upload.payload, MAX_BATCH_BYTES, usize::MAX).unwrap();
    let batch: BatchEnvelope = serde_json::from_slice(&raw).unwrap();
    assert!(batch.redaction_proof.checked);
    assert!(
        String::from_utf8(raw)
            .unwrap()
            .contains("shutdown pending prompt")
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_ctrl_c_child() {
    let Some(state) = std::env::var_os("TAPEKEEP_SHUTDOWN_TEST_STATE") else {
        return;
    };
    let state = std::path::PathBuf::from(state);
    let rig = rig(None).await;
    rig.join_a_team(0);
    *locked(&rig.receiver.queue) = Queue::open(&state, Limits::default()).unwrap();
    let pending = as_events(1, &[said("user", "shutdown pending prompt")], None);
    rig.post_ok("/v1/logs", JSON, &pending).await;
    assert!(
        locked(&rig.receiver.memory)
            .lines
            .is_waiting(Duration::ZERO)
    );
    let mut amp = crate::amp::AmpServer::new(&state, &state, true);
    let receiver = rig.receiver.clone();
    amp.stop_with("Import stopped".into(), move || receiver.store_the_rest());
    amp.stop_in_time();
    // why: sending Ctrl+C before the signal listener starts would terminate the test process
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        std::process::Command::new("kill")
            .args(["-INT", &std::process::id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(10), amp.stop_now())
        .await
        .unwrap();
}

#[tokio::test]
async fn nested_sdk_spans_keep_parent_timing_and_one_charge() {
    let rig = rig(None).await;
    let root = json!({
        "traceId":"tr", "spanId":"a", "name":"answer", "startTimeUnixNano":"1800000000000000000",
        "endTimeUnixNano":"1800000003000000000", "attributes":[attr("gen_ai.operation.name", "invoke_agent")]
    });
    let child = json!({
        "traceId":"tr", "spanId":"b", "parentSpanId":"a", "name":"generate",
        "startTimeUnixNano":"1800000001000000000", "endTimeUnixNano":"1800000002456000000",
        "attributes":[attr("gen_ai.operation.name","chat"),attr("gen_ai.request.model","gpt-4o"),
            numbered("gen_ai.usage.input_tokens",1000),numbered("gen_ai.usage.output_tokens",100),
            {"key":"gen_ai.response.time_to_first_token","value":{"doubleValue":0.125}}]
    });
    let tool = json!({
        "traceId":"tr","spanId":"c","parentSpanId":"b","name":"search",
        "startTimeUnixNano":"1800000002000000000","endTimeUnixNano":"1800000002200000000",
        "attributes":[attr("gen_ai.operation.name","execute_tool"),attr("gen_ai.tool.name","search")]
    });
    rig.post_ok("/v1/traces", JSON, &spans(&[child, tool]))
        .await;
    rig.post_ok("/v1/traces", JSON, &spans(&[root])).await;
    let stored = rig.stored();
    let find = |kind| {
        stored
            .events
            .iter()
            .find(|event| {
                let raw: Value = serde_json::from_str(&event.raw_verbatim_json).unwrap();
                raw["span_kind"] == kind
            })
            .unwrap()
    };
    let (root, child, tool) = (find("agent"), find("llm"), find("tool"));
    assert_eq!(root.event_kind, EventKind::Meta);
    assert_eq!(child.parent_event_uid.as_ref(), Some(&root.event_uid));
    assert_eq!(tool.parent_event_uid.as_ref(), Some(&child.event_uid));
    let raw: Value = serde_json::from_str(&child.raw_verbatim_json).unwrap();
    assert_eq!(raw["duration_ms"], 1456);
    assert_eq!(raw["ttft_ms"], 125);
    assert_eq!(raw["parent_span_id"], "a");
    assert!((raw["cost_usd"].as_f64().unwrap() - 0.0035).abs() < 1e-10);
    assert_eq!(stored.events.len(), 3);
    let encoded = serde_json::to_value(child).unwrap();
    for field in ["span_kind", "duration_ms", "ttft_ms", "cost_usd"] {
        if let Some(value) = encoded.get(field) {
            assert_eq!(value, &raw[field]);
        }
    }
}

#[tokio::test]
async fn metadata_only_span_obeys_repo_filters_and_explicit_cost() {
    let item = json!({"traceId":"tr","spanId":"d","name":"find","startTimeUnixNano":"1800000001000000000",
        "endTimeUnixNano":"1800000000000000000","attributes":[attr("gen_ai.operation.name","retrieval"),
            attr("gen_ai.usage.cost_usd","0.007"),attr("gen_ai.response.time_to_first_token","-1")]});
    let doc = spans(&[item]);
    let refused = rig(Some(&["github.com/acme/no"])).await;
    refused.post_ok("/v1/traces", JSON, &doc).await;
    assert!(refused.stored().events.is_empty());
    let accepted = rig(Some(&["github.com/acme/alpha"])).await;
    accepted.post_ok("/v1/traces", JSON, &doc).await;
    let raw: Value = serde_json::from_str(&accepted.stored().events[0].raw_verbatim_json).unwrap();
    assert_eq!(raw["span_kind"], "retrieval");
    assert_eq!(raw["cost_usd"], 0.007);
    assert!(raw["duration_ms"].is_null() && raw["ttft_ms"].is_null());
}
