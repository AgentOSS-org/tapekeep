#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::json;
use tapekeep_schema::{BatchEnvelope, MAX_BATCH_BYTES, zstd_decompress_bounded};
use tempfile::TempDir;

fn ingest(home: &TempDir, input: &str) -> Output {
    run(home, &["ingest", "--all-repos"], input)
}

fn run(home: &TempDir, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn queued(home: &TempDir) -> Vec<BatchEnvelope> {
    let db = home.path().join(".local/state/tapekeep/client.db");
    let db = rusqlite::Connection::open(db).unwrap();
    let mut rows = db
        .prepare("SELECT payload FROM uploads ORDER BY id")
        .unwrap();
    rows.query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|z| zstd_decompress_bounded(&z.unwrap(), MAX_BATCH_BYTES, usize::MAX).unwrap())
        .map(|raw| serde_json::from_slice(&raw).unwrap())
        .collect()
}

fn message(second: usize, text: &str) -> String {
    json!({"session_id": "s", "timestamp": 1_797_768_000 + second, "role": "user", "content": text})
        .to_string()
        + "\n"
}

#[test]
fn a_large_import_becomes_uploads_the_server_accepts() {
    let home = tempfile::tempdir().unwrap();
    let input: String = (0..12)
        .map(|n| message(n, &"\"quoted\"\t".repeat(30_000)))
        .collect();
    let out = ingest(&home, &input);
    assert!(out.status.success(), "{out:?}");
    let batches = queued(&home);
    assert!(batches.len() > 1, "{}", batches.len());
    let numbers: Vec<i64> = batches
        .iter()
        .flat_map(|b| b.events.iter().map(|e| e.seq_num))
        .collect();
    assert_eq!(numbers, (1..=12).collect::<Vec<i64>>());
}

#[test]
fn a_session_sent_line_by_line_keeps_counting() {
    let home = tempfile::tempdir().unwrap();
    for n in 0..3 {
        assert!(
            ingest(&home, &message(n, &format!("prompt {n}")))
                .status
                .success()
        );
    }
    let found: Vec<(i64, String)> = queued(&home)
        .into_iter()
        .flat_map(|b| b.events)
        .map(|e| (e.seq_num, e.text_body))
        .collect();
    assert_eq!(
        found,
        [
            (1, "prompt 0".into()),
            (2, "prompt 1".into()),
            (3, "prompt 2".into())
        ]
    );
}

#[test]
fn broken_lines_are_named_and_the_rest_is_kept() {
    let home = tempfile::tempdir().unwrap();
    let input = format!(
        "{}{{\"session_id\": \"s\", \"cont\n{}",
        message(1, "one"),
        message(2, "two")
    );
    let out = ingest(&home, &input);
    let errors = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(errors.contains("line 2: not complete JSON"), "{errors}");
    assert_eq!(queued(&home)[0].events.len(), 2);
}

