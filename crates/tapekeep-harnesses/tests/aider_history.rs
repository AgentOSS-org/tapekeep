#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;
use tapekeep_harnesses::{AiderAdapter, DiscoveryConfig, HarnessAdapter};
use tapekeep_schema::{EventKind, EventRecord, SessionUpsert};
use tapekeep_spool::SourceCheckpoint;

fn genuine(part: &str) -> String {
    let all: Value =
        serde_json::from_str(include_str!("fixtures/aider-0.86.2/history.json")).unwrap();
    let lines: Vec<&str> = all[part]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    lines.join("\n")
}

struct Project {
    dir: tempfile::TempDir,
    checkpoint: Option<SourceCheckpoint>,
    sessions: BTreeMap<String, SessionUpsert>,
    events: BTreeMap<String, EventRecord>,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:acme/alpha.git\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(".aider.input.history"), genuine("input")).unwrap();
        Self {
            dir,
            checkpoint: None,
            sessions: BTreeMap::new(),
            events: BTreeMap::new(),
        }
    }

    fn chat(&self) -> PathBuf {
        self.dir.path().join(".aider.chat.history.md")
    }

    fn write(&self, text: &[u8]) {
        std::fs::write(self.chat(), text).unwrap();
    }

    fn leave_alone(&self) {
        std::fs::File::options()
            .append(true)
            .open(self.chat())
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    }

    fn poll(&mut self) -> usize {
        let mut cfg = DiscoveryConfig::from_env();
        cfg.workspace_roots = vec![self.dir.path().to_path_buf()];
        let found = AiderAdapter.discover(&cfg);
        let out = AiderAdapter
            .poll_incremental("team", &found[0], self.checkpoint.as_ref())
            .unwrap();
        if out.next_checkpoint.is_some() {
            self.checkpoint = out.next_checkpoint;
        }
        for s in out.sessions {
            self.sessions
                .entry(s.session_uid.clone())
                .and_modify(|old| old.primary_model.clone_from(&s.primary_model))
                .or_insert(s);
        }
        let sent = out.events.len();
        for e in out.events {
            self.events.entry(e.event_uid.clone()).or_insert(e);
        }
        sent
    }

    fn told(&self) -> Vec<&EventRecord> {
        let mut all: Vec<&EventRecord> = self.events.values().collect();
        all.sort_by_key(|e| (self.sessions[&e.session_uid].started_at, e.seq_num));
        all
    }
}

fn local(text: &str) -> DateTime<Utc> {
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").unwrap();
    Local
        .from_local_datetime(&naive)
        .earliest()
        .unwrap()
        .with_timezone(&Utc)
}

fn read_once(text: &str) -> Project {
    let mut p = Project::new();
    p.write(text.as_bytes());
    p.leave_alone();
    p.poll();
    p
}

#[test]
fn a_genuine_history_gives_every_prompt_reply_and_notice_its_own_role() {
    let p = read_once(&genuine("chat"));
    assert_eq!(p.sessions.len(), 2);
    let talk: Vec<(EventKind, String)> = p
        .told()
        .iter()
        .filter(|e| e.event_kind != EventKind::Meta)
        .map(|e| {
            let start: String = e.text_body.replace('\n', "|").chars().take(34).collect();
            (e.event_kind, start)
        })
        .collect();
    let expected = [
        (EventKind::UserMsg, "Probe plain question"),
        (EventKind::AssistantMsg, "Canned reply: wombat-semaphore."),
        (EventKind::UserMsg, "/add a.txt"),
        (EventKind::UserMsg, "Probe edit please"),
        (
            EventKind::AssistantMsg,
            "I will change the greeting.||a.txt",
        ),
        (EventKind::UserMsg, "Probe again please"),
        (
            EventKind::AssistantMsg,
            "I will change the greeting.||a.txt",
        ),
        (EventKind::AssistantMsg, "Canned reply: wombat-semaphore."),
        (EventKind::UserMsg, "/chat-mode code"),
        (EventKind::UserMsg, "Probe heading please"),
        (
            EventKind::AssistantMsg,
            "Two notes.||#### Setup||Use the la",
        ),
        (EventKind::UserMsg, "Probe think please"),
        (EventKind::Thinking, "First I weigh the wombat."),
        (EventKind::AssistantMsg, "The answer is axolotl."),
        (EventKind::UserMsg, "Probe first line||second line cach"),
        (EventKind::AssistantMsg, "Canned reply: wombat-semaphore."),
        (EventKind::UserMsg, "/clear"),
        (EventKind::UserMsg, "/model"),
        (EventKind::UserMsg, "Probe slow please"),
        (
            EventKind::AssistantMsg,
            "word0 word1 word2 word3 word4 word",
        ),
        (EventKind::UserMsg, "/exit"),
        (EventKind::UserMsg, "Probe cache figures"),
        (EventKind::AssistantMsg, "chore: greet the heron"),
    ];
    assert_eq!(talk, expected.map(|(k, t)| (k, t.to_string())));
    assert!(p.told().iter().all(|e| {
        let role = e.role.as_deref();
        match e.event_kind {
            EventKind::Meta => role == Some("system"),
            EventKind::UserMsg => role == Some("user"),
            _ => role == Some("assistant"),
        }
    }));
}

