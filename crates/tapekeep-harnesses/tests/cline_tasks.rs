#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{Value, json};
use tapekeep_harnesses::{ClineAdapter, DiscoveredSource, DiscoveryConfig, HarnessAdapter};
use tapekeep_schema::{
    EventKind, EventRecord, HarnessKind, SessionLink, SessionUpsert, ToolStatus,
};
use tapekeep_spool::SourceCheckpoint;

struct Genuine {
    folder: &'static str,
    api: &'static str,
    ui: &'static str,
    history_item: Option<&'static str>,
}

const ROO: Genuine = Genuine {
    folder: "rooveterinaryinc.roo-cline",
    api: include_str!("fixtures/roo-code-3.54.0/api_conversation_history.json"),
    ui: include_str!("fixtures/roo-code-3.54.0/ui_messages.json"),
    history_item: Some(include_str!("fixtures/roo-code-3.54.0/history_item.json")),
};
const KILO: Genuine = Genuine {
    folder: "kilocode.kilo-code",
    api: include_str!("fixtures/kilo-code-5.16.2/api_conversation_history.json"),
    ui: include_str!("fixtures/kilo-code-5.16.2/ui_messages.json"),
    history_item: None,
};
const CLINE: Genuine = Genuine {
    folder: "saoudrizwan.claude-dev",
    api: include_str!("fixtures/cline-3.89.2/api_conversation_history.json"),
    ui: include_str!("fixtures/cline-3.89.2/ui_messages.json"),
    history_item: None,
};

struct Home {
    dir: tempfile::TempDir,
    task: PathBuf,
    checkpoint: Option<SourceCheckpoint>,
    sessions: BTreeMap<String, SessionUpsert>,
    events: BTreeMap<String, EventRecord>,
}

impl Home {
    fn new(g: &Genuine) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let task = dir
            .path()
            .join("User/globalStorage")
            .join(g.folder)
            .join("tasks/task-1");
        std::fs::create_dir_all(&task).unwrap();
        if let Some(item) = g.history_item {
            std::fs::write(task.join("history_item.json"), item).unwrap();
        }
        Self {
            dir,
            task,
            checkpoint: None,
            sessions: BTreeMap::new(),
            events: BTreeMap::new(),
        }
    }

    fn source(&self) -> DiscoveredSource {
        let mut cfg = DiscoveryConfig::from_env();
        cfg.vscode_user_dir = Some(self.dir.path().join("User"));
        cfg.cursor_user_dir = None;
        cfg.kilo_data_dir = None;
        cfg.cline_sessions_dir = None;
        ClineAdapter.discover(&cfg).remove(0)
    }

    fn read(&mut self, api: &str, ui: &str) -> usize {
        std::fs::write(self.task.join("ui_messages.json"), ui).unwrap();
        std::fs::write(self.task.join("api_conversation_history.json"), api).unwrap();
        let out = ClineAdapter
            .poll_incremental("t", &self.source(), self.checkpoint.as_ref())
            .unwrap();
        let count = out.events.len();
        for s in out.sessions {
            self.sessions.insert(s.session_uid.clone(), s);
        }
        for e in out.events {
            self.events.entry(e.event_uid.clone()).or_insert(e);
        }
        self.checkpoint = out.next_checkpoint.or(self.checkpoint.take());
        count
    }

    fn in_order(&self) -> Vec<&EventRecord> {
        let mut events: Vec<_> = self.events.values().collect();
        events.sort_by_key(|e| e.seq_num);
        events
    }

    fn session(&self) -> &SessionUpsert {
        assert_eq!(self.sessions.len(), 1);
        self.sessions.values().next().unwrap()
    }

    fn texts(&self, kind: EventKind) -> Vec<&str> {
        self.in_order()
            .into_iter()
            .filter(|e| e.event_kind == kind)
            .map(|e| e.text_body.as_str())
            .collect()
    }

    fn tokens(&self) -> (usize, i64, i64, i64) {
        let usage: Vec<_> = self
            .events
            .values()
            .filter_map(|e| e.usage.as_ref())
            .collect();
        let keys: BTreeSet<_> = usage.iter().map(|u| &u.dedup_key).collect();
        assert_eq!(keys.len(), usage.len());
        (
            usage.len(),
            usage.iter().map(|u| u.input_tokens).sum(),
            usage.iter().map(|u| u.output_tokens).sum(),
            usage.iter().map(|u| u.cache_read_tokens).sum(),
        )
    }
}

