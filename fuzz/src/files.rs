use std::fs::File;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use chrono::DateTime;
use tapekeep_harnesses::PollOutput;
use tapekeep_harnesses::json_lines::JsonLines;
use tapekeep_harnesses::parsers::{
    CodexRolloutState, parse_claude_code_line, parse_codex_line, parse_pi_line,
};
use tapekeep_schema::HarnessKind;
use tempfile::TempDir;

use crate::{read_all, source};

const LONG_AGO: Duration = Duration::from_secs(48 * 3600);
const NEXT_FILE: &[u8] = b"\n===\n";

thread_local! {
    static FOLDER: TempDir = tempfile::tempdir().unwrap();
}

fn in_folder(name: &str) -> PathBuf {
    FOLDER.with(|f| f.path().join(name))
}

// why: the readers wait for more while a file is fresh, so each one is read twice: just written, and long after
fn read_file(harness: HarnessKind, name: &str, data: &[u8]) {
    let path = in_folder(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, data).unwrap();
    let source = source(harness, path);
    let fresh = read_all(&source, PollOutput::default());
    let file = File::options().write(true).open(&source.path).unwrap();
    file.set_modified(SystemTime::now() - LONG_AGO).unwrap();
    read_all(&source, fresh);
}

fn numbered_lines(data: &[u8]) -> Vec<(i64, String)> {
    let text = String::from_utf8_lossy(data);
    (1..).zip(text.lines().map(str::to_string)).collect()
}

pub fn claude_code(data: &[u8]) {
    let at = DateTime::UNIX_EPOCH;
    for (n, line) in numbered_lines(data) {
        parse_claude_code_line("fuzz", "s1", None, n, &line, at, None);
        parse_claude_code_line("fuzz", "agent-1", Some("s1"), n, &line, at, None);
    }
    read_file(HarnessKind::ClaudeCode, "claude/s1.jsonl", data);
}

pub fn codex(data: &[u8]) {
    let mut state = CodexRolloutState::default();
    for (n, line) in numbered_lines(data) {
        let at = DateTime::UNIX_EPOCH;
        parse_codex_line("fuzz", "s1", n, &line, at, &mut state, |_| None);
        // why: the collector saves this state between two reads, so every state must survive that
        let saved = serde_json::to_string(&state).unwrap();
        state = serde_json::from_str(&saved).unwrap();
    }
    read_file(HarnessKind::Codex, "codex/sessions/rollout-1.jsonl", data);
}

pub fn pi(data: &[u8]) {
    for (n, line) in numbered_lines(data) {
        parse_pi_line("fuzz", "s1", n, &line, DateTime::UNIX_EPOCH, None);
    }
    read_file(HarnessKind::Pi, "pi/1_s1.jsonl", data);
}

pub fn json_lines(data: &[u8]) {
    let border = DateTime::from_timestamp(1_766_300_000, 0);
    let allowed = ["github.com/acme/alpha".to_string()];
    let readers = [
        JsonLines::new("fuzz", None),
        JsonLines::new("fuzz", Some(&allowed)).written_since(border),
    ];
    for mut reader in readers {
        for line in data.split(|b| *b == b'\n') {
            reader.add_line(line);
        }
        reader.add_waiting(Duration::ZERO);
        reader.take();
    }
}

// why: Gemini can continue a chat in a second file, and then the reader looks at both
pub fn gemini(data: &[u8]) {
    let at = data.windows(NEXT_FILE.len()).position(|w| w == NEXT_FILE);
    let (data, first) = match at {
        Some(at) => (&data[..at], Some(&data[at + NEXT_FILE.len()..])),
        None => (data, None),
    };
    let beside = in_folder("chats/session-0-abcd1234.jsonl");
    std::fs::create_dir_all(beside.parent().unwrap()).unwrap();
    match first {
        Some(first) => std::fs::write(&beside, first).unwrap(),
        None => drop(std::fs::remove_file(&beside)),
    }
    let kind = HarnessKind::GeminiCli;
    read_file(kind, "chats/session-1-abcd1234.jsonl", data);
    std::fs::remove_file(in_folder("chats/session-1-abcd1234.jsonl")).unwrap();
    read_file(kind, "chats/session-1-abcd1234.json", data);
    std::fs::remove_file(in_folder("chats/session-1-abcd1234.json")).unwrap();
}

pub fn goose_jsonl(data: &[u8]) {
    read_file(HarnessKind::Goose, "goose/20251221_1.jsonl", data);
}

pub fn copilot(data: &[u8]) {
    let kind = HarnessKind::Copilot;
    read_file(kind, "copilot/chatSessions/s1.jsonl", data);
    let _ = std::fs::remove_file(in_folder("copilot/chatSessions/s1.jsonl"));
    read_file(kind, "copilot/chatSessions/s1.json", data);
    let _ = std::fs::remove_file(in_folder("copilot/chatSessions/s1.json"));
    read_file(kind, "copilot/session-state/s1/events.jsonl", data);
    let _ = std::fs::remove_file(in_folder("copilot/session-state/s1/events.jsonl"));
}

pub fn cline(data: &[u8]) {
    let kind = HarnessKind::Cline;
    read_file(kind, "cline/sessions/s1/messages.json", data);
    read_file(kind, "cline/tasks/t1/api_conversation_history.json", data);
}

pub fn amp(data: &[u8]) {
    read_file(HarnessKind::Amp, "amp/threads/T-1.json", data);
}

pub fn grok_log(data: &[u8]) {
    read_file(
        HarnessKind::Grok,
        "grok/sessions/proj/s1/updates.jsonl",
        data,
    );
}

pub fn antigravity(data: &[u8]) {
    read_file(
        HarnessKind::Antigravity,
        "antigravity/brain/c1/.system_generated/logs/transcript_full.jsonl",
        data,
    );
}

pub fn aider(data: &[u8]) {
    read_file(HarnessKind::Aider, "aider/.aider.chat.history.md", data);
}