#[test]
fn a_genuine_history_gives_times_model_tokens_repo_and_files() {
    let p = read_once(&genuine("chat"));
    let first = p.sessions.values().min_by_key(|s| s.started_at).unwrap();
    assert_eq!(first.started_at, local("2026-12-22 15:51:38"));
    for s in p.sessions.values() {
        assert_eq!(s.primary_model.as_deref(), Some("openai/mock"));
        assert_eq!(s.repo_slug.as_deref(), Some("github.com/acme/alpha"));
    }
    let told = p.told();
    let at = |text: &str| {
        told.iter()
            .find(|e| e.text_body.starts_with(text))
            .unwrap()
            .occurred_at
    };
    assert_eq!(at("Probe slow"), local("2026-12-22 15:52:06.367709"));
    assert_eq!(at("word0"), local("2026-12-22 15:52:06.367709"));
    assert_eq!(at("Probe cache"), local("2026-12-22 15:52:14.374763"));
    let tokens: Vec<(i64, i64, i64, i64)> = told
        .iter()
        .filter_map(|e| e.usage.as_ref())
        .map(|u| {
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens,
            )
        })
        .collect();
    assert_eq!(
        tokens,
        [
            (2500, 9, 0, 0),
            (2500, 25, 0, 0),
            (2500, 25, 0, 0),
            (2700, 9, 0, 0),
            (966, 21, 0, 0),
            (998, 65, 0, 0),
            (1000, 9, 0, 0),
            (1000, 42, 300, 200),
        ]
    );
    let files: Vec<&str> = told
        .iter()
        .flat_map(|e| &e.files_touched)
        .map(|f| f.path_rel.as_str())
        .collect();
    assert_eq!(files, ["a.txt"]);
}

#[test]
fn reading_in_any_number_of_pieces_saves_the_same_as_reading_once() {
    let chat = genuine("chat");
    let mut p = read_once(&chat);
    let (sessions, events) = (p.sessions.clone(), p.events.clone());
    for step in [3, 41, 500, 2047] {
        p.checkpoint = None;
        p.sessions.clear();
        p.events.clear();
        let mut sent = 0;
        for end in (step..chat.len()).step_by(step) {
            p.write(&chat.as_bytes()[..end]);
            sent += p.poll();
        }
        p.write(chat.as_bytes());
        sent += p.poll();
        p.leave_alone();
        sent += p.poll();
        assert_eq!(p.events, events, "pieces of {step} bytes");
        assert_eq!(p.sessions, sessions, "pieces of {step} bytes");
        assert_eq!(sent, events.len(), "nothing is sent twice");
    }
}

#[test]
fn an_interrupted_reply_at_the_end_is_saved_once_aider_is_quiet() {
    let chat = genuine("chat");
    let end = chat.find("#### /exit").unwrap();
    let mut p = Project::new();
    p.write(&chat.as_bytes()[..end]);
    p.poll();
    let has_reply = |p: &Project| p.told().iter().any(|e| e.text_body.starts_with("word0"));
    assert!(!has_reply(&p));
    p.leave_alone();
    p.poll();
    assert!(has_reply(&p));
    assert_eq!(p.poll(), 0);
}

#[test]
fn a_deleted_history_that_starts_again_is_read_from_its_start() {
    let chat = genuine("chat");
    let second = chat.rfind("# aider chat started at ").unwrap();
    let mut p = Project::new();
    p.write(&chat.as_bytes()[..second]);
    p.leave_alone();
    p.poll();
    let before = p.events.len();
    p.write(&chat.as_bytes()[second..]);
    p.leave_alone();
    p.poll();
    assert_eq!(p.sessions.len(), 2);
    assert_eq!(p.events.len() - before, 7);
}

#[test]
fn two_prompts_in_a_row_and_two_sessions_in_one_second_stay_apart() {
    let start = "\n# aider chat started at 2026-12-22 09:00:00\n\n";
    let turn = "\n#### /drop  \n\n#### Same question  \n\nSame answer\n\n\
                > Tokens: 12k sent, 1,234 received.  \n";
    let p = read_once(&format!("{start}{turn}{start}{turn}{start}"));
    assert_eq!(p.sessions.len(), 2);
    assert_eq!(p.events.len(), 6);
    let usage = p.told().iter().find_map(|e| e.usage.clone()).unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (12000, 1234));
}

#[test]
fn token_counts_too_large_to_add_up_count_as_zero() {
    for (told, wanted) in [
        ("9223372036854775807k sent, 12 received", [0, 12, 0, 0]),
        ("9223372036854775.9k sent, 12 received", [0, 12, 0, 0]),
        (
            "5k sent, 9223372036854775807 cache write, 9223372036854775807 cache hit, 12 received",
            [5000, 12, 0, 0],
        ),
        (
            "5k sent, 1k cache write, 1k cache hit, 12 received",
            [2000, 12, 1000, 1000],
        ),
    ] {
        let text = format!(
            "\n# aider chat started at 2026-12-22 09:00:00\n\n\n#### Hi  \n\nHello\n\n> Tokens: {told}.  \n"
        );
        let p = read_once(&text);
        let u = p.told().iter().find_map(|e| e.usage.clone()).unwrap();
        let read = [
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens,
        ];
        assert_eq!(read, wanted, "{told}");
    }
}
