// why: a read must return everything that was stored or fail, never part of it as if it were all

#![allow(clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use reqwest::Client;
use serde_json::{Value, json};
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, TokenScope,
    hash_password_sync, mint_scoped_token,
};
use tapekeep_schema::{
    BatchEnvelope, DAMAGED_ENTRIES_HEADER, EventKind, EventRecord, HarnessKind, RedactionProof,
    SessionLink, SessionUpsert, ToolCallRecord, ToolStatus, Visibility, WIRE_SCHEMA_VERSION,
};
use tapekeep_server::{AppState, build_router, tokens_css::render_tokens_css};
use tapekeep_store::{ArchiveStore, CallerContext, NewTokenParams};
use tokio::net::TcpListener;

use common::{Database, TestArchive, empty_archive, run_on_postgres};

const LONG_SESSION_EVENTS: usize = 1_234;

struct Archive {
    store: Arc<dyn ArchiveStore>,
    base_url: String,
    read_token: String,
    ingest_hash: Vec<u8>,
    http: Client,
    archive: TestArchive,
}

impl Archive {
    async fn start() -> Self {
        let archive = empty_archive().await;
        let store = Arc::clone(&archive.store);
        let team = store
            .ensure_team("engineering", "Engineering", Visibility::Team)
            .await
            .unwrap();
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("kwalsh", &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let ctx = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: "kwalsh".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let ingest = mint_scoped_token(TokenScope::Ingest);
        let read = mint_scoped_token(TokenScope::McpRead);
        for (tok, scope) in [(&ingest, TokenScope::Ingest), (&read, TokenScope::McpRead)] {
            store
                .insert_token(
                    NewTokenParams {
                        token_id: &tok.token_id,
                        token_hash: &tok.token_hash,
                        token_prefix: &tok.prefix,
                        owner_operator_id: &op.operator_id,
                        team_id: &team.team_id,
                        actor_handle: "kwalsh",
                        scope,
                        allowed_repos: None,
                        expires_at: None,
                    },
                    &ctx,
                )
                .await
                .unwrap();
        }
        let state = AppState {
            store: Arc::clone(&store),
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::new(
                Duration::from_secs(60),
                20,
                Duration::from_secs(10),
            ),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "sqlite-wal".into(),
            binary_sha256: "test-sha256".into(),
            secure_cookies: false,
            tokens_css: render_tokens_css(),
            trusted_proxies: Vec::new(),
            public_url: None,
            mcp_oauth: Default::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });
        Self {
            store,
            base_url,
            read_token: read.plaintext,
            ingest_hash: ingest.token_hash.to_vec(),
            http: Client::new(),
            archive,
        }
    }

    async fn ingest(&self, sessions: Vec<SessionUpsert>, events: Vec<EventRecord>) {
        let batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_test".into(),
            host_label: "laptop".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "test".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions,
            events,
        };
        let key = tapekeep_schema::new_ulid();
        self.store
            .ingest_batch(&self.ingest_hash, &key, &batch)
            .await
            .unwrap();
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(format!("{}{path}", self.base_url))
            .bearer_auth(&self.read_token)
            .send()
            .await
            .unwrap()
    }

    async fn get_json(&self, path: &str) -> Value {
        let resp = self.get(path).await;
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        resp.json().await.unwrap()
    }

    async fn mcp(&self, session: Option<&str>, body: Value) -> reqwest::Response {
        let mut req = self
            .http
            .post(format!("{}/mcp", self.base_url))
            .bearer_auth(&self.read_token)
            .json(&body);
        if let Some(sid) = session {
            req = req.header("mcp-session-id", sid);
        }
        req.send().await.unwrap()
    }

    async fn mcp_tool(&self, name: &str, arguments: Value) -> Value {
        let init = self
            .mcp(
                None,
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            )
            .await;
        let sid = init.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_string();
        self.mcp(
            Some(&sid),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
        )
        .await
        .json()
        .await
        .unwrap()
    }
}