fn read_once(g: &Genuine) -> Home {
    let mut home = Home::new(g);
    home.read(g.api, g.ui);
    home
}

fn long_answer() -> String {
    let lines: Vec<String> = (1..=90)
        .map(|n| {
            format!("{n}. Changed `file{n}.rs`, see <path>src/file{n}.rs</path>, café closed.")
        })
        .collect();
    format!(
        "All done.\n\n<result>quoted</result>\n\n{}\n\nThe end.",
        lines.join("\n")
    )
}

fn with_closing_answer(g: &Genuine, streamed: &str, answer: &str) -> Genuine {
    let mut api: Value = serde_json::from_str(g.api).unwrap();
    let mut changed = 0;
    for m in api.as_array_mut().unwrap() {
        if m["role"] != "assistant" || !m.to_string().contains("attempt_completion") {
            continue;
        }
        changed += 1;
        let blocks = m["content"].as_array_mut().unwrap();
        if blocks.len() == 1 {
            blocks[0]["text"] = format!("{streamed}\n\n<attempt_completion>\n<result>\n{answer}\n</result>\n</attempt_completion>").into();
        } else {
            blocks[1]["input"]["result"] = answer.into();
            blocks[0]["text"] = streamed.into();
            if streamed.is_empty() {
                blocks.remove(0);
            }
        }
    }
    assert_eq!(changed, 2);
    Genuine {
        api: Box::leak(api.to_string().into_boxed_str()),
        ..*g
    }
}

const PROMPTS: [&str; 2] = ["Probe one: platypus-turnstile", "Probe two: heron-lantern"];

#[test]
fn genuine_roo_and_kilo_tasks_are_read_completely() {
    for g in [ROO, KILO] {
        let home = read_once(&g);
        let session = home.session();
        assert_eq!(session.title.as_deref(), Some(PROMPTS[0]), "{}", g.folder);
        assert_eq!(session.primary_model.as_deref(), Some("mock"));
        assert!(session.cwd_hash.is_some());
        assert_eq!(home.texts(EventKind::UserMsg), PROMPTS);
        assert_eq!(
            home.texts(EventKind::AssistantMsg),
            [
                "Let me look.",
                "That worked, now a check.",
                "Writing the note.",
                "Canned reply 1: wombat-semaphore.",
                "Canned reply 1: wombat-semaphore.",
            ]
        );
        assert_eq!(home.texts(EventKind::ToolCall).len(), 5);
        assert_eq!(home.texts(EventKind::ToolResult).len(), 3);
        let failed = home.texts(EventKind::Error);
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("/missing-heron") && !failed[0].contains("<environment"));
        let events = home.in_order();
        let call = events
            .iter()
            .find(|e| e.event_kind == EventKind::Error)
            .and_then(|e| e.tool_call.as_ref())
            .unwrap();
        assert_eq!(
            (call.tool_name.as_str(), call.exit_code),
            ("execute_command", Some(2))
        );
        assert_eq!(home.tokens(), (5, 510, 110, 0));
        let ui: Value = serde_json::from_str(g.ui).unwrap();
        assert_eq!(
            session.started_at.timestamp_millis(),
            ui[0]["ts"].as_i64().unwrap()
        );
    }
}

