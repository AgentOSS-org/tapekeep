#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tapekeep_harnesses::{ClineAdapter, DiscoveredSource, DiscoveryConfig, HarnessAdapter};
use tapekeep_schema::{EventKind, EventRecord, FileOp, HarnessKind, SessionLink, SessionUpsert};
use tapekeep_spool::SourceCheckpoint;

const MESSAGES: &str = include_str!("fixtures/cline-3.0.77/session.messages.json");
const MANIFEST: &str = include_str!("fixtures/cline-3.0.77/session.json");
const ID: &str = "1797952996890_ssh4j";

struct Home {
    dir: tempfile::TempDir,
    checkpoint: Option<SourceCheckpoint>,
    sessions: BTreeMap<String, SessionUpsert>,
    events: BTreeMap<String, EventRecord>,
}

impl Home {
    fn new() -> Self {
        let home = Self {
            dir: tempfile::tempdir().unwrap(),
            checkpoint: None,
            sessions: BTreeMap::new(),
            events: BTreeMap::new(),
        };
        std::fs::create_dir_all(home.messages().parent().unwrap()).unwrap();
        std::fs::write(home.folder().join(format!("{ID}.json")), MANIFEST).unwrap();
        home
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("sessions").join(ID)
    }

    fn messages(&self) -> PathBuf {
        self.folder().join(format!("{ID}.messages.json"))
    }

    fn sources(&self) -> Vec<DiscoveredSource> {
        let mut cfg = DiscoveryConfig::from_env();
        cfg.home_dir = self.dir.path().into();
        cfg.vscode_user_dir = None;
        cfg.cursor_user_dir = None;
        cfg.kilo_data_dir = None;
        cfg.cline_sessions_dir = Some(self.dir.path().join("sessions"));
        ClineAdapter.discover(&cfg)
    }

    fn read(&mut self, text: &str) -> usize {
        std::fs::write(self.messages(), text).unwrap();
        self.poll()
    }