#[test]
fn input_that_is_not_one_message_per_line_is_a_mistake_in_the_input() {
    let pretty = "{\n  \"role\": \"user\",\n  \"content\": \"hi\"\n}\n";
    for (input, reason) in [
        (pretty, "line 1: not complete JSON"),
        ("{}\n", "line 1: no message fields"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let out = ingest(&home, input);
        let errors = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{errors}");
        for part in [reason, "E_INVALID_INPUT", "one JSON object per line"] {
            assert!(errors.contains(part), "{part}: {errors}");
        }
        assert!(!errors.contains("tapekeep doctor"), "{errors}");
        assert!(queued(&home).is_empty());
    }
}

#[test]
fn the_allowlist_counts_for_imports_too() {
    let home = tempfile::tempdir().unwrap();
    let out = run(&home, &["ingest"], &message(1, "private"));
    let errors = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{errors}");
    assert!(errors.contains("1 message(s) held back"), "{errors}");
    assert!(queued(&home).is_empty());
}

#[test]
fn json_says_why_the_allowlist_held_everything_back() {
    let home = tempfile::tempdir().unwrap();
    let list = ["init", "--allow-repo", "github.com/acme/billing"];
    assert!(run(&home, &list, "").status.success());
    let other = json!({"session_id": "o", "timestamp": 1_797_768_000, "repo_slug": "github.com/acme/other", "role": "user", "content": "hi"});
    for input in [message(1, "no repo"), format!("{other}\n")] {
        let out = run(&home, &["ingest", "--json"], &input);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["held_back"], 1);
        let error: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        let error = &error["error"];
        assert_eq!(error["code"], "E_INVALID_INPUT");
        let said = error.to_string();
        for part in ["`repo_slug`", "allowlist", "--allow-repo", "--all-repos"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(!said.contains("doctor"), "{said}");
        assert!(queued(&home).is_empty());
    }
}

#[test]
fn a_conversation_goes_on_with_what_version_1_0_0_rc_1_remembered_of_it() {
    let home = tempfile::tempdir().unwrap();
    assert!(
        ingest(&home, &message(0, "another session"))
            .status
            .success()
    );
    let older = include_str!("fixtures/otlp/telemetry-memory-1.0.0-rc.1.json");
    let older: serde_json::Value = serde_json::from_str(older).unwrap();
    let db = home.path().join(".local/state/tapekeep/client.db");
    let db = rusqlite::Connection::open(db).unwrap();
    for row in older["rows"].as_array().unwrap() {
        let sql =
            "INSERT INTO import_memory (session_uid, key, place, value) VALUES (?1, ?2, ?3, ?4)";
        let text = |n: usize| row[n].as_str().unwrap();
        db.execute(
            sql,
            rusqlite::params![text(0), text(1), row[2].as_i64(), text(3)],
        )
        .unwrap();
    }
    let stored = older["events"].as_array().unwrap();
    let stored: BTreeSet<_> = stored
        .iter()
        .map(|e| e.as_str().unwrap().to_string())
        .collect();

    // why: the two calls come in two runs, because what was taken over must be found again after a restart
    for call in include_str!("fixtures/otlp/telemetry-goes-on.jsonl").lines() {
        let out = ingest(&home, call);
        assert!(out.status.success(), "{out:?}");
    }
    let events = queued(&home).into_iter().flat_map(|b| b.events);
    let sent: Vec<_> = events
        .filter(|e| e.text_body != "another session" && !stored.contains(&e.event_uid))
        .map(|e| (e.event_uid, e.text_body))
        .collect();
    let new: BTreeSet<_> = sent.iter().collect();
    let texts: BTreeSet<_> = new.iter().map(|(_, text)| text.as_str()).collect();
    let wanted = [
        "delete it",
        "done",
        "gone",
        "shell({\"command\":\"rm a.txt\"})",
    ];
    assert_eq!((new.len(), texts), (4, BTreeSet::from(wanted)));
}

#[test]
fn a_note_that_cannot_be_read_is_named_once_and_stops_nothing() {
    let home = tempfile::tempdir().unwrap();
    let calls = include_str!("fixtures/otlp/telemetry-goes-on.jsonl");
    let first = calls.lines().next().unwrap();
    assert!(ingest(&home, first).status.success());
    let db = home.path().join(".local/state/tapekeep/client.db");
    let db = rusqlite::Connection::open(db).unwrap();
    let sql = "UPDATE import_memory SET value = '{\"form\":9}' WHERE key NOT LIKE 'call-id:%'";
    assert!(db.execute(sql, []).unwrap() > 1);

    let out = ingest(&home, calls);
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{said}");
    let note = "a note about the session c cannot be read (import_memory in client.db, ";
    assert_eq!(said.matches(note).count(), 1, "{said}");
    let events = queued(&home).into_iter().flat_map(|b| b.events);
    let texts: BTreeSet<_> = events.map(|e| e.text_body).collect();
    assert!(
        texts.contains("gone") && texts.contains("done"),
        "{texts:?}"
    );
}