#[test]
fn genuine_cline_3_task_with_xml_tool_calls_is_read_completely() {
    let home = read_once(&CLINE);
    let session = home.session();
    assert_eq!(session.title.as_deref(), Some(PROMPTS[0]));
    assert_eq!(session.repo_slug.as_deref(), Some("github.com/acme/alpha"));
    assert_eq!(session.primary_model.as_deref(), Some("mock"));
    assert_eq!(home.texts(EventKind::UserMsg), PROMPTS);
    assert_eq!(home.texts(EventKind::AssistantMsg).len(), 8);
    assert!(
        home.texts(EventKind::AssistantMsg)
            .iter()
            .all(|t| !t.contains('<'))
    );
    assert_eq!(home.texts(EventKind::ToolCall).len(), 8);
    assert_eq!(home.texts(EventKind::ToolResult).len(), 7);
    assert_eq!(home.tokens(), (8, 1132, 172, 80));
    let events = home.in_order();
    let ids = |kind| -> Vec<String> {
        events
            .iter()
            .filter(|e| e.event_kind == kind)
            .map(|e| e.tool_call.as_ref().unwrap().call_id.clone().unwrap())
            .collect()
    };
    assert_eq!(ids(EventKind::ToolCall)[..7], ids(EventKind::ToolResult));
    let write = events.iter().find(|e| !e.files_touched.is_empty()).unwrap();
    assert!(write.files_touched[0].path_rel.ends_with("note1.txt"));
    assert!(write.text_body.contains("axolotl"));
}

#[test]
fn token_counts_too_large_to_add_up_count_as_zero() {
    let whole = read_once(&ROO).tokens();
    let most = i64::MAX;
    let first = r#"\"tokensIn\":100,\"tokensOut\":20,\"cacheWrites\":0,\"cacheReads\":0"#;
    assert!(ROO.ui.contains(first));
    let wrong = format!(
        r#"\"tokensIn\":-{most},\"tokensOut\":20,\"cacheWrites\":{most},\"cacheReads\":{most}"#
    );
    let mut home = Home::new(&ROO);
    home.read(ROO.api, &ROO.ui.replacen(first, &wrong, 1));
    let read = home.tokens();
    assert_eq!(read, (whole.0, whole.1 - 100, whole.2, whole.3));
}

#[test]
fn older_files_without_times_or_metrics_take_them_from_the_other_file() {
    let mut api: Value = serde_json::from_str(CLINE.api).unwrap();
    for m in api.as_array_mut().unwrap() {
        let m = m.as_object_mut().unwrap();
        for field in ["ts", "metrics", "modelInfo"] {
            m.remove(field);
        }
    }
    let mut home = Home::new(&CLINE);
    home.read(&api.to_string(), CLINE.ui);
    let new = read_once(&CLINE);
    // why: without the provider's name nobody can tell whether the input includes the cached part
    assert_eq!(home.tokens(), (8, 1212, 172, 80));
    let last = |h: &Home| h.in_order().last().unwrap().occurred_at;
    let gap = last(&new) - last(&home);
    assert!(gap.num_milliseconds().abs() < 2_000, "{gap}");
}

#[test]
fn any_split_into_reads_saves_the_same_as_one_read() {
    any_split_saves_the_same([ROO, KILO, CLINE]);
}

#[test]
fn any_split_of_long_closing_answers_saves_the_same_as_one_read() {
    any_split_saves_the_same(
        [ROO, KILO, CLINE].map(|g| with_closing_answer(&g, "Summing up.", &long_answer())),
    );
}

fn any_split_saves_the_same(tasks: [Genuine; 3]) {
    for g in tasks {
        let once = read_once(&g);
        let api: Vec<Value> = serde_json::from_str(g.api).unwrap();
        let ui: Vec<Value> = serde_json::from_str(g.ui).unwrap();
        let mut seed = 0x5EED_CAFE_u64;
        for _ in 0..80 {
            let mut home = Home::new(&g);
            let mut upto = 0;
            while upto < api.len() {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                upto = (upto + 1 + (seed >> 40) as usize % 4).min(api.len());
                let now = api[upto - 1]["ts"].as_i64().unwrap();
                let shown: Vec<_> = ui
                    .iter()
                    .filter(|m| upto == api.len() || m["ts"].as_i64().unwrap() <= now)
                    .collect();
                let (text, shown) = (json!(api[..upto]).to_string(), json!(shown).to_string());
                if seed >> 63 == 1 {
                    let mut half = text.len() / 2;
                    while !text.is_char_boundary(half) {
                        half -= 1;
                    }
                    assert_eq!(home.read(&text[..half], &shown), 0);
                }
                home.read(&text, &shown);
            }
            assert_eq!(home.events, once.events, "{}", g.folder);
            assert_eq!(home.sessions, once.sessions, "{}", g.folder);
        }
    }
}

