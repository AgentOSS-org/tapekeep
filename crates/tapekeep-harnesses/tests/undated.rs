#![allow(clippy::unwrap_used)]

use std::path::Path;

use chrono::{DateTime, Local, Utc};
use rusqlite::Connection;
use serde_json::{Value, json};
use tapekeep_harnesses::{AdapterTier, DiscoveredSource, PollOutput, adapter_for};
use tapekeep_schema::HarnessKind;
use tapekeep_spool::SourceCheckpoint;

const BEFORE: &str = "2026-12-20T10:00:00.000Z";
const BORDER: &str = "2026-12-20T11:00:00.000Z";
const AFTER: &str = "2026-12-20T12:00:00.000Z";
const LATER: &str = "2026-12-20T12:05:00.000Z";

fn time(iso: &str) -> DateTime<Utc> {
    iso.parse().unwrap()
}

fn ms(iso: &str) -> i64 {
    time(iso).timestamp_millis()
}

fn lines(values: &[Value]) -> String {
    values.iter().map(|v| format!("{v}\n")).collect()
}

fn write(home: &Path, name: &str, text: &str) {
    let path = home.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read_on(harness: HarnessKind, path: &Path, from: Option<&SourceCheckpoint>) -> PollOutput {
    let source = DiscoveredSource {
        source_id: "s".into(),
        harness,
        tier: AdapterTier::Tier1Verified,
        path: path.into(),
        size_bytes: 1,
        note: String::new(),
        repo_slug: None,
    };
    let adapter = adapter_for(harness).unwrap();
    adapter.poll_incremental("team", &source, from).unwrap()
}

fn read(harness: HarnessKind, name: &str, text: &str) -> PollOutput {
    let home = tempfile::tempdir().unwrap();
    write(home.path(), name, text);
    read_on(harness, &home.path().join(name), None)
}

fn read_db(harness: HarnessKind, sql: &str) -> PollOutput {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("kilo.db");
    Connection::open(&path).unwrap().execute_batch(sql).unwrap();
    read_on(harness, &path, None)
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

fn named(out: &PollOutput) -> Vec<&str> {
    let events = out.events.iter();
    let named = events.filter(|e| out.undated.contains(&e.event_uid));
    named.map(|e| first_line(&e.text_body)).collect()
}

fn names_chat(out: &PollOutput) -> bool {
    let mut chats = out.sessions.iter();
    chats.any(|s| out.undated.contains(&s.session_uid))
}

fn left(mut out: PollOutput) -> Vec<String> {
    let border = time(BORDER);
    let old = out.began_before(border);
    out.leave_out_older(border, &old);
    let left = out.events.iter();
    left.map(|e| first_line(&e.text_body).to_string()).collect()
}

fn assert_marks(out: PollOutput, expected: &[&str]) {
    assert_eq!(named(&out), expected);
    assert_eq!(left(out), ["new"]);
}

#[test]
fn claude_code() {
    let said = |id: &str, at: Option<&str>, text: &str| {
        let mut line = json!({"type": "user", "uuid": id, "sessionId": "s",
            "message": {"role": "user", "content": text}});
        if let Some(at) = at {
            line["timestamp"] = at.into();
        }
        line
    };
    let mut summary = said("d", Some(LATER), "summary of old");
    summary["isCompactSummary"] = true.into();
    let mut todo = json!({"type": "user", "uuid": "e", "sessionId": "s", "timestamp": LATER,
        "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": "list changed"}]}});
    todo["toolUseResult"] = json!({"oldTodos": [{"content": "old"}], "newTodos": []});
    let log = lines(&[
        said("a", Some(BEFORE), "old"),
        said("b", Some(AFTER), "new"),
        said("c", None, "no time"),
        summary,
        todo,
    ]);
    let out = read(HarnessKind::ClaudeCode, "s.jsonl", &log);
    assert_marks(out, &["no time", "summary of old", "list changed"]);
}

