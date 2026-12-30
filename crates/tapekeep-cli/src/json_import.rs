use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tapekeep_harnesses::json_lines::{JsonLines, MAX_LINE_BYTES, OtlpMemory, Recall, SkippedLine};
use tapekeep_redact::{REDACTOR_VERSION, Redactor};
use tapekeep_schema::{
    BatchEnvelope, E_INVALID_INPUT, EventRecord, HarnessKind, RedactionProof, SessionUpsert,
    WIRE_SCHEMA_VERSION, derive_session_uid,
};
use tapekeep_spool::{ImportMemory, Queue};

use crate::onboarding::CliError;
use crate::tables::for_reader;

const SKIPPED_LINES_SHOWN: usize = 5;
const SKIPPED_LINES_IN_JSON: usize = 100;
const ONE_PER_LINE: &str = "Write one JSON object per line, not one spread over several lines, each with a message such as {\"role\":\"user\",\"content\":\"Fix the parser\"}. `tapekeep ingest --help` shows an example.";

const HOW_TO_ALLOW: &str = "Name every repo you want with `tapekeep init --allow-repo <github.com/owner/repo>`, or import all sessions of this input with `tapekeep ingest --all-repos`.";

pub struct ImportTarget<'a> {
    pub namespace: &'a str,
    pub client_id: &'a str,
    pub host_label: &'a str,
    pub redactor: &'a Redactor,
    pub server: &'a str,
    pub origin: &'a str,
    pub queue: &'a Arc<Mutex<Queue>>,
}

#[derive(Default)]
pub struct ImportReport {
    pub events: usize,
    pub stored_before: usize,
    pub repeated: usize,
    pub sessions: usize,
    pub chunks: usize,
    pub skipped: Vec<SkippedLine>,
    pub held_back: usize,
    pub untimed: usize,
    pub in_logs: usize,
    pub not_messages: usize,
    pub older: usize,
    pub older_chats: HashSet<String>,
}

pub fn import_lines(
    target: &ImportTarget<'_>,
    mut lines: JsonLines,
    input: &mut impl BufRead,
) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    let mut session_uids = HashSet::new();
    let mut waiting: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0;
    loop {
        let mut line = Vec::new();
        let at_end = input.read_until(b'\n', &mut line)? == 0;
        if at_end || (bytes > 0 && bytes + line.len() > MAX_LINE_BYTES) {
            let _turn = target.turn()?;
            lines = lines.remembering(target.recall());
            for line in waiting.drain(..) {
                lines.add_line(&line);
            }
            if at_end {
                lines.add_waiting(Duration::ZERO);
            }
            bytes = 0;
            let (sessions, events) = lines.take();
            session_uids.extend(sessions.iter().map(|s| s.session_uid.clone()));
            let total = events.len();
            let new = target
                .queue(sessions, events, &mut lines.otlp)
                .context("the import stopped part-way; run it again")?;
            report.events += new;
            report.stored_before += total - new;
            report.chunks += usize::from(total > 0);
        }
        if at_end {
            break;
        }
        bytes += line.len();
        waiting.push(line);
    }
    report.sessions = session_uids.len();
    report.held_back = lines.held_back;
    report.untimed = lines.untimed;
    report.in_logs = lines.in_logs;
    report.repeated = lines.repeated;
    report.not_messages = lines.not_messages;
    report.older = lines.older;
    report.older_chats = lines.older_chats;
    report.skipped = lines.skipped;
    Ok(report)
}