    fn poll(&mut self) -> usize {
        let source = self.sources().remove(0);
        let out = ClineAdapter
            .poll_incremental("t", &source, self.checkpoint.as_ref())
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
}

fn first_messages(count: usize) -> String {
    let mut doc: Value = serde_json::from_str(MESSAGES).unwrap();
    doc["messages"].as_array_mut().unwrap().truncate(count);
    serde_json::to_string_pretty(&doc).unwrap()
}

fn message_count() -> usize {
    let doc: Value = serde_json::from_str(MESSAGES).unwrap();
    doc["messages"].as_array().unwrap().len()
}

fn read_once() -> Home {
    let mut home = Home::new();
    home.read(MESSAGES);
    home
}

#[test]
fn genuine_session_is_read_completely() {
    let home = read_once();
    let session = home.sessions.values().next().unwrap();
    assert_eq!(session.harness, HarnessKind::Cline);
    assert_eq!(session.external_session_id, ID);
    assert_eq!(
        session.title.as_deref(),
        Some("Probe one: platypus-turnstile")
    );
    assert_eq!(session.repo_slug.as_deref(), Some("github.com/acme/alpha"));
    assert_eq!(session.primary_model.as_deref(), Some("mock"));
    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    assert_eq!(
        session.started_at.timestamp_millis(),
        chrono::DateTime::parse_from_rfc3339(manifest["started_at"].as_str().unwrap())
            .unwrap()
            .timestamp_millis()
    );

    let events = home.in_order();
    let texts = |kind| -> Vec<&str> {
        events
            .iter()
            .filter(|e| e.event_kind == kind)
            .map(|e| e.text_body.as_str())
            .collect()
    };
    assert_eq!(
        texts(EventKind::UserMsg),
        ["Probe one: platypus-turnstile", "Probe two: heron-lantern"]
    );
    assert_eq!(texts(EventKind::Meta).len(), 1);
    assert_eq!(
        texts(EventKind::AssistantMsg),
        [
            "Let me look.",
            "That worked, now a check.",
            "Writing the note.",
            "Canned reply 1: wombat-semaphore.",
            "Let me look.",
            "That worked, now a check.",
            "Writing the note.",
            "Canned reply 2: wombat-semaphore.",
        ]
    );
    assert_eq!(texts(EventKind::ToolCall).len(), 7);
    assert_eq!(texts(EventKind::ToolResult).len(), 5);
    let failures: Vec<_> = events
        .iter()
        .filter(|e| e.event_kind == EventKind::Error)
        .collect();
    assert_eq!(failures.len(), 2);
    let failed = failures[0].tool_call.as_ref().unwrap();
    assert_eq!(failed.tool_name, "run_commands");
    assert_eq!(failed.exit_code, Some(2));
    assert!(failures[0].text_body.contains("/missing-heron"));
    let written = events.iter().flat_map(|e| &e.files_touched).next().unwrap();
    assert_eq!(written.op, FileOp::Write);
    assert!(written.path_rel.ends_with("note1.txt"));

    let usage: Vec<_> = events.iter().filter_map(|e| e.usage.as_ref()).collect();
    let keys: BTreeSet<_> = usage.iter().map(|u| &u.dedup_key).collect();
    assert_eq!((usage.len(), keys.len()), (8, 8));
    assert_eq!(usage.iter().map(|u| u.input_tokens).sum::<i64>(), 1132);
    assert_eq!(usage.iter().map(|u| u.output_tokens).sum::<i64>(), 172);
    assert_eq!(usage.iter().map(|u| u.cache_read_tokens).sum::<i64>(), 80);
}

#[test]
fn any_split_into_reads_saves_the_same_as_one_read() {
    let once = read_once();
    let total = message_count();
    let mut seed = 0x5EED_CAFE_u64;
    for _ in 0..200 {
        let mut home = Home::new();
        let mut upto = 0;
        while upto < total {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            upto = (upto + (seed >> 40) as usize % 5).min(total);
            let text = first_messages(upto);
            if seed >> 63 == 1 {
                assert_eq!(home.read(&text[..text.len() / 2]), 0);
            }
            home.read(&text);
        }
        assert_eq!(home.poll(), 0);
        assert_eq!(home.events, once.events);
        assert_eq!(home.sessions, once.sessions);
    }
}

#[test]
fn a_fork_an_undo_or_an_import_keeps_the_copied_messages_but_not_their_tokens() {
    let whole = read_once();
    let mut doc: Value = serde_json::from_str(MESSAGES).unwrap();
    let own_ms = doc["messages"][message_count() / 2]["ts"].as_i64().unwrap();
    let at = chrono::DateTime::from_timestamp_millis(own_ms)
        .unwrap()
        .to_rfc3339();
    let said = |home: &Home| -> Vec<String> {
        let events = home.in_order().into_iter();
        let said = events.filter(|e| e.event_kind != EventKind::Usage);
        said.map(|e| e.text_body.clone()).collect()
    };
    let tokens = |home: &Home, since: i64| -> i64 {
        let events = home.in_order().into_iter();
        let events = events.filter(|e| e.occurred_at.timestamp_millis() >= since);
        let usage = events.filter_map(|e| e.usage.as_ref());
        usage.map(|u| u.input_tokens + u.output_tokens).sum()
    };
    let (all, own) = (tokens(&whole, 0), tokens(&whole, own_ms));
    assert!(own > 0 && own < all);
    let started: Value = serde_json::from_str(MANIFEST).unwrap();
    let started = started["started_at"].as_str().unwrap();
    let import = json!({"mode": "import", "trigger": "opencode"});
    let new_id = format!("{own_ms}_new");
    for (id, started, metadata, counted) in [
        (new_id.as_str(), at.as_str(), json!({}), own),
        ("named-by-hand", &at, json!({}), own),
        (ID, &at, json!({}), all),
        (
            ID,
            started,
            json!({"sessionHistoryOrigin": import, "importedFrom": {"importedAt": at}}),
            own,
        ),
        (ID, started, json!({"sessionHistoryOrigin": import}), 0),
    ] {
        let mut manifest: Value = serde_json::from_str(MANIFEST).unwrap();
        manifest["session_id"] = json!(id);
        manifest["started_at"] = json!(started);
        manifest["metadata"] = metadata;
        doc["sessionId"] = json!(id);
        let mut copy = Home::new();
        let path = copy.folder().join(format!("{ID}.json"));
        std::fs::write(path, manifest.to_string()).unwrap();
        copy.read(&doc.to_string());
        assert_eq!(said(&copy), said(&whole));
        assert_eq!(tokens(&copy, 0), counted, "{id} {started}");
    }
}

#[test]
fn a_later_read_hands_over_only_what_is_new() {
    let mut home = Home::new();
    let first = home.read(&first_messages(10));
    let second = home.read(MESSAGES);
    assert_eq!(first + second, home.events.len());
}

#[test]
fn going_back_to_a_checkpoint_keeps_both_versions() {
    let mut home = read_once();
    let before = home.events.len();
    let mut doc: Value = serde_json::from_str(&first_messages(10)).unwrap();
    for n in 0..12 {
        doc["messages"].as_array_mut().unwrap().push(json!({
            "id": format!("again-{n}"), "role": "user", "ts": 1_797_953_100_000_i64 + n,
            "content": [{"type": "text", "text": format!("another way {n}")}],
        }));
    }
    home.read(&doc.to_string());
    assert_eq!(home.events.len(), before + 12);
}

#[test]
fn subagents_provider_tools_and_other_blocks() {
    let mut home = Home::new();
    let doc = json!({
        "version": 1, "agent": "subagent", "sessionId": format!("{ID}__scout"),
        "origin": {"source": "cli", "mode": "user", "parentThreadId": ID},
        "messages": [
            {"id": "a", "role": "user", "ts": 1_797_953_000_000_i64, "content":
                "<mode_notice>switched</mode_notice><user_command slash=\"team\">look around</user_command>"},
            {"id": "b", "role": "assistant", "ts": 1_797_953_001_000_i64,
             "modelInfo": {"id": "m", "provider": "p"}, "metrics": {"inputTokens": 5, "outputTokens": 1},
             "metadata": {"modelToolActivities": [{"toolCallId": "w1", "toolName": "web_search",
                "execution": "provider", "input": {"query": "herons"}, "output": [{"title": "Herons"}]}]},
             "content": [{"type": "thinking", "thinking": "hmm"},
                {"type": "redacted_thinking", "data": "c2VjcmV0"},
                {"type": "tool_use", "id": "r1", "name": "read_files",
                 "input": {"files": [{"path": "a.rs"}, {"path": "b.rs"}]}}]},
            {"id": "c", "role": "user", "ts": 1_797_953_002_000_i64, "content": [
                {"type": "tool_result", "tool_use_id": "r1", "name": "read_files", "content": "", "is_error": true},
                {"type": "image", "data": "aGVyb24=", "mediaType": "image/png"}]},
        ],
    });
    home.read(&doc.to_string());
    let session = home.sessions.values().next().unwrap();
    let parent = tapekeep_schema::derive_session_uid("t", HarnessKind::Cline, ID);
    assert_eq!(session.parent_session_uid, Some(parent));
    assert_eq!(session.parent_link, Some(SessionLink::SubAgent));
    assert_eq!(session.repo_slug.as_deref(), Some("github.com/acme/alpha"));
    let events = home.in_order();
    let seen: Vec<_> = events
        .iter()
        .map(|e| (e.event_kind, e.text_body.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            (EventKind::UserMsg, "/team look around"),
            (EventKind::ToolCall, "web_search({\"query\":\"herons\"})"),
            (EventKind::ToolResult, "[{\"title\":\"Herons\"}]"),
            (EventKind::Thinking, "hmm"),
            (EventKind::Thinking, "[redacted_thinking]"),
            (
                EventKind::ToolCall,
                "read_files({\"files\":[{\"path\":\"a.rs\"},{\"path\":\"b.rs\"}]})"
            ),
            (EventKind::Error, "(no output)"),
            (EventKind::UserMsg, "[image]"),
        ]
    );
    assert_eq!(events[5].files_touched.len(), 2);
    assert_eq!(events.iter().filter(|e| e.usage.is_some()).count(), 1);
}

#[test]
fn a_named_cline_folder_is_searched_too() {
    let home = read_once();
    let data = home.dir.path().join("copy/data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::rename(home.dir.path().join("sessions"), data.join("sessions")).unwrap();
    for folder in [
        Path::new("copy"),
        Path::new("copy/data"),
        Path::new("copy/data/sessions"),
    ] {
        let mut cfg = DiscoveryConfig::from_env();
        cfg.vscode_user_dir = None;
        cfg.cursor_user_dir = None;
        cfg.kilo_data_dir = None;
        cfg.cline_sessions_dir = None;
        cfg.add_harness_dir(HarnessKind::Cline, home.dir.path().join(folder));
        assert_eq!(ClineAdapter.discover(&cfg).len(), 1, "{}", folder.display());
    }
}

#[test]
fn a_fork_names_the_session_it_was_copied_from() {
    for (from, link) in [
        ("1797952000000_older", Some(SessionLink::Fork)),
        (ID, None),
        ("", None),
    ] {
        let mut home = Home::new();
        let mut manifest: Value = serde_json::from_str(MANIFEST).unwrap();
        manifest["metadata"]["fork"] = json!({"forkedFromSessionId": from});
        let path = home.folder().join(format!("{ID}.json"));
        std::fs::write(path, manifest.to_string()).unwrap();
        home.read(MESSAGES);
        let session = home.sessions.values().next().unwrap();
        let parent = tapekeep_schema::derive_session_uid("t", HarnessKind::Cline, from);
        assert_eq!(session.parent_session_uid, link.map(|_| parent), "{from}");
        assert_eq!(session.parent_link, link, "{from}");
    }
}