#[test]
fn codex() {
    let line = |at: Option<&str>, top: &str, payload: Value| {
        let mut line = json!({"type": top, "payload": payload});
        if let Some(at) = at {
            line["timestamp"] = at.into();
        }
        line
    };
    let said = |at, text: &str| {
        line(
            at,
            "event_msg",
            json!({"type": "user_message", "message": text}),
        )
    };
    let log = lines(&[
        line(
            Some(BEFORE),
            "session_meta",
            json!({"id": "t", "cwd": "/x"}),
        ),
        said(Some(BEFORE), "old"),
        said(Some(AFTER), "new"),
        said(None, "no time"),
        line(
            Some(LATER),
            "compacted",
            json!({"message": "summary of old"}),
        ),
        line(
            Some(LATER),
            "response_item",
            json!({"type": "function_call", "name": "update_plan",
            "call_id": "c", "arguments": "{\"plan\":[]}"}),
        ),
    ]);
    let out = read(HarnessKind::Codex, "rollout-t.jsonl", &log);
    let expected = [
        "session_meta:",
        "no time",
        "compacted:",
        "update_plan({\"plan\":[]})",
    ];
    assert_marks(out, &expected);
}

#[test]
fn pi() {
    let log = lines(&[
        json!({"type": "session", "id": "p", "timestamp": BEFORE, "cwd": "/x"}),
        json!({"type": "message", "id": "a", "timestamp": BEFORE,
            "message": {"role": "user", "content": "old"}}),
        json!({"type": "message", "id": "b", "timestamp": AFTER,
            "message": {"role": "user", "content": "new"}}),
        json!({"type": "message", "id": "c", "message": {"role": "user", "content": "no time"}}),
        json!({"type": "compaction", "id": "d", "timestamp": LATER, "summary": "summary of old"}),
    ]);
    let out = read(HarnessKind::Pi, "p.jsonl", &log);
    assert_marks(out, &["pi:session", "no time", "pi:compaction"]);
}

#[test]
fn copilot_cli() {
    let line = |id: &str, at: Option<&str>, kind: &str, data: Value| {
        let mut line = json!({"id": id, "type": kind, "data": data});
        if let Some(at) = at {
            line["timestamp"] = at.into();
        }
        line
    };
    let said = |id: &str, at, text: &str| line(id, at, "user.message", json!({"content": text}));
    let tokens = json!({"inputTokens": 5, "outputTokens": 5});
    let log = lines(&[
        line(
            "0",
            Some(BEFORE),
            "session.start",
            json!({"sessionId": "c", "startTime": BEFORE}),
        ),
        said("1", Some(BEFORE), "old"),
        said("2", Some(AFTER), "new"),
        said("3", None, "no time"),
        line(
            "4",
            Some(LATER),
            "session.compaction_complete",
            json!({"summaryContent": "old"}),
        ),
        line(
            "5",
            Some(LATER),
            "session.shutdown",
            json!({"modelMetrics": {"m": {"usage": tokens}}}),
        ),
    ]);
    let out = read(HarnessKind::Copilot, "session-state/c/events.jsonl", &log);
    let expected = ["session.start", "no time", "Conversation summarised.", ""];
    assert_marks(out, &expected);
}

fn copilot_request(id: &str, at: Option<&str>, text: &str) -> Value {
    json!({"requestId": id, "message": {"text": text}, "timestamp": at.map(ms),
        "modelState": {"value": 1}, "response": []})
}

#[test]
fn copilot_in_vs_code() {
    let mut planned = copilot_request("d", Some(LATER), "new");
    planned["response"] = json!([{"kind": "toolInvocationSerialized", "toolCallId": "t",
        "toolId": "manage_todo_list", "isComplete": true}]);
    let chat = json!({"sessionId": "v", "creationDate": ms(BEFORE), "requests": [
        copilot_request("a", Some(BEFORE), "old"),
        planned,
        copilot_request("c", None, "no time"),
    ]});
    let path = "workspaceStorage/w/chatSessions/v.json";
    let out = read(HarnessKind::Copilot, path, &chat.to_string());
    assert_eq!(left(out), ["new"]);
    let out = read(HarnessKind::Copilot, path, &chat.to_string());
    assert!(named(&out).contains(&"no time"));
    assert!(
        named(&out)
            .iter()
            .any(|t| t.starts_with("manage_todo_list"))
    );
}