fn at(second: usize) -> DateTime<Utc> {
    DateTime::from_timestamp(1_766_000_000 + second as i64, 0).unwrap()
}

fn session(uid: &str, started: usize) -> SessionUpsert {
    SessionUpsert {
        session_uid: uid.into(),
        harness: HarnessKind::ClaudeCode,
        external_session_id: format!("ext-{uid}"),
        parent_session_uid: None,
        parent_link: None,
        parent_call_id: None,
        title: Some(format!("Session {uid}")),
        repo_slug: Some("github.com/acme/api".into()),
        git_branch: None,
        cwd_hash: None,
        primary_model: Some("claude-opus-4-6".into()),
        visibility: Some(Visibility::Team),
        title_from_tool: false,
        started_at: at(started),
    }
}

fn message(session_uid: &str, n: usize, text: &str) -> EventRecord {
    let (kind, role) = if n.is_multiple_of(2) {
        (EventKind::UserMsg, "user")
    } else {
        (EventKind::AssistantMsg, "assistant")
    };
    let event_uid = format!("{session_uid}-{n:05}");
    let raw = json!({
        "type": role, "uuid": event_uid, "sessionId": format!("ext-{session_uid}"),
        "timestamp": at(n).to_rfc3339(),
        "message": { "role": role, "content": [{ "type": "text", "text": text }] }
    });
    EventRecord {
        event_uid,
        session_uid: session_uid.into(),
        seq_num: n as i64,
        parent_event_uid: None,
        event_kind: kind,
        role: Some(role.into()),
        model: None,
        occurred_at: at(n),
        text_body: text.into(),
        tool_call: None,
        usage: None,
        files_touched: Vec::new(),
        redaction_count: 0,
        raw_verbatim_json: raw.to_string(),
        duration_ms: None,
        ttft_ms: None,
        cost_usd: None,
        cost_estimated: None,
        span_kind: None,
    }
}

async fn archive_with_long_session() -> Archive {
    let a = Archive::start().await;
    let events = (0..LONG_SESSION_EVENTS)
        .map(|n| message("ses_long", n, &format!("message {n}")))
        .collect();
    a.ingest(vec![session("ses_long", 0)], events).await;
    a
}

async fn archive_with_sessions(count: usize) -> Archive {
    let a = Archive::start().await;
    let uids: Vec<String> = (0..count).map(|n| format!("ses_{n:04}")).collect();
    a.ingest(
        uids.iter()
            .enumerate()
            .map(|(n, uid)| session(uid, n))
            .collect(),
        uids.iter().map(|uid| message(uid, 0, "hello")).collect(),
    )
    .await;
    a
}

fn event_uids(jsonl: &str) -> Vec<String> {
    jsonl
        .lines()
        .map(|l| {
            let row: Value = serde_json::from_str(l).unwrap();
            row["event_uid"].as_str().unwrap().to_string()
        })
        .collect()
}

