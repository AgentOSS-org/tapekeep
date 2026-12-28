#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tapekeep_harnesses::{AmpAdapter, DiscoveryConfig, HarnessAdapter};
use tapekeep_schema::{EventKind, EventRecord, SessionUpsert, ToolStatus};
use tapekeep_spool::SourceCheckpoint;

const START: i64 = 1_797_948_000_000;

fn iso(seconds: i64) -> String {
    let at = chrono::DateTime::from_timestamp_millis(START + seconds * 1000).unwrap();
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

fn assistant(seconds: i64, output: i64, content: &Value) -> Value {
    json!({"role": "assistant", "content": content, "usage": {
        "model": "claude-sonnet-4-5", "timestamp": iso(seconds), "inputTokens": 10,
        "outputTokens": output, "cacheReadInputTokens": 700, "cacheCreationInputTokens": 50,
    }})
}

fn ran(id: &str, run: &Value) -> Value {
    json!({"role": "user", "content": [{"type": "tool_result", "toolUseID": id, "run": run}]})
}

fn thread(messages: &[Value]) -> Value {
    json!({"v": 1, "id": "T-1", "created": START, "title": "Fix the lantern", "messages": messages})
}

fn whole_thread() -> Vec<Value> {
    vec![
        user("Fix the lantern"),
        assistant(
            5,
            20,
            &json!([
                {"type": "thinking", "thinking": "Weigh the wombat."},
                {"type": "text", "text": "I will edit and test."},
                {"type": "tool_use", "complete": true, "id": "t1", "name": "edit_file",
                 "input": {"path": "src/lantern.rs"}},
                {"type": "tool_use", "complete": true, "id": "t2", "name": "Bash",
                 "input": {"cmd": "cargo test"}},
            ]),
        ),
        json!({"role": "user", "content": [
            {"type": "tool_result", "toolUseID": "t1",
             "run": {"status": "done", "result": {"diff": "+light"}}},
            {"type": "tool_result", "toolUseID": "t2",
             "run": {"status": "done", "result": {"output": "1 test failed", "exitCode": 101}}},
        ]}),
        assistant(
            9,
            30,
            &json!([{"type": "tool_use", "id": "t3", "name": "Read",
                     "input": {"path": "gone.rs"}}]),
        ),
        ran(
            "t3",
            &json!({"status": "error", "error": {"message": "no such file"}}),
        ),
        assistant(
            12,
            40,
            &json!([{"type": "tool_use", "id": "t4", "name": "Bash",
                     "input": {"cmd": "sleep 99"}}]),
        ),
        ran("t4", &json!({"status": "cancelled"})),
        user("Never mind"),
        assistant(20, 50, &json!([{"type": "text", "text": "All done."}])),
    ]
}

struct Threads {
    dir: tempfile::TempDir,
    checkpoint: Option<SourceCheckpoint>,
    session: Option<SessionUpsert>,
    events: BTreeMap<String, EventRecord>,
}

impl Threads {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("threads")).unwrap();
        Self {
            dir,
            checkpoint: None,
            session: None,
            events: BTreeMap::new(),
        }
    }

    fn read_text(&mut self, text: &str, minutes_old: u64) -> usize {
        let path = self.dir.path().join("threads/T-1.json");
        std::fs::write(&path, text).unwrap();
        let file = std::fs::File::options().append(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(60 * minutes_old))
            .unwrap();
        let mut cfg = DiscoveryConfig::from_env();
        cfg.amp_data_dir = Some(self.dir.path().to_path_buf());
        let source = AmpAdapter.discover(&cfg).remove(0);
        let out = AmpAdapter
            .poll_incremental("team", &source, self.checkpoint.as_ref())
            .unwrap();
        if out.next_checkpoint.is_some() {
            self.checkpoint = out.next_checkpoint;
        }
        for mut s in out.sessions {
            s.started_at = self.session.as_ref().map_or(s.started_at, |o| o.started_at);
            self.session = Some(s);
        }
        let sent = out.events.len();
        for e in out.events {
            assert!(self.events.insert(e.event_uid.clone(), e).is_none());
        }
        sent
    }

    fn read(&mut self, messages: &[Value], minutes_old: u64) -> usize {
        self.read_text(&thread(messages).to_string(), minutes_old)
    }

    fn told(&self) -> Vec<&EventRecord> {
        let mut all: Vec<&EventRecord> = self.events.values().collect();
        all.sort_by_key(|e| e.seq_num);
        all
    }
}