#[test]
fn gemini() {
    let said = |id: &str, at: Option<&str>, text: &str| {
        let mut line = json!({"id": id, "type": "user", "content": text});
        if let Some(at) = at {
            line["timestamp"] = at.into();
        }
        line
    };
    let log = lines(&[
        json!({"sessionId": "g", "startTime": BEFORE}),
        said("a", Some(BEFORE), "old"),
        said("b", Some(AFTER), "new"),
        said("c", None, "no time"),
        said("d", Some(LATER), "<state_snapshot>old</state_snapshot>"),
    ]);
    let out = read(HarnessKind::GeminiCli, "chats/session-1.jsonl", &log);
    assert_marks(out, &["no time", "<state_snapshot>old</state_snapshot>"]);
}

#[test]
fn antigravity() {
    let step = |n: i64, at: Option<&str>, kind: &str, text: &str| {
        let mut line = json!({"step_index": n, "type": kind, "content": text});
        if let Some(at) = at {
            line["created_at"] = at.into();
        }
        line
    };
    let log = lines(&[
        step(0, Some(BEFORE), "USER_INPUT", "old"),
        step(1, Some(AFTER), "USER_INPUT", "new"),
        step(2, None, "USER_INPUT", "no time"),
        step(3, Some(LATER), "CHECKPOINT", "summary of old"),
    ]);
    let path = "brain/c/.system_generated/logs/transcript_full.jsonl";
    let out = read(HarnessKind::Antigravity, path, &log);
    assert_marks(out, &["no time", "summary of old"]);
}

#[test]
fn cline() {
    let said = |id: &str, at: Option<&str>, text: &str| {
        let mut line =
            json!({"id": id, "role": "user", "content": [{"type": "text", "text": text}]});
        if let Some(at) = at {
            line["ts"] = ms(at).into();
        }
        line
    };
    let mut summary = said("d", Some(LATER), "Context summary:\nold");
    summary["metadata"] = json!({"kind": "compaction_summary"});
    let chat = json!({"sessionId": "c", "messages": [
        said("a", Some(BEFORE), "old"),
        said("b", Some(AFTER), "new"),
        said("c", None, "no time"),
        summary,
    ]});
    let out = read(
        HarnessKind::Cline,
        "sessions/c/c.messages.json",
        &chat.to_string(),
    );
    assert_marks(out, &["no time", "Context summary:"]);
}

#[test]
fn cline_roo_and_kilo_in_vs_code() {
    let said = |at: Option<&str>, text: &str| {
        let mut line = json!({"role": "user", "content": [{"type": "text", "text": text}]});
        if let Some(at) = at {
            line["ts"] = ms(at).into();
        }
        line
    };
    let mut summary = said(Some(LATER), "summary of old");
    summary["isSummary"] = true.into();
    let call = json!({"role": "assistant", "ts": ms(LATER), "content": [{"type": "tool_use",
        "id": "t", "name": "read_file", "input": {"path": "a", "task_progress": "- [x] old"}}]});
    let chat = json!([
        said(Some(BEFORE), "old"),
        said(Some(AFTER), "new"),
        said(None, "no time"),
        summary,
        call,
    ]);
    let path = "globalStorage/rooveterinaryinc.roo-cline/tasks/t/api_conversation_history.json";
    let out = read(HarnessKind::Cline, path, &chat.to_string());
    let named = named(&out);
    assert_eq!(named[..2], ["no time", "summary of old"]);
    assert!(named[2].starts_with("read_file("));
    assert_eq!(left(out), ["new"]);
}

#[test]
fn amp_names_every_message_that_has_no_time_of_its_own() {
    let said = |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
    let mut dated = said("new");
    dated["meta"] = json!({"sentAt": ms(AFTER)});
    let chat = json!({"id": "T-1", "created": ms(BEFORE), "messages": [
        said("old"), dated, said("no time"),
        {"role": "user", "meta": {"sentAt": ms(LATER)},
            "content": [{"type": "summary", "summary": "old"}]},
    ]});
    let out = read(HarnessKind::Amp, "threads/T-1.json", &chat.to_string());
    assert_marks(out, &["old", "no time", "[summary]"]);
}

