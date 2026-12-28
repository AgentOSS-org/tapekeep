#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use serde_json::{Value, json};
use tapekeep_harnesses::json_lines::{JsonLines, MAX_LINE_BYTES};
use tapekeep_schema::{EventKind, EventRecord, SessionUpsert, ToolStatus};

type Saved = (Vec<SessionUpsert>, Vec<EventRecord>);

const REPO: &str = "github.com/acme/alpha";

fn conversation() -> Vec<Value> {
    let line = |second: u32, role: &str, content: Value| {
        json!({"session_id": "s1", "timestamp": format!("2026-12-20T10:00:{second:02}.250Z"),
            "role": role, "content": content, "model": "gen-m", "repo_slug": REPO})
    };
    let with = |mut line: Value, extra: Value| {
        line.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        line
    };
    vec![
        line(1, "system", json!("You are a careful agent")),
        line(2, "user", json!("Fix src/parser.rs")),
        with(
            line(3, "assistant", json!("Looking.")),
            json!({"usage": {"input_tokens": 100, "output_tokens": 200},
                "tool_calls": [{"id": "c1", "type": "function", "function":
                    {"name": "Edit", "arguments": "{\"file_path\":\"src/parser.rs\"}"}}]}),
        ),
        with(
            line(4, "tool", json!("edited ok")),
            json!({"tool_call_id": "c1", "name": "Edit"}),
        ),
        with(
            line(5, "assistant", json!("Running the tests.")),
            json!({"usage": {"prompt_tokens": 900, "completion_tokens": 50,
                "prompt_tokens_details": {"cached_tokens": 600},
                "completion_tokens_details": {"reasoning_tokens": 20}},
                "tool_calls": [{"id": "c2", "name": "Bash", "input": {"command": "cargo test"}}]}),
        ),
        with(
            line(6, "tool", json!("1 test failed")),
            json!({"tool_call_id": "c2", "name": "Bash", "exit_code": 101}),
        ),
        line(7, "assistant", json!("One test still fails.")),
    ]
}

fn import(lines: &[Value], allowed: Option<&[String]>) -> (Saved, JsonLines) {
    let mut import = JsonLines::new("ns", allowed);
    for line in lines {
        import.add_line(line.to_string().as_bytes());
    }
    (import.take(), import)
}

fn kinds(events: &[EventRecord]) -> Vec<(EventKind, &str)> {
    events
        .iter()
        .map(|e| (e.event_kind, e.text_body.as_str()))
        .collect()
}

#[test]
fn only_a_title_in_the_data_is_sent_as_the_title() {
    let mut lines = conversation();
    lines[4]["title"] = json!("Repair the parser");
    let ((sessions, _), _) = import(&lines, None);
    assert_eq!(sessions[0].title.as_deref(), Some("Repair the parser"));
}

#[test]
fn a_conversation_keeps_its_prompts_replies_tools_tokens_and_times() {
    let ((sessions, events), import) = import(&conversation(), None);
    assert_eq!(
        kinds(&events),
        [
            (EventKind::Meta, "You are a careful agent"),
            (EventKind::UserMsg, "Fix src/parser.rs"),
            (EventKind::AssistantMsg, "Looking."),
            (
                EventKind::ToolCall,
                "Edit({\"file_path\":\"src/parser.rs\"})"
            ),
            (EventKind::ToolResult, "edited ok"),
            (EventKind::AssistantMsg, "Running the tests."),
            (EventKind::ToolCall, "Bash({\"command\":\"cargo test\"})"),
            (EventKind::Error, "1 test failed"),
            (EventKind::AssistantMsg, "One test still fails."),
        ]
    );
    assert_eq!(events[3].files_touched[0].path_rel, "src/parser.rs");
    let failed = events[7].tool_call.as_ref().unwrap();
    assert_eq!(
        (failed.tool_name.as_str(), failed.status, failed.exit_code),
        ("Bash", ToolStatus::Error, Some(101))
    );
    let usage: Vec<_> = events
        .iter()
        .filter_map(|e| e.usage.as_ref())
        .map(|u| {
            (
                u.input_tokens,
                u.cache_read_tokens,
                u.output_tokens,
                u.reasoning_tokens,
            )
        })
        .collect();
    assert_eq!(usage, [(100, 0, 200, 0), (300, 600, 50, 20)]);

    let session = &sessions[0];
    assert_eq!(session.title, None);
    assert_eq!(session.repo_slug.as_deref(), Some(REPO));
    assert_eq!(session.primary_model.as_deref(), Some("gen-m"));
    assert_eq!(
        session.started_at.to_rfc3339(),
        "2026-12-20T10:00:01.250+00:00"
    );
    assert_eq!((import.untimed, import.skipped.len()), (0, 0));
}