#[test]
fn a_thread_gives_its_model_times_tokens_and_tool_results() {
    let mut t = Threads::new();
    t.read(&whole_thread(), 0);
    let session = t.session.as_ref().unwrap();
    assert_eq!(session.primary_model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(session.started_at.timestamp_millis(), START);
    let told = t.told();
    let seen: Vec<(EventKind, &str, i64)> = told
        .iter()
        .map(|e| {
            let after = (e.occurred_at.timestamp_millis() - START) / 1000;
            (e.event_kind, e.text_body.as_str(), after)
        })
        .collect();
    assert_eq!(
        seen,
        [
            (EventKind::UserMsg, "Fix the lantern", 0),
            (EventKind::Thinking, "Weigh the wombat.", 5),
            (EventKind::AssistantMsg, "I will edit and test.", 5),
            (
                EventKind::ToolCall,
                "edit_file({\"path\":\"src/lantern.rs\"})",
                5
            ),
            (EventKind::ToolCall, "Bash({\"cmd\":\"cargo test\"})", 5),
            (EventKind::ToolResult, "+light", 5),
            (EventKind::Error, "1 test failed", 5),
            (EventKind::ToolCall, "Read({\"path\":\"gone.rs\"})", 9),
            (EventKind::Error, "no such file", 9),
            (EventKind::ToolCall, "Bash({\"cmd\":\"sleep 99\"})", 12),
            (EventKind::ToolResult, "(cancelled)", 12),
            (EventKind::UserMsg, "Never mind", 12),
            (EventKind::AssistantMsg, "All done.", 20),
        ]
    );
    let failed = told[6].tool_call.as_ref().unwrap();
    assert_eq!(
        (failed.tool_name.as_str(), failed.exit_code),
        ("Bash", Some(101))
    );
    let cancelled = told[10].tool_call.as_ref().unwrap();
    assert_eq!(cancelled.status, ToolStatus::Unknown);
    let tokens = told.iter().filter_map(|e| e.usage.as_ref());
    let sum = tokens.fold([0; 4], |[i, o, r, w], u| {
        [
            i + u.input_tokens,
            o + u.output_tokens,
            r + u.cache_read_tokens,
            w + u.cache_write_tokens,
        ]
    });
    assert_eq!(sum, [40, 140, 2800, 200]);
}

#[test]
fn reading_after_every_write_saves_the_same_as_reading_once() {
    let all = whole_thread();
    let mut versions: Vec<String> = Vec::new();
    for n in 0..all.len() {
        let mut growing = all[..=n].to_vec();
        let last = &mut growing[n];
        if last["role"] == "assistant" {
            last.as_object_mut().unwrap().remove("usage");
            let first = last["content"][0].clone();
            last["content"] = json!([first]);
            versions.push(thread(&growing).to_string());
        } else if last["content"][0]["type"] == "tool_result" {
            let blocks = last["content"].as_array().unwrap().len();
            for running in (1..=blocks).rev() {
                let mut part = growing.clone();
                for block in 0..running {
                    part[n]["content"][block]["run"] = json!({"status": "in-progress"});
                }
                versions.push(thread(&part).to_string());
            }
        }
        let full = thread(&all[..=n]).to_string();
        versions.push(full[..full.len() / 2].to_string());
        versions.push(full);
    }
    let mut pieces = Threads::new();
    for v in &versions {
        pieces.read_text(v, 0);
    }
    let mut once = Threads::new();
    once.read(&all, 0);
    assert_eq!(pieces.events, once.events);
    assert_eq!(pieces.session, once.session);
}

#[test]
fn a_reply_that_never_finished_is_saved_once_amp_has_stopped() {
    let mut stopped = whole_thread();
    let last = stopped.last_mut().unwrap();
    last.as_object_mut().unwrap().remove("usage");
    let mut t = Threads::new();
    t.read(&stopped, 0);
    assert!(t.told().iter().all(|e| e.text_body != "All done."));
    assert_eq!(t.read(&stopped, 11), 1);
    assert_eq!(t.read(&stopped, 11), 0);
}

#[test]
fn older_threads_keep_model_time_and_tokens_in_the_usage_ledger() {
    let mut doc = thread(&[
        json!({"role": "user", "messageId": 0, "content": "hi"}),
        json!({"role": "assistant", "messageId": 1, "content": "hello",
               "usage": {"cacheReadInputTokens": 7000, "cacheCreationInputTokens": 500}}),
    ]);
    doc["usageLedger"] = json!({"events": [
        {"id": "e1", "timestamp": iso(3), "model": "gpt-5", "toMessageId": 1,
         "tokens": {"input": 1200, "output": 340}},
        {"id": "e2", "timestamp": iso(4), "model": "gpt-5", "toMessageId": 9,
         "tokens": {"input": 1, "output": 1}},
    ]});
    let mut t = Threads::new();
    t.read_text(&doc.to_string(), 0);
    let session = t.session.as_ref().unwrap();
    assert_eq!(session.primary_model.as_deref(), Some("gpt-5"));
    let reply = t.told()[1];
    assert_eq!(reply.occurred_at.timestamp_millis(), START + 3000);
    let u = reply.usage.as_ref().unwrap();
    assert_eq!(
        [
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens
        ],
        [1200, 340, 7000, 500]
    );
}

#[test]
fn token_counts_too_large_to_add_up_count_as_zero() {
    let mut doc = thread(&[
        json!({"role": "user", "messageId": 0, "content": "hi"}),
        json!({"role": "assistant", "messageId": 1, "content": "hello"}),
    ]);
    let entry = |id: &str| {
        json!({"id": id, "timestamp": iso(3), "model": "gpt-5", "toMessageId": 1,
               "tokens": {"input": i64::MAX, "output": 340}})
    };
    doc["usageLedger"] = json!({"events": [entry("e1"), entry("e2")]});
    let mut t = Threads::new();
    t.read_text(&doc.to_string(), 0);
    let u = t.told()[1].usage.as_ref().unwrap();
    assert_eq!([u.input_tokens, u.output_tokens], [0, 680]);
}

#[test]
fn an_exported_thread_says_when_a_tool_had_finished() {
    let mut all = whole_thread();
    all[2]["createdAt"] = json!(iso(8));
    let mut t = Threads::new();
    t.read(&all, 0);
    let times: Vec<i64> = t.told()[4..8]
        .iter()
        .map(|e| (e.occurred_at.timestamp_millis() - START) / 1000)
        .collect();
    assert_eq!(times, [5, 8, 8, 9]);
}

#[test]
fn a_windows_command_with_a_large_exit_code_has_failed() {
    let mut all = whole_thread();
    all[2]["content"][1]["run"]["result"]["exitCode"] = json!(3_221_225_786_u32);
    let mut t = Threads::new();
    t.read(&all, 0);
    let told = t.told();
    assert_eq!(told[6].event_kind, EventKind::Error);
    let code = told[6].tool_call.as_ref().unwrap().exit_code;
    assert_eq!(code, Some(3_221_225_786_u32.cast_signed()));
}