#[test]
fn aider_names_everything_but_the_prompts_it_dates_in_its_other_file() {
    let local = |iso: &str| time(iso).with_timezone(&Local);
    let started = local(BEFORE).format("%Y-%m-%d %H:%M:%S");
    let chat = format!(
        "\n# aider chat started at {started}\n\n#### old  \n\nold reply\n\n#### new  \n\nnew reply\n"
    );
    let home = tempfile::tempdir().unwrap();
    write(home.path(), ".aider.chat.history.md", &chat);
    let path = home.path().join(".aider.chat.history.md");
    let out = read_on(HarnessKind::Aider, &path, None);
    assert_eq!(named(&out).len(), out.events.len());
    let typed = local(AFTER).format("%Y-%m-%d %H:%M:%S%.6f");
    write(
        home.path(),
        ".aider.input.history",
        &format!("\n# {typed}\n+new\n"),
    );
    let out = read_on(HarnessKind::Aider, &path, None);
    assert!(!named(&out).contains(&"new"));
    assert_eq!(left(out)[..1], ["new"]);
}

const GOOSE: &str = "
CREATE TABLE sessions (id TEXT, name TEXT, working_dir TEXT, created_at TEXT, updated_at TEXT,
    accumulated_input_tokens INTEGER, accumulated_output_tokens INTEGER);
CREATE TABLE messages (id INTEGER PRIMARY KEY, message_id TEXT, session_id TEXT, role TEXT,
    content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);
";

fn goose_message(id: &str, at: Option<&str>, text: &str, metadata: &Value) -> String {
    let at = at.map_or("NULL".into(), |at| (ms(at) / 1000).to_string());
    let content = json!([{"type": "text", "text": text}]);
    format!(
        "INSERT INTO messages (message_id, session_id, role, content_json, created_timestamp, \
         metadata_json) VALUES ('{id}', 'g', 'user', '{content}', {at}, '{metadata}');"
    )
}

#[test]
fn goose() {
    let none = json!({});
    let sql = [
        GOOSE,
        "INSERT INTO sessions VALUES ('g', 'title', '/x', '2026-12-20 10:00:00',
            '2026-12-20 12:05:00', 100, 100);",
        &goose_message("a", Some(BEFORE), "old", &none),
        &goose_message("b", Some(AFTER), "new", &none),
        &goose_message("c", None, "no time", &none),
        &goose_message(
            "d",
            Some(LATER),
            "summary of old",
            &json!({"compactionSummary": true}),
        ),
    ];
    let out = read_db(HarnessKind::Goose, &sql.concat());
    assert!(!named(&out).contains(&"new"));
    // why: the totals of a chat that has just ended are only read after a day of silence
    let named: Vec<&str> = named(&out).into_iter().filter(|t| !t.is_empty()).collect();
    assert_eq!(named, ["no time", "summary of old"]);
    assert_eq!(left(out), ["new"]);
}

#[test]
fn goose_before_it_had_a_database() {
    let said = |at: Option<&str>, text: &str| {
        let mut line = json!({"role": "user", "content": [{"type": "text", "text": text}]});
        if let Some(at) = at {
            line["created"] = (ms(at) / 1000).into();
        }
        line
    };
    let log = lines(&[
        json!({"working_dir": "/x", "description": "title of old"}),
        said(Some(BEFORE), "old"),
        said(Some(AFTER), "new"),
        said(None, "no time"),
    ]);
    let out = read(HarnessKind::Goose, "g.jsonl", &log);
    assert_marks(out, &["title of old", "no time"]);
}

const OPENCODE: &str = "
CREATE TABLE session (id TEXT, parent_id TEXT, directory TEXT, title TEXT, time_created INTEGER);
CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
CREATE TABLE part (id TEXT, message_id TEXT, time_updated INTEGER, data TEXT);
";

fn opencode_message(id: &str, at: &str, text: &str, data: &Value) -> String {
    let (at, part) = (ms(at), json!({"type": "text", "text": text}));
    format!(
        "INSERT INTO message VALUES ('{id}', 'o', {at}, {at}, '{data}');
         INSERT INTO part VALUES ('{id}', '{id}', {at}, '{part}');"
    )
}