#[tokio::test]
async fn export_of_a_long_session_has_every_event_once_and_in_order() {
    let a = archive_with_long_session().await;
    let expected: Vec<String> = (0..LONG_SESSION_EVENTS)
        .map(|n| format!("ses_long-{n:05}"))
        .collect();

    let one = a
        .get("/v1/export?format=jsonl&session=ses_long")
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(event_uids(&one), expected);

    let all = a.get("/v1/export?format=jsonl").await.text().await.unwrap();
    assert_eq!(event_uids(&all), expected);

    let bundle = a
        .get("/v1/export?format=raw-bundle&session=ses_long")
        .await
        .bytes()
        .await
        .unwrap();
    let tar = unpacked_bundle(&bundle);
    assert_eq!(tar.matches(r#""sessionId""#).count(), LONG_SESSION_EVENTS);
}

#[tokio::test]
async fn trace_api_returns_as_many_events_as_asked_for_and_pages_on_from_there() {
    let a = archive_with_long_session().await;
    let default = a.get_json("/v1/sessions/ses_long").await;
    assert_eq!(
        default["events"].as_array().unwrap().len(),
        LONG_SESSION_EVENTS
    );

    let first = a.get_json("/v1/sessions/ses_long?limit=1000").await;
    let rest = a
        .get_json("/v1/sessions/ses_long?limit=1000&offset=1000")
        .await;
    assert_eq!(first["events"].as_array().unwrap().len(), 1000);
    let rest = rest["events"].as_array().unwrap();
    assert_eq!(rest.len(), LONG_SESSION_EVENTS - 1000);
    assert_eq!(rest[0]["event_uid"], "ses_long-01000");

    // why: newer programs send both, and an older server knows only the offset
    let after = a
        .get_json("/v1/sessions/ses_long?limit=1000&offset=7&after=ses_long-00999")
        .await;
    assert_eq!(after["events"].as_array().unwrap(), rest);
    let unknown = a.get("/v1/sessions/ses_long?after=ses_other-00001").await;
    assert_eq!(unknown.status().as_u16(), 404);
}

#[tokio::test]
async fn an_export_through_mcp_is_in_the_audit_log_like_one_over_http() {
    let a = archive_with_sessions(1).await;
    let teams = a.store.list_teams().await.unwrap();
    let admin = CallerContext {
        workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
        actor_type: "operator".into(),
        actor_id: "test".into(),
        actor_handle: "kwalsh".into(),
        role: OperatorRole::Owner,
        team_ids: teams.into_iter().map(|t| t.team_id).collect(),
        token_id: None,
        token_scope: None,
        allowed_repos: None,
    };
    let exports = async || {
        let log = a.store.list_audit(&admin, 100).await.unwrap();
        log.into_iter()
            .filter(|e| e.action == "export.run")
            .collect::<Vec<_>>()
    };
    a.mcp_tool("search_traces", json!({"query": "step"})).await;
    assert!(exports().await.is_empty(), "a search is not an export");
    a.mcp_tool("export_slice", json!({"format": "jsonl"})).await;
    let log = exports().await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].actor_handle, "kwalsh");
    assert_eq!(log[0].target_id.as_deref(), Some("jsonl"));
    assert!(
        log[0].detail_json.contains("\"via\":\"mcp\""),
        "{}",
        log[0].detail_json
    );
}

#[tokio::test]
async fn listing_and_exporting_many_sessions_includes_all_of_them() {
    let a = archive_with_sessions(2_350).await;

    let listed = a.get_json("/v1/sessions?limit=5000").await;
    assert_eq!(listed.as_array().unwrap().len(), 2_350);

    let jsonl = a.get("/v1/export?format=jsonl").await.text().await.unwrap();
    let uids: HashSet<String> = event_uids(&jsonl).into_iter().collect();
    assert_eq!(uids.len(), 2_350);

    let limited = a
        .get("/v1/export?format=jsonl&limit=7")
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(limited.lines().count(), 7);
}

fn unpacked_bundle(bundle: &[u8]) -> String {
    let mut tar = String::new();
    zstd::stream::read::Decoder::new(bundle)
        .unwrap()
        .read_to_string(&mut tar)
        .unwrap();
    tar
}

async fn damaged_in(a: &Archive, path: &str) -> String {
    let asked = a.http.get(format!("{}{path}", a.base_url));
    let asked = asked.bearer_auth(&a.read_token).header("te", "trailers");
    let answer = asked.send().await.unwrap();
    let at_the_start = answer.headers().get(DAMAGED_ENTRIES_HEADER).cloned();
    let body = reqwest::Body::from(answer).collect().await.unwrap();
    let at_the_end = body
        .trailers()
        .and_then(|t| t.get(DAMAGED_ENTRIES_HEADER).cloned());
    let count = at_the_start.or(at_the_end).unwrap();
    count.to_str().unwrap().to_string()
}