#[test]
fn refusals_errors_answers_and_split_xml_results() {
    let mut home = Home::new(&ROO);
    let result =
        |id: &str, text: &str| json!({"type": "tool_result", "tool_use_id": id, "content": text});
    let call =
        |id: &str, name: &str| json!({"type": "tool_use", "id": id, "name": name, "input": {}});
    let api = json!([
        {"role": "user", "ts": 1_797_953_000_000_i64, "content": "<task>\nfix it\n</task>"},
        {"role": "assistant", "ts": 1_797_953_001_000_i64, "reasoning_content": "hmm", "content": [
            call("a", "read_file"), call("b", "write_to_file"), call("c", "ask_followup_question"), call("d", "read_file")]},
        {"role": "user", "ts": 1_797_953_002_000_i64, "content": [
            result("a", "{\"status\":\"error\",\"message\":\"no such file\"}"),
            result("b", "The user denied this operation and responded with the message:\n<feedback>\nnot there\n</feedback>"),
            result("c", "<user_message>\nthe blue one\n</user_message>"),
            result("d", "notes about the <feedback>tag</feedback> we use")]},
        {"role": "assistant", "ts": 1_797_953_003_000_i64, "content": [{"type": "text",
            "text": "I will use `<read_file>` now.\n<read_file>\n<path>a.rs</path>\n</read_file>"}]},
        {"role": "user", "ts": 1_797_953_004_000_i64, "content": [
            {"type": "text", "text": "[read_file for 'a.rs'] Result:"},
            {"type": "text", "text": "fn main() {}"}]},
    ]);
    home.read(&api.to_string(), "[]");
    let seen: Vec<_> = home
        .in_order()
        .into_iter()
        .map(|e| {
            (
                e.event_kind,
                e.text_body.as_str(),
                e.tool_call.as_ref().map(|t| t.status),
            )
        })
        .filter(|(kind, ..)| *kind != EventKind::ToolCall)
        .collect();
    assert_eq!(
        seen,
        [
            (EventKind::UserMsg, "fix it", None),
            (EventKind::Thinking, "hmm", None),
            (
                EventKind::Error,
                "{\"message\":\"no such file\",\"status\":\"error\"}",
                Some(ToolStatus::Error)
            ),
            (
                EventKind::ToolResult,
                "The user denied this operation and responded with the message:\n<feedback>\nnot there\n</feedback>",
                Some(ToolStatus::Denied)
            ),
            (EventKind::UserMsg, "not there", None),
            (
                EventKind::ToolResult,
                "(the user replied)",
                Some(ToolStatus::Ok)
            ),
            (EventKind::UserMsg, "the blue one", None),
            (
                EventKind::ToolResult,
                "notes about the <feedback>tag</feedback> we use",
                Some(ToolStatus::Ok)
            ),
            (
                EventKind::AssistantMsg,
                "I will use `<read_file>` now.",
                None
            ),
            (EventKind::ToolResult, "fn main() {}", Some(ToolStatus::Ok)),
        ]
    );
}