#[test]
fn opencode_and_kilo() {
    let user = json!({"role": "user"});
    let summary = json!({"role": "assistant", "summary": true, "time": {"completed": 1}});
    let sql = [
        OPENCODE,
        &format!(
            "INSERT INTO session VALUES ('o', NULL, '/x', 'title', {});",
            ms(BEFORE)
        ),
        &opencode_message("a", BEFORE, "old", &user),
        &opencode_message("b", AFTER, "new", &user),
        &opencode_message("c", LATER, "summary of old", &summary),
    ];
    for harness in [HarnessKind::OpenCode, HarnessKind::Cline] {
        assert_marks(read_db(harness, &sql.concat()), &["summary of old"]);
    }
}

#[test]
fn opencode_2() {
    let message = |id: &str, kind: &str, at: &str, data: &Value| {
        let at = ms(at);
        format!("INSERT INTO session_message VALUES ('{id}', 'o', '{kind}', {at}, {at}, '{data}');")
    };
    let sql = [
        "CREATE TABLE session_v2 (id TEXT, parent_id TEXT, directory TEXT, title TEXT, time_created INTEGER);
         CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, time_created INTEGER,
            time_updated INTEGER, data TEXT);",
        &format!("INSERT INTO session_v2 VALUES ('o', NULL, '/x', 'title', {});", ms(BEFORE)),
        &message("a", "user", BEFORE, &json!({"text": "old"})),
        &message("b", "user", AFTER, &json!({"text": "new"})),
        &message("c", "compaction", LATER, &json!({"summary": "summary of old"})),
    ];
    assert_marks(
        read_db(HarnessKind::OpenCode, &sql.concat()),
        &["summary of old"],
    );
}

#[test]
fn cursor() {
    let bubble = |at: Option<&str>, text: &str| {
        let mut bubble = json!({"type": 1, "text": text, "conversationState": "~old files"});
        if let Some(at) = at {
            bubble["createdAt"] = at.into();
        }
        bubble
    };
    let mut told = bubble(Some(LATER), "with a list");
    told["todos"] = json!([{"content": "old"}]);
    let ids = ["a", "b", "c", "d"].map(|id| json!({"bubbleId": id}));
    let rows = [
        (
            "composerData:c",
            json!({"createdAt": ms(BEFORE), "fullConversationHeadersOnly": ids}),
        ),
        ("bubbleId:c:a", bubble(Some(BEFORE), "old")),
        ("bubbleId:c:b", bubble(Some(AFTER), "new")),
        ("bubbleId:c:c", bubble(None, "no time")),
        ("bubbleId:c:d", told),
    ];
    let rows = rows.map(|(k, v)| format!("INSERT INTO cursorDiskKV VALUES ('{k}', '{v}');"));
    let sql = format!(
        "CREATE TABLE cursorDiskKV (key TEXT, value TEXT);{}",
        rows.concat()
    );
    let out = read_db(HarnessKind::Cursor, &sql);
    assert!(
        out.events
            .iter()
            .all(|e| !e.raw_verbatim_json.contains("old files"))
    );
    assert_marks(out, &["no time", "with a list"]);
}

#[test]
fn grok_1() {
    let said = |at: Option<&str>, text: &str, is_note: bool| {
        json!({"params": {"_meta": {"agentTimestampMs": at.map(ms)}, "update": {
            "sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text},
            "_meta": {"syntheticPrompt": is_note}}}})
    };
    let home = tempfile::tempdir().unwrap();
    let summary = json!({"created_at": BEFORE, "info": {"cwd": "/x"}});
    write(
        home.path(),
        "sessions/x/g/summary.json",
        &summary.to_string(),
    );
    let log = lines(&[
        said(Some(BEFORE), "old", false),
        said(Some(AFTER), "new", false),
        said(None, "no time", false),
        said(Some(LATER), "summary of old", true),
    ]);
    write(home.path(), "sessions/x/g/updates.jsonl", &log);
    let path = home.path().join("sessions/x/g/updates.jsonl");
    let out = read_on(HarnessKind::Grok, &path, None);
    assert_marks(out, &["no time", "summary of old"]);
}

#[test]
fn a_chat_without_any_time_is_named_too() {
    let line = json!({"type": "user", "uuid": "a", "sessionId": "s",
        "message": {"role": "user", "content": "x"}});
    assert!(names_chat(&read(
        HarnessKind::ClaudeCode,
        "s.jsonl",
        &lines(&[line])
    )));
    let chat = json!([{"role": "user", "content": "x"}]).to_string();
    let path = "globalStorage/saoudrizwan.claude-dev/tasks/t/api_conversation_history.json";
    assert!(names_chat(&read(HarnessKind::Cline, path, &chat)));
    let chat = json!({"id": "T", "messages": [{"role": "user", "content": "x"}]}).to_string();
    assert!(names_chat(&read(HarnessKind::Amp, "threads/T.json", &chat)));
}