#[tokio::test]
async fn an_output_that_repeats_one_line_is_there_and_an_unreadable_one_is_named() {
    let a = Archive::start().await;
    let line = "warning: unused variable in src/main.rs\n";
    let outputs = [2_000, 84_000, 300_000, 3_900_000].map(|size| line.repeat(size / line.len()));
    let events: Vec<_> = outputs
        .iter()
        .enumerate()
        .map(|(n, text)| {
            let mut event = message("ses_big", n, text);
            event.text_body = format!("{line}…");
            event
        })
        .collect();
    let raw: Vec<_> = events.iter().map(|e| e.raw_verbatim_json.clone()).collect();
    a.ingest(vec![session("ses_big", 0)], events).await;
    let mut posing = message("ses_whole", 9, "hello");
    posing.raw_verbatim_json = r#"{"tapekeep_unreadable":"hello"}"#.into();
    a.ingest(vec![session("ses_whole", 0)], vec![posing]).await;

    let read = async |path: &str| a.get(path).await.bytes().await.unwrap();
    let export = "/v1/export?session=ses_big&format=";
    let jsonl = format!("{export}jsonl");
    let rows = async || -> Vec<Value> {
        let text = String::from_utf8(read(&jsonl).await.to_vec()).unwrap();
        let rows = text.lines().map(|l| serde_json::from_str(l).unwrap());
        rows.collect()
    };
    let detail = a.get_json("/v1/sessions/ses_big?raw=true").await;
    let exported = rows().await;
    let bundle = unpacked_bundle(&read(&format!("{export}raw-bundle")).await);
    for (n, raw) in raw.iter().enumerate() {
        let size = raw.len();
        for (place, event) in [("API", &detail["events"][n]), ("export", &exported[n])] {
            let got = event["raw_verbatim_json"].as_str();
            assert!(got == Some(raw), "{place}: {size} bytes are missing");
        }
        assert!(bundle.contains(raw), "raw bundle: {size} bytes are missing");
    }

    let spoil = [
        "UPDATE events SET raw_zstd = substr(raw_zstd, 1, 20) WHERE seq_num = 1",
        "UPDATE events SET raw_bytes_uncomp = raw_bytes_uncomp - 1 WHERE seq_num = 2",
        "UPDATE events SET raw_zstd = (SELECT raw_zstd FROM events WHERE seq_num = 0),
             raw_bytes_uncomp = (SELECT raw_bytes_uncomp FROM events WHERE seq_num = 0),
             zstd_dict_id = (SELECT zstd_dict_id FROM events WHERE seq_num = 0) WHERE seq_num = 3",
    ];
    match &a.archive.database {
        Database::Sqlite(path) => {
            let conn = rusqlite::Connection::open(path).unwrap();
            for sql in spoil {
                assert_eq!(conn.execute(sql, []).unwrap(), 1);
            }
        }
        Database::Postgres(url) => run_on_postgres(url, &spoil).await,
    }
    let detail = a.get_json("/v1/sessions/ses_big?raw=true").await;
    let exported = rows().await;
    for event in [&detail["events"][0], &exported[0]] {
        assert_eq!(event["raw_verbatim_json"], *raw[0]);
        assert_eq!(event["text_body"], format!("{line}…"));
    }
    let note = "could not read the original of this entry";
    for n in 1..4 {
        for event in [&detail["events"][n], &exported[n]] {
            for field in ["raw_verbatim_json", "text_body"] {
                let said = event[field].as_str().unwrap();
                assert!(said.contains(note), "{field}: {said}");
            }
            assert!(event["text_body"].as_str().unwrap().starts_with(line));
        }
    }
    let bundle = unpacked_bundle(&read(&format!("{export}raw-bundle")).await);
    assert_eq!(bundle.matches(note).count(), 3);
    for format in ["jsonl", "chat-openai", "raw-bundle"] {
        assert_eq!(damaged_in(&a, &format!("{export}{format}")).await, "3");
        let whole = format!("/v1/export?session=ses_whole&format={format}");
        assert_eq!(damaged_in(&a, &whole).await, "0");
    }
    for format in ["chat-openai", "chat-anthropic", "eval-cases"] {
        let text = String::from_utf8(read(&format!("{export}{format}")).await.to_vec()).unwrap();
        assert!(text.contains(note), "{format}: {text}");
    }
}