#[test]
fn closing_answers_are_saved_as_replies_in_full() {
    let answer = long_answer();
    assert!(answer.len() > 5_000);
    for g in [ROO, KILO, CLINE] {
        let before = read_once(&g);
        let last_two = |streamed: &str| {
            let home = read_once(&with_closing_answer(&g, streamed, &answer));
            assert_eq!(home.tokens(), before.tokens(), "{}", g.folder);
            let calls = |h: &Home| h.texts(EventKind::ToolCall).len();
            assert_eq!(calls(&home), calls(&before), "{}", g.folder);
            let events = home.in_order();
            let kinds: Vec<_> = events
                .iter()
                .rev()
                .take_while(|e| e.occurred_at == events[events.len() - 1].occurred_at)
                .map(|e| (e.event_kind, e.text_body.clone()))
                .collect();
            let replies = home.texts(EventKind::AssistantMsg);
            let full = replies.iter().filter(|t| **t == answer).count();
            assert_eq!(full, 2, "{}", g.folder);
            (kinds, replies.len())
        };
        let same = before.texts(EventKind::AssistantMsg).len();
        let (events, replies) = last_two("Summing up.");
        assert_eq!(replies, same + 2, "{}", g.folder);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], (EventKind::AssistantMsg, answer.clone()));
        assert_eq!(events[1].0, EventKind::ToolCall);
        assert_eq!(
            events[2],
            (EventKind::AssistantMsg, "Summing up.".to_string())
        );
        let (events, replies) = last_two("");
        assert_eq!((events.len(), replies), (2, same), "{}", g.folder);
        assert_eq!(events[0], (EventKind::AssistantMsg, answer.clone()));
        let (events, replies) = last_two(&answer);
        assert_eq!((events.len(), replies), (2, same), "{}", g.folder);
        assert_eq!(events[1], (EventKind::AssistantMsg, answer.clone()));
    }
}

#[test]
fn plans_and_questions_are_saved_as_replies_with_their_choices() {
    let plan = long_answer();
    let call = |name: &str, input: Value| json!([{"type": "tool_use", "id": name, "name": name, "input": input}]);
    let xml = |text: String| json!([{"type": "text", "text": text}]);
    let question = "Which colour?\nBlue is the default.";
    let asked = format!("{question}\n\n- blue\n- red & green");
    let cases = [
        (
            call("plan_mode_respond", json!({"response": plan})),
            vec![plan.as_str()],
        ),
        (
            call("act_mode_respond", json!({"response": plan})),
            vec![plan.as_str()],
        ),
        (
            xml(format!(
                "<plan_mode_respond>\n<response>{plan}</response>\n<needs_more_exploration>false</needs_more_exploration>\n</plan_mode_respond>"
            )),
            vec![plan.as_str()],
        ),
        (
            call(
                "ask_followup_question",
                json!({"question": question, "follow_up": [
                {"text": "blue", "mode": null}, {"text": "red & green", "mode": "code"}]}),
            ),
            vec![asked.as_str()],
        ),
        (
            call(
                "ask_followup_question",
                json!({"question": question, "options": ["blue", "red & green"]}),
            ),
            vec![asked.as_str()],
        ),
        (
            xml(format!(
                "Hm.\n<ask_followup_question>\n<question>{question}</question>\n<options>[\"blue\", \"red & green\"]</options>\n</ask_followup_question>"
            )),
            vec!["Hm.", asked.as_str()],
        ),
        (
            xml(format!(
                "{question}\n<ask_followup_question>\n<question>{question}</question>\n<follow_up>\n<suggest>blue</suggest>\n<suggest mode=\"code\">red & green</suggest>\n</follow_up>\n</ask_followup_question>"
            )),
            vec![question, "- blue\n- red & green"],
        ),
        (
            call(
                "ask_followup_question",
                json!({"question": question, "options": "not a list", "follow_up": 7}),
            ),
            vec![question],
        ),
        (call("attempt_completion", json!({"result": 7})), vec![]),
        (call("read_file", json!({"result": "no reply"})), vec![]),
    ];
    for (content, want) in cases {
        let mut home = Home::new(&ROO);
        let api = json!([
            {"role": "user", "ts": 1_797_953_000_000_i64, "content": "<task>\nfix it\n</task>"},
            {"role": "assistant", "ts": 1_797_953_001_000_i64, "content": content},
        ]);
        home.read(&api.to_string(), "[]");
        assert_eq!(home.texts(EventKind::AssistantMsg), want, "{content}");
        assert_eq!(home.texts(EventKind::ToolCall).len(), 1, "{content}");
    }
}