#[test]
fn a_new_chat_names_no_chat_and_keeps_everything() {
    let said = |id: &str, text: &str| {
        json!({"type": "user", "uuid": id, "sessionId": "s", "timestamp": AFTER,
            "message": {"role": "user", "content": text}})
    };
    let mut summary = said("b", "summary");
    summary["isCompactSummary"] = true.into();
    let log = lines(&[said("a", "new"), summary]);
    let out = read(HarnessKind::ClaudeCode, "s.jsonl", &log);
    assert!(!names_chat(&out));
    assert_eq!(left(out), ["new", "summary"]);
}

#[test]
fn a_claude_code_fork_stays_an_old_chat_after_its_first_part_was_read() {
    let home = tempfile::tempdir().unwrap();
    let said = |id: &str, at: &str, text: &str| {
        json!({"type": "user", "uuid": id, "sessionId": "s", "timestamp": at,
            "message": {"role": "user", "content": text}})
    };
    let mut log = lines(&[
        json!({"type": "queue-operation", "sessionId": "s", "timestamp": AFTER}),
        said("a", BEFORE, "old"),
        said("b", AFTER, "new"),
    ]);
    write(home.path(), "s.jsonl", &log);
    let path = home.path().join("s.jsonl");
    let first = read_on(HarnessKind::ClaudeCode, &path, None);
    assert!(names_chat(&first));
    log += &lines(&[
        json!({"type": "last-prompt", "sessionId": "s", "lastPrompt": "old"}),
        said("c", LATER, "new"),
    ]);
    write(home.path(), "s.jsonl", &log);
    let from = first.next_checkpoint.as_ref();
    let second = read_on(HarnessKind::ClaudeCode, &path, from);
    assert!(names_chat(&second));
    assert_eq!(left(first), ["new"]);
    assert_eq!(left(second), ["new"]);
}

#[test]
fn a_codex_fork_names_the_copy_though_it_has_the_time_of_the_fork() {
    let line = |ms: i64, top: &str, payload: Value| {
        let at = DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339();
        json!({"timestamp": at, "type": top, "payload": payload})
    };
    let said = |text: &str| json!({"type": "user_message", "message": text});
    let forked = ms(AFTER);
    let log = lines(&[
        line(
            forked,
            "session_meta",
            json!({"id": "new", "forked_from_id": "old"}),
        ),
        line(forked, "session_meta", json!({"id": "old"})),
        line(forked, "event_msg", said("old")),
        line(
            forked + 1,
            "event_msg",
            json!({"type": "agent_message", "message": "old reply"}),
        ),
        line(forked + 1993, "event_msg", said("new")),
    ]);
    let out = read(HarnessKind::Codex, "rollout-new.jsonl", &log);
    assert!(names_chat(&out));
    assert_eq!(left(out), ["new"]);
}

#[test]
fn a_copilot_chat_fork_names_the_requests_it_copied() {
    let request = |id: &str, at: &str, text: &str, took: Option<i64>| {
        let mut request = copilot_request(id, Some(at), text);
        request["result"] = json!({"metadata": {"sessionId": "older"}});
        if let Some(took) = took {
            request["modelState"]["completedAt"] = (ms(at) + took).into();
        }
        request
    };
    let chat = json!({"sessionId": "v", "creationDate": ms(AFTER), "requests": [
        request("a", AFTER, "old", Some(0)),
        request("b", AFTER, "old, with its old end", Some(-5000)),
        request("c", AFTER, "old, end unknown", None),
        request("d", LATER, "new", Some(400)),
    ]});
    let path = "workspaceStorage/w/chatSessions/v.json";
    let out = read(HarnessKind::Copilot, path, &chat.to_string());
    assert!(names_chat(&out));
    assert_eq!(left(out), ["new"]);
}