#[tokio::test]
async fn export_fails_when_a_session_cannot_be_read() {
    let a = archive_with_sessions(3).await;
    match &a.archive.database {
        Database::Sqlite(path) => {
            let changed = rusqlite::Connection::open(path)
                .unwrap()
                .execute(
                    "UPDATE events SET text_body = x'ff' WHERE session_uid = 'ses_0001'",
                    [],
                )
                .unwrap();
            assert_eq!(changed, 1);
        }
        Database::Postgres(url) => {
            run_on_postgres(
                url,
                &[
                    "ALTER TABLE events ALTER COLUMN text_body DROP NOT NULL",
                    "UPDATE events SET text_body = NULL WHERE session_uid = 'ses_0001'",
                ],
            )
            .await;
        }
    }

    let parquet = a.get("/v1/export?format=parquet").await;
    assert_eq!(parquet.status().as_u16(), 500);

    let jsonl = async {
        a.http
            .get(format!("{}/v1/export?format=jsonl", a.base_url))
            .bearer_auth(&a.read_token)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await
    }
    .await;
    assert!(
        jsonl.is_err(),
        "a broken session must not give a download that looks complete"
    );
}

#[tokio::test]
async fn mcp_export_reads_past_the_first_100_events_and_says_when_it_is_cut() {
    let a = Archive::start().await;
    let events = (0..150)
        .map(|n| message("ses_mcp", n, &format!("step {n}")))
        .collect();
    a.ingest(vec![session("ses_mcp", 0)], events).await;

    let full = a
        .mcp_tool(
            "export_slice",
            json!({ "format": "eval-cases", "max_tokens": 16000 }),
        )
        .await;
    let text = full["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(r#""final_resolution":"step 149""#), "{text}");
    assert!(!text.contains("CUT OFF HERE"));

    let cut = a
        .mcp_tool(
            "export_slice",
            json!({ "format": "jsonl", "max_tokens": 256 }),
        )
        .await;
    assert_eq!(cut["result"]["_meta"]["truncated"], true);
    assert!(
        cut["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("CUT OFF HERE")
    );
}

#[tokio::test]
async fn export_of_a_session_that_ends_exactly_on_a_page_is_complete() {
    let a = Archive::start().await;
    for (uid, count) in [("ses_a", 1000), ("ses_b", 500), ("ses_c", 1)] {
        let events = (0..count).map(|n| message(uid, n, "x")).collect();
        a.ingest(vec![session(uid, 0)], events).await;
    }
    let all = a.get("/v1/export?format=jsonl").await.text().await.unwrap();
    let uids = event_uids(&all);
    assert_eq!(uids.len(), 1501);
    assert_eq!(uids.iter().collect::<HashSet<_>>().len(), 1501);
}

#[tokio::test]
async fn since_and_until_limit_the_list_and_the_export() {
    let a = Archive::start().await;
    let day = 86_400;
    for (n, uid) in ["ses_mon", "ses_tue", "ses_wed"].into_iter().enumerate() {
        let mut only = message(uid, 0, "x");
        only.occurred_at = at(n * day);
        a.ingest(vec![session(uid, n * day)], vec![only]).await;
    }
    let tuesday = at(day).format("%Y-%m-%d").to_string();
    let exact = at(day).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    for range in [
        format!("since={tuesday}&until={tuesday}"),
        format!("since={exact}&until={exact}"),
    ] {
        let listed = a.get_json(&format!("/v1/sessions?{range}")).await;
        let listed = listed.as_array().unwrap();
        assert_eq!(listed.len(), 1, "{range}");
        assert_eq!(listed[0]["session_uid"], "ses_tue", "{range}");
        let rows = a.get(&format!("/v1/export?{range}")).await;
        assert_eq!(event_uids(&rows.text().await.unwrap()), ["ses_tue-00000"]);
    }
    for path in [
        "/v1/sessions?since=yesterday",
        "/v1/export?until=12/24/2026",
    ] {
        assert_eq!(a.get(path).await.status().as_u16(), 400, "{path}");
    }
}

#[tokio::test]
async fn mcp_export_reads_on_until_the_session_ends_or_the_answer_is_full() {
    let a = archive_with_long_session().await;
    let export = |format: &'static str, max_tokens: usize| {
        let arguments = json!({ "format": format, "max_tokens": max_tokens });
        a.mcp_tool("export_slice", arguments)
    };
    let whole = export("chat-openai", 16_000).await;
    let text = whole["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(whole["result"]["_meta"]["truncated"], false);
    assert!(text.contains(&format!("message {}\"", LONG_SESSION_EVENTS - 1)));

    let cut = export("chat-openai", 2_000).await;
    assert_eq!(cut["result"]["_meta"]["truncated"], true);

    let case = export("eval-cases", 16_000).await;
    let text = case["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(&format!("message {}\"", LONG_SESSION_EVENTS - 1)));
}