#[test]
fn damaged_files_never_panic() {
    let mut seed = 0xBAAD_F00D_u64;
    for g in [ROO, KILO, CLINE] {
        for round in 0..150_u32 {
            let mut damage = |text: &str| {
                let mut doc: Value = serde_json::from_str(text).unwrap();
                for m in doc.as_array_mut().unwrap() {
                    seed = seed
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    let junk = [
                        json!(null),
                        json!(-1),
                        json!("]"),
                        json!([7]),
                        json!({"text": "<task>é</"}),
                    ];
                    let fields = ["content", "role", "ts", "text", "metrics", "say"];
                    m[fields[(seed >> 20) as usize % 6]] = junk[(seed >> 40) as usize % 5].clone();
                }
                doc.to_string()
            };
            let (api, ui) = (damage(g.api), damage(g.ui));
            let mut home = Home::new(&g);
            home.read(&api, if round % 5 == 0 { "[{" } else { &ui });
        }
    }
}

#[test]
fn tasks_beside_the_shared_session_store_are_found() {
    let home = read_once(&CLINE);
    let data = home.dir.path().join("cline/data");
    std::fs::create_dir_all(data.join("sessions")).unwrap();
    std::fs::rename(home.task.parent().unwrap(), data.join("tasks")).unwrap();
    let mut cfg = DiscoveryConfig::from_env();
    cfg.vscode_user_dir = None;
    cfg.cursor_user_dir = None;
    cfg.kilo_data_dir = None;
    cfg.cline_sessions_dir = Some(data.join("sessions"));
    let found = ClineAdapter.discover(&cfg);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].harness, HarnessKind::Cline);
}

#[test]
fn cached_tokens_are_counted_once_in_roo_and_kilo() {
    for g in [&ROO, &KILO] {
        let ui = g.ui.replace(r#"\"cacheReads\":0"#, r#"\"cacheReads\":30"#);
        assert_ne!(ui, g.ui);
        let mut home = Home::new(g);
        home.read(g.api, &ui);
        assert_eq!(home.tokens(), (5, 510 - 5 * 30, 110, 5 * 30));
    }
}

fn list_tasks(home: &Home, tasks: &Value) {
    let db = home.dir.path().join("User/globalStorage/state.vscdb");
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)",
    )
    .unwrap();
    let state = json!({"mode": "code", "taskHistory": tasks}).to_string();
    conn.execute(
        "INSERT INTO ItemTable VALUES ('kilocode.kilo-code', ?1)",
        [state],
    )
    .unwrap();
}

#[test]
fn a_kilo_helper_finds_its_parent_in_the_list_of_tasks() {
    let mut parent = Home::new(&KILO);
    list_tasks(
        &parent,
        &json!([{"id": "task-1", "childIds": ["task-2"]}, {"id": "task-2", "parentTaskId": "task-1"}]),
    );
    parent.read(KILO.api, KILO.ui);
    assert_eq!(parent.session().parent_session_uid, None);

    let mut helper = Home::new(&KILO);
    list_tasks(
        &helper,
        &json!([{"id": "task-0"}, {"id": "task-1", "parentTaskId": "task-0"}]),
    );
    helper.read(KILO.api, KILO.ui);
    let want = tapekeep_schema::derive_session_uid("t", HarnessKind::Cline, "task-0");
    assert_eq!(helper.session().parent_session_uid, Some(want));
    assert_eq!(helper.session().parent_link, Some(SessionLink::SubAgent));
    assert_eq!(helper.events.len(), parent.events.len());
}