#[test]
fn sent_in_any_two_parts_equals_sent_at_once_and_a_repeat_adds_nothing() {
    let lines = conversation();
    let without_position = |events: &[EventRecord]| {
        let mut events = events.to_vec();
        events.iter_mut().for_each(|e| e.seq_num = 0);
        events
    };
    let ((_, whole), _) = import(&lines, None);
    for cut in 0..=lines.len() {
        let ((first_sessions, first), _) = import(&lines[..cut], None);
        let ((_, second), _) = import(&lines[cut..], None);
        let parts = [first, second].concat();
        assert_eq!(without_position(&parts), without_position(&whole), "{cut}");
        if let Some(session) = first_sessions.first() {
            assert_eq!(session.started_at, whole[0].occurred_at, "{cut}");
        }
    }
    assert_eq!(import(&lines, None).0.1, whole);
}

#[test]
fn long_texts_are_kept_whole() {
    let prompt = "word ".repeat(5_000);
    let output = "line\n".repeat(5_000);
    let lines = [
        json!({"session_id": "s", "timestamp": 1, "role": "user", "content": prompt}),
        json!({"session_id": "s", "timestamp": 2, "role": "tool", "content": output}),
    ];
    let ((_, events), _) = import(&lines, None);
    assert_eq!(events[0].text_body, prompt);
    assert_eq!(events[1].text_body, output);
}

fn ids(lines: &[Value]) -> Vec<String> {
    let ((_, events), _) = import(lines, None);
    events.into_iter().map(|e| e.event_uid).collect()
}

#[test]
fn only_a_line_that_is_equal_in_every_field_is_the_same_message() {
    let line = |id: &str, time: u32, text: &str| json!({"session_id": "s", "id": id, "timestamp": time, "role": "user", "content": text});
    let mut lines = vec![
        line("a", 1, "yes"),
        line("b", 1, "yes"),
        line("a", 2, "yes"),
        line("a", 1, "no"),
    ];
    let mut first = ids(&lines);
    lines.reverse();
    let mut again = ids(&lines);
    first.sort();
    again.sort();
    assert_eq!(first, again);
    first.dedup();
    assert_eq!(first.len(), 4);

    let other_order =
        r#"{ "content":"yes",  "role":"user", "timestamp":1, "id":"a", "session_id":"s" }"#;
    let mut import = JsonLines::new("ns", None);
    import.add_line(other_order.as_bytes());
    assert_eq!(import.take().1[0].event_uid, ids(&[line("a", 1, "yes")])[0]);
}

#[test]
fn equal_lines_in_one_file_all_stay_and_a_grown_file_adds_only_its_new_lines() {
    let yes = json!({"session_id": "s", "timestamp": 1, "role": "user", "content": "yes"});
    let ok = json!({"session_id": "s", "timestamp": 1, "role": "assistant", "content": "ok"});
    let mut file = vec![yes.clone(), ok, yes];
    let first = ids(&file);
    assert_eq!(first.iter().collect::<BTreeSet<_>>().len(), 3);
    file.push(json!({"session_id": "s", "timestamp": 5, "role": "user", "content": "new"}));
    assert_eq!(ids(&file)[..3], first);
}

#[test]
fn a_line_without_time_and_id_is_never_taken_for_a_repeated_one() {
    let yes = json!({"session_id": "s", "role": "user", "content": "yes"});
    let all = [
        ids(&[yes.clone(), yes.clone()]),
        ids(std::slice::from_ref(&yes)),
    ]
    .concat();
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), 3);

    let mut named = yes;
    named["id"] = json!("m1");
    let named = [named];
    assert_eq!(ids(&named), ids(&named));
}

#[test]
fn one_message_in_several_lines_keeps_all_of_them_and_counts_its_tokens_once() {
    let line = |second: u32, block: Value| {
        json!({"session_id": "s", "timestamp": second, "message": {"id": "msg_1", "role": "assistant",
            "content": [block], "usage": {"input_tokens": 9, "output_tokens": 4}}})
    };
    let lines = [
        line(1, json!({"type": "text", "text": "I will look"})),
        line(
            2,
            json!({"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "a"}}),
        ),
        line(3, json!({"type": "text", "text": "and done"})),
    ];
    let ((_, events), _) = import(&lines, None);
    assert_eq!(events.len(), 3);
    let used = events.iter().filter_map(|e| e.usage.as_ref());
    let counted_as: BTreeSet<_> = used.map(|u| &u.dedup_key).collect();
    assert_eq!(counted_as.len(), 1);
}

#[test]
fn common_ways_to_write_a_time_are_understood() {
    let noon = "2026-12-20T12:00:00";
    for (key, time) in [
        ("timestamp", json!("2026-12-20T12:00:00Z")),
        ("ts", json!("2026-12-20T13:00:00+01:00")),
        ("time", json!("2026-12-20T12:00:00")),
        ("created_at", json!("2026-12-20 12:00:00.000")),
        ("created", json!(1_797_768_000)),
        ("timestamp", json!(1_797_768_000.0)),
        ("timestamp", json!("1797768000")),
        ("ts", json!(1_797_768_000_000_i64)),
        ("ts", json!(1_797_768_000_000_000_i64)),
        ("ts", json!(1_797_768_000_000_000_000_i64)),
    ] {
        let mut line = json!({"session_id": "s", "role": "user", "content": "hi"});
        line[key] = time.clone();
        let ((_, events), import) = import(&[line], None);
        let read = events[0]
            .occurred_at
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        assert_eq!((read.as_str(), import.untimed), (noon, 0), "{key}: {time}");
    }
}

#[test]
fn message_blocks_become_thinking_text_calls_and_results() {
    let lines = [
        json!({"session_id": "s", "timestamp": 1, "type": "assistant", "message": {
            "role": "assistant", "model": "m", "usage": {"input_tokens": 7, "output_tokens": 3},
            "content": [{"type": "thinking", "thinking": "hmm"}, {"type": "text", "text": "Reading."},
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "a.rs"}}]}}),
        json!({"session_id": "s", "timestamp": 2, "type": "user", "message": {"role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": true,
                "content": [{"type": "text", "text": "no such file"}]}]}}),
    ];
    let ((sessions, events), _) = import(&lines, None);
    assert_eq!(
        kinds(&events),
        [
            (EventKind::Thinking, "hmm"),
            (EventKind::AssistantMsg, "Reading."),
            (EventKind::ToolCall, "Read({\"file_path\":\"a.rs\"})"),
            (EventKind::Error, "no such file"),
        ]
    );
    assert_eq!(events[3].tool_call.as_ref().unwrap().tool_name, "Read");
    assert_eq!(events.iter().filter(|e| e.usage.is_some()).count(), 1);
    assert_eq!(sessions[0].primary_model.as_deref(), Some("m"));
}