#[test]
fn a_gemini_chat_that_goes_on_from_a_saved_point_names_what_it_copied() {
    let line = |ms: i64, kind: &str, more: Value| {
        let at = DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339();
        let mut line = json!({"id": format!("{ms}{kind}"), "timestamp": at, "type": kind});
        let more = more.as_object().unwrap().clone();
        line.as_object_mut().unwrap().extend(more);
        line
    };
    let text = |text: &str| json!({"content": [{"text": text}]});
    let copied = ms(AFTER) + 5000;
    let log = lines(&[
        json!({"sessionId": "g", "startTime": AFTER}),
        line(copied, "user", text("old")),
        line(copied + 1, "gemini", text("old reply")),
        line(copied + 7000, "user", text("new")),
        line(
            copied + 7800,
            "gemini",
            json!({"content": "new reply", "model": "m", "tokens": {"input": 1}}),
        ),
    ]);
    let out = read(HarnessKind::GeminiCli, "chats/session-1.jsonl", &log);
    assert!(names_chat(&out));
    assert_eq!(left(out), ["new", "new reply"]);
}

#[test]
fn a_fork_in_goose_or_opencode_is_an_old_chat_in_every_later_read() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("chats.db");
    let db = Connection::open(&path).unwrap();
    let none = json!({});
    db.execute_batch(GOOSE).unwrap();
    db.execute_batch(
        "INSERT INTO sessions VALUES ('g', 'title', '/x', '2026-12-20 12:00:00',
            '2026-12-20 12:05:00', 0, 0);",
    )
    .unwrap();
    db.execute_batch(&goose_message("a", Some(BEFORE), "old", &none))
        .unwrap();
    let first = read_on(HarnessKind::Goose, &path, None);
    db.execute_batch(&goose_message("b", None, "no time", &none))
        .unwrap();
    let second = read_on(HarnessKind::Goose, &path, first.next_checkpoint.as_ref());
    assert!(names_chat(&second));
    assert_eq!(left(second), Vec::<String>::new());

    let path = home.path().join("opencode.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(OPENCODE).unwrap();
    let chat = format!(
        "INSERT INTO session VALUES ('o', NULL, '/x', 'title', {});",
        ms(AFTER)
    );
    db.execute_batch(&chat).unwrap();
    let user = json!({"role": "user"});
    db.execute_batch(&opencode_message("a", BEFORE, "old", &user))
        .unwrap();
    let first = read_on(HarnessKind::OpenCode, &path, None);
    db.execute_batch(&opencode_message("b", LATER, "new", &user))
        .unwrap();
    let second = read_on(HarnessKind::OpenCode, &path, first.next_checkpoint.as_ref());
    assert!(names_chat(&second));
    assert_eq!(second.events.len(), 1);
}

#[test]
fn a_chat_whose_first_message_has_no_time_is_an_old_one() {
    let said = |at: Option<&str>, text: &str| {
        let mut line = json!({"id": text, "type": "user", "role": "user",
            "content": [{"type": "text", "text": text}]});
        if let Some(at) = at {
            line["ts"] = ms(at).into();
            line["meta"] = json!({"sentAt": ms(at)});
            line["timestamp"] = at.into();
        }
        line
    };
    let messages = json!([said(None, "no time"), said(Some(AFTER), "new")]);
    let tasks = "globalStorage/rooveterinaryinc.roo-cline/tasks/t/api_conversation_history.json";
    for (tool, path, chat) in [
        (
            HarnessKind::Cline,
            "sessions/c/c.messages.json",
            json!({"sessionId": "c", "messages": messages}),
        ),
        (HarnessKind::Cline, tasks, messages.clone()),
        (
            HarnessKind::Amp,
            "threads/T-1.json",
            json!({"id": "T-1", "messages": messages}),
        ),
        (
            HarnessKind::GeminiCli,
            "tmp/p/chats/session-1.json",
            json!({"sessionId": "g", "messages": messages}),
        ),
    ] {
        let mut out = read(tool, path, &chat.to_string());
        let old = out.began_before(time(BORDER));
        assert_eq!(old.len(), 1, "{path}");
        out.leave_out_older(time(BORDER), &old);
        assert_eq!(out.sessions[0].title, None, "{path}");
        assert_eq!(left(out), ["new"], "{path}");
    }
}