#[tokio::test]
async fn eval_case_of_a_long_output_is_whole_in_the_file_and_short_over_mcp() {
    let a = Archive::start().await;
    let whole = format!("{}error at the end", "building\n".repeat(20_000));
    let mut failed = message("ses_long", 1, &format!("{}…", &whole[..512]));
    failed.event_kind = EventKind::ToolResult;
    failed.tool_call = Some(ToolCallRecord {
        started_session_uid: None,
        call_id: Some("toolu_1".into()),
        tool_name: "Bash".into(),
        status: ToolStatus::Error,
        exit_code: Some(1),
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    });
    failed.raw_verbatim_json = json!({ "message": { "content": [
        { "type": "tool_result", "tool_use_id": "toolu_1", "content": whole }
    ] } })
    .to_string();
    let events = vec![
        message("ses_long", 0, "build it"),
        failed,
        message("ses_long", 2, "it is fixed"),
    ];
    a.ingest(vec![session("ses_long", 0)], events).await;

    let file = a
        .get_json("/v1/export?format=eval-cases&session=ses_long")
        .await;
    assert_eq!(file["failing_output"], whole);

    let arguments = json!({ "format": "eval-cases", "max_tokens": 16_000 });
    let answer = a.mcp_tool("export_slice", arguments).await;
    assert_eq!(answer["result"]["_meta"]["truncated"], false);
    let text = answer["result"]["content"][0]["text"].as_str().unwrap();
    for part in ["error at the end", "characters left out", "it is fixed"] {
        assert!(text.contains(part), "{part} is missing: {text}");
    }
}