#[test]
fn an_allowlist_holds_back_other_repos_and_sessions_without_one() {
    let allowed = [REPO.to_string()];
    let say = |session: &str, repo: Option<&str>, text: &str| {
        let mut line =
            json!({"session_id": session, "timestamp": 1, "role": "user", "content": text});
        if let Some(repo) = repo {
            line["repo_slug"] = json!(repo);
        }
        line
    };
    let lines = [
        say("mine", Some("https://github.com/acme/alpha.git"), "kept 1"),
        say("mine", None, "kept 2"),
        say("other", Some("github.com/acme/secret"), "held 1"),
        say("nowhere", None, "held 2"),
        say("mine", Some("github.com/acme/secret"), "held 3"),
        say("mine", None, "held 4"),
    ];
    let ((sessions, events), import) = import(&lines, Some(&allowed));
    assert_eq!(
        kinds(&events),
        [
            (EventKind::UserMsg, "kept 1"),
            (EventKind::UserMsg, "kept 2")
        ]
    );
    assert_eq!((sessions.len(), import.held_back), (1, 4));
}

#[test]
fn objects_without_a_message_are_skipped_and_the_smallest_messages_are_kept() {
    let mut import = JsonLines::new("ns", None);
    let empty = [
        json!({}),
        json!({"session_id": "s", "timestamp": 1, "id": "a", "model": "m"}),
        json!({"role": null, "content": null, "message": null}),
        json!({"message": {}}),
        json!([{}]),
    ];
    for line in &empty {
        import.add_line(line.to_string().as_bytes());
    }
    let lines: Vec<_> = import.skipped.iter().map(|s| s.line).collect();
    assert_eq!(lines, [1, 2, 3, 4, 5]);
    assert!(import.skipped[0].reason.contains("no message fields"));
    assert_eq!(import.untimed, 0);
    let (sessions, events) = import.take();
    assert!(sessions.is_empty() && events.is_empty());

    let kept = [
        json!({"role": "user"}),
        json!({"content": "hi"}),
        json!({"text": "hi"}),
        json!({"message": "hi"}),
        json!({"message": {"content": "hi"}}),
        json!({"tool_calls": [{"id": "c", "name": "Read"}]}),
        json!({"tool_call_id": "c"}),
        json!({"usage": {"input_tokens": 1}}),
        json!({"reasoning": "hm"}),
        json!({"type": "session_start"}),
        json!({"title": "A name"}),
    ];
    for line in &kept {
        import.add_line(line.to_string().as_bytes());
    }
    assert_eq!(import.skipped.len(), empty.len());
    assert_eq!(import.take().1.len(), kept.len());
}

#[test]
fn lines_that_cannot_be_read_are_reported_by_number() {
    let mut import = JsonLines::new("ns", None);
    let good = br#"{"session_id":"s","timestamp":1,"role":"user","content":"hi"}"#;
    import.add_line(good);
    import.add_line(b"\n");
    import.add_line(br#"{"session_id":"s","content":"cut o"#);
    import.add_line(b"\"just text\"");
    import.add_line(b"\xff\xfe");
    import.add_line(&vec![b'x'; MAX_LINE_BYTES + 1]);
    let found: Vec<_> = import.skipped.iter().map(|s| (s.line, s.reason)).collect();
    assert_eq!(
        found,
        [
            (3, "not complete JSON"),
            (4, "not a JSON object"),
            (5, "not UTF-8 text"),
            (6, "longer than 3 MiB"),
        ]
    );
    assert_eq!(import.take().1.len(), 1);
}