impl ImportTarget<'_> {
    // why: `ingest` and the running watcher must not give two messages the same place
    pub fn turn(&self) -> Result<File> {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let path = queue.state_dir().join("import.lock");
        drop(queue);
        let mut options = File::options();
        let turn = options
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        turn.lock()?;
        Ok(turn)
    }

    pub fn recall(&self) -> Recall {
        let (queue, namespace) = (Arc::clone(self.queue), self.namespace.to_string());
        Box::new(move |session_id, key| {
            let uid = derive_session_uid(&namespace, HarnessKind::Otlp, session_id);
            let queue = queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.import_memory(&uid, key).ok()
        })
    }

    pub fn queue(
        &self,
        mut sessions: Vec<SessionUpsert>,
        events: Vec<EventRecord>,
        memory: &mut OtlpMemory,
    ) -> Result<usize> {
        if memory.cannot_recall() {
            bail!("Tapekeep could not read what it stored of this session before");
        }
        for row in memory.take_unreadable() {
            eprintln!(
                "tapekeep: a note about the session {} cannot be read (import_memory in client.db, {} {}). The session goes on, but messages from before can be stored twice",
                for_reader(&row.session_id),
                for_reader(&row.key),
                row.place
            );
        }
        let changes = memory.take_changes().into_iter().map(|told| ImportMemory {
            session_uid: derive_session_uid(self.namespace, HarnessKind::Otlp, &told.session_id),
            key: told.key,
            place: i64::try_from(told.place).unwrap_or(i64::MAX),
            value: told.value,
        });
        let changes: Vec<_> = changes.collect();
        if events.is_empty() && changes.is_empty() {
            return Ok(0);
        }
        sessions.retain(|s| events.iter().any(|e| e.session_uid == s.session_uid));
        let mut batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: self.client_id.to_string(),
            host_label: self.host_label.to_string(),
            redaction_proof: RedactionProof {
                checked: false,
                redactor_version: REDACTOR_VERSION.to_string(),
                ruleset_sha256: self.redactor.ruleset_sha256().to_string(),
                counts: BTreeMap::new(),
            },
            sessions,
            events,
        };
        self.redactor.scrub_batch(&mut batch, false)?;
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        Ok(queue.add_import(batch, &changes, self.origin, self.server)?)
    }
}

impl ImportReport {
    pub fn print(&self) {
        let _ = writeln!(
            std::io::stdout(),
            "Queued {} new event(s) from {} session(s) in {} upload(s).",
            self.events,
            self.sessions,
            self.chunks
        );
        if self.stored_before > 0 {
            eprintln!(
                "{} more were imported before; the archive keeps them once",
                self.stored_before
            );
        }
        if self.repeated > 0 {
            eprintln!(
                "{} message(s) in the telemetry repeat earlier ones and were left out",
                self.repeated
            );
        }
        for skipped in self.skipped.iter().take(SKIPPED_LINES_SHOWN) {
            eprintln!("line {}: {}, skipped", skipped.line, skipped.reason);
        }
        if self.skipped.len() > SKIPPED_LINES_SHOWN {
            eprintln!(
                "and {} more line(s) skipped",
                self.skipped.len() - SKIPPED_LINES_SHOWN
            );
        }
        if self.held_back > 0 {
            eprintln!(
                "{} message(s) held back: their session's `repo_slug` is missing or not on your allowlist (`tapekeep init --allow-repo`); `--all-repos` imports them too",
                self.held_back
            );
        }
        if self.in_logs > 0 {
            eprintln!(
                "{} message(s) left out: `tapekeep watch` reads the same sessions from their log files",
                self.in_logs
            );
        }
        if self.not_messages > 0 {
            eprintln!(
                "{} telemetry record(s) left out: no prompt, reply, tool call or token count in them",
                self.not_messages
            );
        }
        if self.untimed > 0 {
            eprintln!(
                "{} message(s) have no `timestamp` that can be read; they got the time of the message before, or of this import. Without an `id` too, they are stored again if you import them again",
                self.untimed
            );
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let skipped = self.skipped.iter().take(SKIPPED_LINES_IN_JSON);
        serde_json::json!({
            "queued_events": self.events,
            "sessions": self.sessions,
            "queued_uploads": self.chunks,
            "imported_before": self.stored_before,
            "repeated": self.repeated,
            "held_back": self.held_back,
            "in_logs": self.in_logs,
            "not_messages": self.not_messages,
            "without_time": self.untimed,
            "skipped": self.skipped.len(),
            "skipped_lines": skipped
                .map(|s| serde_json::json!({ "line": s.line, "reason": s.reason }))
                .collect::<Vec<_>>(),
        })
    }

    pub fn fail_if_incomplete(&self) -> Result<()> {
        if !self.skipped.is_empty() {
            let message = format!(
                "{} line(s) were not imported. Fix them and import the file again; lines with a time or an id are not stored twice",
                self.skipped.len()
            );
            return Err(CliError::new(E_INVALID_INPUT, message, ONE_PER_LINE).into());
        }
        if self.events == 0 && self.held_back > 0 {
            let message = format!(
                "nothing was imported: {} message(s) held back, because their session's `repo_slug` is missing or not on your repo allowlist",
                self.held_back
            );
            return Err(CliError::new(E_INVALID_INPUT, message, HOW_TO_ALLOW).into());
        }
        Ok(())
    }
}