#[tokio::test]
async fn mcp_chat_export_has_the_arguments_of_a_tool_call() {
    let a = Archive::start().await;
    let mut call = message("ses_tool", 1, "Bash(...)");
    call.event_kind = EventKind::ToolCall;
    call.tool_call = Some(ToolCallRecord {
        started_session_uid: None,
        call_id: Some("toolu_1".into()),
        tool_name: "Bash".into(),
        status: ToolStatus::Ok,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    });
    call.raw_verbatim_json = json!({
        "type": "assistant",
        "message": { "role": "assistant", "content": [{
            "type": "tool_use", "id": "toolu_1", "name": "Bash",
            "input": { "command": "cargo test --workspace" }
        }] }
    })
    .to_string();
    a.ingest(
        vec![session("ses_tool", 0)],
        vec![message("ses_tool", 0, "run the tests"), call],
    )
    .await;
    for format in ["chat-openai", "chat-anthropic"] {
        let out = a
            .mcp_tool("export_slice", json!({ "format": format }))
            .await;
        let text = out["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("cargo test --workspace"), "{format}: {text}");
    }
}

async fn archive_with_a_family() -> Archive {
    let a = Archive::start().await;
    let below = |uid: &str, started: usize, parent: &str, link, call: Option<&str>| {
        let mut ses = session(uid, started);
        ses.parent_session_uid = Some(parent.into());
        ses.parent_link = Some(link);
        ses.parent_call_id = call.map(str::to_string);
        ses
    };
    let mut call = message("ses_chat", 1, "Agent(look)");
    call.event_kind = EventKind::ToolCall;
    call.tool_call = Some(ToolCallRecord {
        started_session_uid: None,
        call_id: Some("call-1".into()),
        tool_name: "Agent".into(),
        status: ToolStatus::Ok,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    });
    let mut events = vec![message("ses_chat", 0, "hello"), call];
    for uid in ["ses_agent", "ses_deep", "ses_fork"] {
        events.push(message(uid, 0, "hello"));
    }
    a.ingest(
        vec![
            session("ses_chat", 0),
            below(
                "ses_agent",
                1,
                "ses_chat",
                SessionLink::SubAgent,
                Some("call-1"),
            ),
            below("ses_deep", 2, "ses_agent", SessionLink::SubAgent, None),
            below("ses_fork", 3, "ses_chat", SessionLink::Fork, None),
        ],
        events,
    )
    .await;
    a
}

fn uids(list: &Value) -> Vec<&str> {
    let list = list.as_array().unwrap();
    list.iter()
        .map(|s| s["session_uid"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn every_way_to_read_says_which_chat_a_sub_agent_belongs_to() {
    let a = archive_with_a_family().await;

    let family = a.get_json("/v1/sessions/ses_chat/family").await;
    assert_eq!(uids(&family["parents"]), Vec::<&str>::new());
    assert_eq!(uids(&family["sub_agents"]), ["ses_deep", "ses_agent"]);
    assert_eq!(uids(&family["forks"]), ["ses_fork"]);
    let family = a.get_json("/v1/sessions/ses_deep/family").await;
    assert_eq!(uids(&family["parents"]), ["ses_chat", "ses_agent"]);

    let list = a.get_json("/v1/sessions?family=true").await;
    let row = |uid: &str| {
        let rows = list.as_array().unwrap();
        rows.iter().find(|r| r["session_uid"] == uid).unwrap()
    };
    assert_eq!(row("ses_chat")["sub_agents"], 2);
    assert_eq!(row("ses_agent")["parent_session_uid"], "ses_chat");
    assert_eq!(row("ses_agent")["parent_link"], "sub_agent");
    assert_eq!(row("ses_agent")["parent_call_id"], "call-1");
    assert_eq!(row("ses_agent")["started_by_event"], "ses_chat-00001");
    assert_eq!(row("ses_fork")["parent_link"], "fork");
    let plain = a.get_json("/v1/sessions").await;
    assert!(plain[0].get("sub_agents").is_none());
    let main = a.get_json("/v1/sessions?kind=main").await;
    assert_eq!(uids(&main), ["ses_fork", "ses_chat"]);
    let agents = a.get_json("/v1/sessions?kind=subagents").await;
    assert_eq!(uids(&agents), ["ses_deep", "ses_agent"]);
    assert_eq!(
        a.get("/v1/sessions?kind=other").await.status().as_u16(),
        400
    );

    let chat = a.get_json("/v1/sessions/ses_chat").await;
    let started: Vec<_> = chat["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["started_session_uid"].as_str())
        .collect();
    assert_eq!(started, [None, Some("ses_agent")]);

    let text = |answer: Value| answer["result"]["content"][0]["text"].to_string();
    let trace = a
        .mcp_tool("get_trace", json!({ "session_uid": "ses_deep" }))
        .await;
    let trace = text(trace);
    for part in ["ses_chat", "ses_agent", "Session ses_agent", "sub_agent"] {
        assert!(trace.contains(part), "{part}: {trace}");
    }
    let found = text(a.mcp_tool("search_traces", json!({})).await);
    for part in ["parent_session_uid", "sub_agents", "fork"] {
        assert!(found.contains(part), "{part}: {found}");
    }

    let rows = a
        .get("/v1/export?format=jsonl&session=ses_agent")
        .await
        .text()
        .await
        .unwrap();
    let row: Value = serde_json::from_str(rows.lines().next().unwrap()).unwrap();
    assert_eq!(row["parent_session_uid"], "ses_chat");
    assert_eq!(row["parent_link"], "sub_agent");
}