#[test]
fn a_new_kilo_task_waits_until_it_is_listed() {
    let now = chrono::Utc::now().timestamp_millis();
    let api = |started: i64| {
        json!([{"role": "user", "ts": started, "content": "<task>\nfix it\n</task>"}]).to_string()
    };
    let mut home = Home::new(&KILO);
    list_tasks(&home, &json!([{"id": "task-0"}]));
    assert_eq!(home.read(&api(now), "[]"), 0);
    assert!(home.sessions.is_empty());
    list_tasks(
        &home,
        &json!([{"id": "task-1", "parentTaskId": "task-0"}, {"id": "task-0"}]),
    );
    assert_eq!(home.read(&api(now), "[]"), 1);
    assert!(home.session().parent_session_uid.is_some());

    let mut never_listed = Home::new(&KILO);
    list_tasks(&never_listed, &json!([{"id": "task-0"}]));
    assert_eq!(never_listed.read(&api(now - 60_000), "[]"), 1);

    let mut no_list = Home::new(&CLINE);
    list_tasks(&no_list, &json!([{"id": "task-0"}]));
    assert_eq!(no_list.read(&api(now), "[]"), 1);
}

#[test]
fn cline_3_helpers_are_a_tool_call_with_a_result() {
    let mut home = Home::new(&CLINE);
    let api = json!([
        {"role": "user", "ts": 1_797_953_000_000_i64, "content": "<task>\nfix it\n</task>"},
        {"role": "assistant", "ts": 1_797_953_001_000_i64, "content": [{"type": "text",
            "text": "A helper does this.\n\n<use_subagents>\n<prompt_1>Which files are here?</prompt_1>\n</use_subagents>"}]},
        {"role": "user", "ts": 1_797_953_002_000_i64, "content": [{"type": "text",
            "text": "[subagents] Result:\nSubagent results:\nTotal: 1\n\n[1] COMPLETED - Which files are here?\nOnly hello.txt"}]},
    ]);
    home.read(&api.to_string(), "[]");
    assert_eq!(home.texts(EventKind::UserMsg), ["fix it"]);
    assert_eq!(home.texts(EventKind::AssistantMsg), ["A helper does this."]);
    assert_eq!(
        home.texts(EventKind::ToolCall),
        ["use_subagents({\"prompt_1\":\"Which files are here?\"})"]
    );
    let events = home.in_order();
    let ids: Vec<_> = events
        .iter()
        .filter_map(|e| e.tool_call.as_ref()?.call_id.clone())
        .collect();
    assert!(ids.len() == 2 && ids[0] == ids[1], "{ids:?}");
    assert!(events[3].text_body.contains("Only hello.txt"));
}

#[test]
fn a_finished_subtask_is_linked_to_the_call_that_started_it() {
    for g in [&ROO, &KILO] {
        let mut home = Home::new(g);
        let call = |id: &str, name: &str| json!({"type": "tool_use", "id": id, "name": name, "input": {"message": "look"}});
        let done = |id: &str, text: &str| json!({"type": "tool_result", "tool_use_id": id, "content": text});
        let api = json!([
            {"role": "user", "ts": 1_797_953_000_000_i64, "content": "<task>\nfix it\n</task>"},
            {"role": "assistant", "ts": 1_797_953_001_000_i64,
                "content": [call("c1", "new_task"), call("c2", "read_file")]},
            {"role": "user", "ts": 1_797_953_002_000_i64, "content": [
                done("c1", "Subtask task-2 completed.\n\nResult:\nAll good"),
                done("c2", "Subtask task-3 completed.")]},
        ]);
        home.read(&api.to_string(), "[]");
        let started: Vec<_> = home
            .in_order()
            .iter()
            .filter_map(|e| {
                e.tool_call
                    .as_ref()?
                    .started_session_uid
                    .clone()
                    .zip(e.tool_call.as_ref()?.call_id.clone())
            })
            .collect();
        let helper = tapekeep_schema::derive_session_uid("t", HarnessKind::Cline, "task-2");
        assert_eq!(started, [(helper, "c1".to_string())], "{}", g.folder);
    }
}
