use std::collections::{BTreeMap, HashSet, btree_map::Entry};
use std::path::Path;

use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::{
    EventKind, EventRecord, HarnessKind, SessionLink, SessionUpsert, ToolCallRecord, ToolStatus,
    UsageRecord, blake3_hex, derive_error_fingerprint, derive_event_uid, derive_session_uid,
    token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::database::open_database;
use crate::parsers::{compact_preview, exit_code, extract_file_touches, truncate_chars};
use crate::safe_fs::{open_regular_path, resolve_repo_context};
use crate::undated::is_well_before;
use crate::{DiscoveredSource, HarnessError, PollOutput, SQLITE_MICRO_BATCH_LIMIT};

// why: the server refuses a batch over 10 MiB, and a batch holds the text and the raw JSON
pub(crate) const MAX_SOURCE_BYTES_PER_READ: usize = 3 * 1024 * 1024;
pub(crate) const MAX_RAW_EVENT_BYTES: usize = 1024 * 1024;
const MAX_RAW_STRING_BYTES: usize = 64 * 1024;
const REMEMBERED_ROWS: usize = 64;
const ABANDONED_AFTER_MS: i64 = 24 * 60 * 60 * 1000;
// why: 1.x writes a prompt's parts one by one, just after the message row
const PROMPT_SETTLES_AFTER_MS: i64 = 5_000;
const TITLE_SETTLES_AFTER_MS: i64 = 30_000;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct ReadState {
    table: String,
    // why: SQLite reuses the row numbers of deleted rows, so the id must match too
    recent: Vec<(i64, String)>,
    // why: the archive keeps the first copy of an event, so a reply still being written has to wait
    unfinished: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Layout {
    V1,
    V2,
}

impl Layout {
    fn message_table(self) -> &'static str {
        match self {
            Self::V1 => "message",
            Self::V2 => "session_message",
        }
    }

    fn session_table(self) -> &'static str {
        match self {
            Self::V1 => "session",
            Self::V2 => "session_v2",
        }
    }
}

struct Message {
    rowid: i64,
    id: String,
    session_id: String,
    kind: String,
    created_ms: i64,
    touched_ms: i64,
    data: Value,
    parts: Vec<Value>,
    bytes: usize,
}

struct SessionRow {
    title: Option<String>,
    directory: Option<String>,
    parent_id: Option<String>,
    forked_from: Option<String>,
    created_ms: i64,
}

pub(crate) fn poll_opencode_db(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
    harness: HarnessKind,
) -> Result<PollOutput, HarnessError> {
    let (_, ident) = open_regular_path(&source.path, u64::MAX)?;
    let conn = open_database(&source.path, &ident)?;
    conn.execute_batch("BEGIN;")?;

    let tables: HashSet<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let layout = if tables.contains("session_v2") && tables.contains("session_message") {
        Layout::V2
    } else if tables.contains("message") {
        Layout::V1
    } else {
        return Ok(PollOutput::default());
    };
    let has_parts = match layout {
        Layout::V1 => tables.contains("part"),
        // why: 2.x releases before November 2026 kept all content in the message row
        Layout::V2 => tables.contains("session_part"),
    };

    let before: ReadState = prev
        .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
        .filter(|s: &ReadState| s.table == layout.message_table())
        .unwrap_or_default();
    let now_ms = Utc::now().timestamp_millis();
    let mut state = ReadState {
        table: layout.message_table().into(),
        ..ReadState::default()
    };
    let mut bytes = 0;
    let mut ready = Vec::new();

    for id in &before.unfinished {
        if bytes >= MAX_SOURCE_BYTES_PER_READ {
            state.unfinished.push(id.clone());
            continue;
        }
        let Some(msg) = read_message(&conn, layout, has_parts, "m.id = ?1", id)? else {
            continue;
        };
        if is_finished(&conn, layout, &msg, now_ms)? {
            bytes += msg.bytes;
            ready.push(msg);
        } else {
            state.unfinished.push(id.clone());
        }
    }

    state.recent = still_present(&conn, layout, before.recent.clone())?;
    let mut cursor = state.recent.last().map_or(0, |(rowid, _)| *rowid);
    let mut has_more = true;
    for _ in 0..SQLITE_MICRO_BATCH_LIMIT {
        if bytes >= MAX_SOURCE_BYTES_PER_READ {
            break;
        }
        let Some(msg) = read_message(&conn, layout, has_parts, "m.rowid > ?1", cursor)? else {
            has_more = false;
            break;
        };
        cursor = msg.rowid;
        state.recent.push((msg.rowid, msg.id.clone()));
        if is_finished(&conn, layout, &msg, now_ms)? {
            bytes += msg.bytes;
            ready.push(msg);
        } else if !state.unfinished.contains(&msg.id) {
            state.unfinished.push(msg.id);
        }
    }
    let forget = state.recent.len().saturating_sub(REMEMBERED_ROWS);
    state.recent.drain(..forget);

    let mut sessions = BTreeMap::new();
    let mut events = Vec::new();
    let mut undated = HashSet::new();
    for msg in &ready {
        let ses = match sessions.entry(msg.session_id.clone()) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let row = read_session(&conn, layout, &msg.session_id)?;
                new.insert(session_upsert(namespace, harness, msg, row))
            }
        };
        if let Some(model) = message_model(&msg.data) {
            ses.primary_model = Some(model);
        }
        let mut found = message_events(namespace, ses, layout, msg);
        // why: 1.x keeps the summary of a compaction as an ordinary reply
        if msg.data["summary"] == true || msg.data["mode"] == "compaction" {
            undated.extend(found.iter().map(|e| e.event_uid.clone()));
        }
        // why: a fork copies the older chat's messages with their old times, and those tokens count there
        if at(msg.created_ms) < ses.started_at {
            found.retain(|e| e.event_kind != EventKind::Usage);
            found.iter_mut().for_each(|e| e.usage = None);
        }
        events.extend(found);
    }
    sessions.retain(|_, ses| events.iter().any(|e| e.session_uid == ses.session_uid));
    for (id, ses) in &sessions {
        if first_message(&conn, layout, id)?
            .is_some_and(|ms| is_well_before(at(ms), ses.started_at))
        {
            undated.insert(ses.session_uid.clone());
        }
    }

    let waiting = state.unfinished.len();
    if events.is_empty() && state == before {
        return Ok(PollOutput {
            waiting,
            ..PollOutput::default()
        });
    }
    Ok(PollOutput {
        sessions: sessions.into_values().collect(),
        events,
        next_checkpoint: Some(SourceCheckpoint {
            source_id: source.source_id.clone(),
            harness: harness.as_str().into(),
            path: source.path.display().to_string(),
            dev_id: ident.dev_id,
            inode: ident.inode,
            header_blake3: String::new(),
            byte_offset: 0,
            line_num: 0,
            last_rowid: cursor,
            last_updated_ts: 0,
            snapshot_hash: serde_json::to_string(&state).unwrap_or_default(),
            mtime_ns: ident.mtime_ns,
            size_bytes: ident.size_bytes,
        }),
        more: has_more,
        waiting,
        undated,
        ..PollOutput::default()
    }
    .mark_retelling())
}

// why: a fork gets the old messages with their old times, but a later read only sees the new ones
fn first_message(conn: &Connection, layout: Layout, id: &str) -> Result<Option<i64>, HarnessError> {
    let table = layout.message_table();
    let sql = format!("SELECT MIN(time_created) FROM {table} WHERE session_id = ?1");
    Ok(conn.prepare_cached(&sql)?.query_row([id], |r| r.get(0))?)
}

fn still_present(
    conn: &Connection,
    layout: Layout,
    mut recent: Vec<(i64, String)>,
) -> Result<Vec<(i64, String)>, HarnessError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id FROM {} WHERE rowid = ?1",
        layout.message_table()
    ))?;
    while let Some((rowid, id)) = recent.last() {
        let found: Option<String> = stmt.query_row([rowid], |r| r.get(0)).optional()?;
        if found.as_ref() == Some(id) {
            break;
        }
        recent.pop();
    }
    Ok(recent)
}

fn read_message(
    conn: &Connection,
    layout: Layout,
    has_parts: bool,
    filter: &str,
    key: impl rusqlite::ToSql,
) -> Result<Option<Message>, HarnessError> {
    let table = layout.message_table();
    let kind = match layout {
        Layout::V1 => "json_extract(m.data, '$.role')",
        Layout::V2 => "m.type",
    };
    let row = conn
        .prepare_cached(&format!(
            "SELECT m.rowid, m.id, m.session_id, {kind}, m.time_created, m.time_updated,
                    CAST(m.data AS TEXT)
             FROM {table} m WHERE {filter} ORDER BY m.rowid LIMIT 1"
        ))?
        .query_row([key], |r| {
            let raw: String = r.get(6)?;
            Ok(Message {
                rowid: r.get(0)?,
                id: r.get(1)?,
                session_id: r.get(2)?,
                kind: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                created_ms: r.get(4)?,
                touched_ms: r.get(5)?,
                bytes: raw.len(),
                data: serde_json::from_str(&raw).unwrap_or(Value::Null),
                parts: Vec::new(),
            })
        })
        .optional()?;
    let Some(mut msg) = row else {
        return Ok(None);
    };
    if has_parts {
        let sql = match layout {
            Layout::V1 => {
                "SELECT CAST(data AS TEXT), time_updated FROM part WHERE message_id = ?1 ORDER BY id"
            }
            Layout::V2 => {
                "SELECT CAST(data AS TEXT), time_updated FROM session_part WHERE message_id = ?1 ORDER BY ordinal"
            }
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query([&msg.id])?;
        while let Some(r) = rows.next()? {
            let raw: String = r.get(0)?;
            msg.bytes += raw.len();
            msg.touched_ms = msg.touched_ms.max(r.get(1)?);
            msg.parts
                .push(serde_json::from_str(&raw).unwrap_or(Value::Null));
        }
    }
    if let Some(inline) = msg.data.get_mut("content").and_then(Value::as_array_mut) {
        msg.parts.append(inline);
    }
    Ok(Some(msg))
}

fn is_finished(
    conn: &Connection,
    layout: Layout,
    msg: &Message,
    now_ms: i64,
) -> Result<bool, HarnessError> {
    let idle_ms = now_ms.saturating_sub(msg.touched_ms);
    if idle_ms > ABANDONED_AFTER_MS {
        return Ok(true);
    }
    if awaits_title(conn, layout, msg, now_ms)? {
        return Ok(false);
    }
    Ok(match msg.kind.as_str() {
        "assistant" => {
            !msg.data["time"]["completed"].is_null() || has_newer_reply(conn, layout, msg)?
        }
        "shell" | "compaction" => msg.data["status"] != "running",
        "user" if layout == Layout::V1 => {
            !msg.parts.is_empty() && idle_ms >= PROMPT_SETTLES_AFTER_MS
        }
        _ => true,
    })
}

// why: an interrupted reply never gets a completion time
// why: the archive keeps the first title, and OpenCode makes one while it answers the first prompt
fn awaits_title(
    conn: &Connection,
    layout: Layout,
    msg: &Message,
    now_ms: i64,
) -> Result<bool, HarnessError> {
    let is_new = |created_ms: i64| (0..TITLE_SETTLES_AFTER_MS).contains(&(now_ms - created_ms));
    if !is_new(msg.created_ms) {
        return Ok(false);
    }
    let Some(session) = read_session(conn, layout, &msg.session_id)? else {
        return Ok(false);
    };
    if !is_new(session.created_ms) {
        return Ok(false);
    }
    let Some(title) = session.title.filter(|t| !is_placeholder(t)) else {
        return Ok(true);
    };
    if layout == Layout::V1 {
        return Ok(false);
    }
    // why: 2.x shows the first prompt as the title until it has a better one
    let first_prompt: Option<String> = conn
        .prepare_cached(
            "SELECT CAST(data AS TEXT) FROM session_message
             WHERE session_id = ?1 AND type = 'user' ORDER BY rowid LIMIT 1",
        )?
        .query_row([&msg.session_id], |r| r.get(0))
        .optional()?;
    let first_prompt: Value = first_prompt
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let start = words(title.trim_end_matches(['.', '…']));
    Ok(first_prompt["text"]
        .as_str()
        .is_some_and(|text| words(text).starts_with(&start)))
}

fn is_placeholder(title: &str) -> bool {
    title.trim().is_empty()
        || title.starts_with("New session - ")
        || title.starts_with("Child session - ")
}

fn has_newer_reply(conn: &Connection, layout: Layout, msg: &Message) -> Result<bool, HarnessError> {
    let sql = match layout {
        Layout::V1 => {
            "SELECT EXISTS(SELECT 1 FROM message WHERE session_id = ?1 AND rowid > ?2
             AND json_extract(data, '$.role') = 'assistant')"
        }
        Layout::V2 => {
            "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1 AND rowid > ?2
             AND type = 'assistant')"
        }
    };
    Ok(
        conn.query_row(sql, rusqlite::params![msg.session_id, msg.rowid], |r| {
            r.get(0)
        })?,
    )
}

fn read_session(
    conn: &Connection,
    layout: Layout,
    id: &str,
) -> Result<Option<SessionRow>, HarnessError> {
    let table = layout.session_table();
    let has_forks: bool = conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'fork_session_id')",
        )?
        .query_row([table], |r| r.get(0))?;
    let forked_from = if has_forks { "fork_session_id" } else { "NULL" };
    Ok(conn
        .prepare_cached(&format!(
            "SELECT title, directory, parent_id, time_created, {forked_from} FROM {table}
             WHERE id = ?1"
        ))?
        .query_row([id], |r| {
            Ok(SessionRow {
                title: r.get(0)?,
                directory: r.get(1)?,
                parent_id: r.get(2)?,
                created_ms: r.get(3)?,
                forked_from: r.get(4)?,
            })
        })
        .optional()?)
}

fn session_upsert(
    namespace: &str,
    harness: HarnessKind,
    msg: &Message,
    row: Option<SessionRow>,
) -> SessionUpsert {
    let row = row.unwrap_or(SessionRow {
        title: None,
        directory: None,
        parent_id: None,
        forked_from: None,
        created_ms: msg.created_ms,
    });
    let directory = row.directory.filter(|d| !d.is_empty());
    let parent = row
        .parent_id
        .map(|id| (id, SessionLink::SubAgent))
        .or_else(|| Some((row.forked_from?, SessionLink::Fork)));
    SessionUpsert {
        session_uid: derive_session_uid(namespace, harness, &msg.session_id),
        harness,
        external_session_id: msg.session_id.clone(),
        parent_link: parent.as_ref().map(|(_, link)| *link),
        parent_call_id: None,
        parent_session_uid: parent.map(|(id, _)| derive_session_uid(namespace, harness, &id)),
        title: row.title.filter(|t| !is_placeholder(t)),
        repo_slug: directory
            .as_deref()
            .and_then(|d| resolve_repo_context(Path::new(d)))
            .and_then(|r| r.repo_slug),
        git_branch: None,
        cwd_hash: directory.map(|d| blake3_hex(d.as_bytes())[..16].to_string()),
        primary_model: None,
        visibility: None,
        title_from_tool: false,
        started_at: at(row.created_ms),
    }
}

fn at(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
}

fn message_model(data: &Value) -> Option<String> {
    data["modelID"]
        .as_str()
        .or_else(|| data["model"]["id"].as_str())
        .or_else(|| data["model"]["modelID"].as_str())
        .map(str::to_string)
}

fn message_usage(data: &Value, dedup_key: String) -> Option<UsageRecord> {
    let tokens = data.get("tokens")?;
    let count = |v: &Value| token_count(v.as_i64());
    let usage = UsageRecord {
        dedup_key,
        input_tokens: count(&tokens["input"]),
        output_tokens: count(&tokens["output"]),
        cache_read_tokens: count(&tokens["cache"]["read"]),
        cache_write_tokens: count(&tokens["cache"]["write"]),
        reasoning_tokens: count(&tokens["reasoning"]),
    };
    let total = usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        + usage.reasoning_tokens;
    (total > 0).then_some(usage)
}

struct EventBuilder<'a> {
    namespace: &'a str,
    harness: HarnessKind,
    session_uid: String,
    slug: &'a str,
    msg: &'a Message,
    // why: milliseconds since the session began, because the 2.x import renumbers every row
    first_seq: i64,
    model: Option<String>,
    events: Vec<EventRecord>,
}

impl EventBuilder<'_> {
    fn push(
        &mut self,
        key: &str,
        kind: EventKind,
        role: &str,
        ms: i64,
        text: String,
        raw: Value,
    ) -> &mut EventRecord {
        let position = self.events.len();
        self.events.push(EventRecord {
            // why: the 2.x import keeps the message ids, so this key stays the same after an upgrade
            event_uid: derive_event_uid(
                &self.session_uid,
                &format!("{}:{}{key}", self.slug, self.msg.id),
            ),
            session_uid: self.session_uid.clone(),
            seq_num: self.first_seq.saturating_add(position as i64),
            parent_event_uid: None,
            event_kind: kind,
            role: Some(role.into()),
            model: self.model.clone(),
            occurred_at: at(ms),
            text_body: text,
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: bounded_json(raw),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
        &mut self.events[position]
    }

    fn push_tool(&mut self, key: &str, tool: ToolRun, raw: Value) {
        let started = tool.started.as_ref();
        let started = started.map(|id| derive_session_uid(self.namespace, self.harness, id));
        let record = |status| ToolCallRecord {
            started_session_uid: started.clone(),
            call_id: tool.call_id.clone(),
            tool_name: tool.name.clone(),
            status,
            exit_code: None,
            duration_ms: None,
            error_fingerprint: None,
            error_summary: None,
        };
        let text = format!("{}({})", tool.name, compact_preview(&tool.input, 512));
        let raw_id = json!({"message_id": self.msg.id, "result_of": tool.call_id});
        let call = self.push(
            key,
            EventKind::ToolCall,
            "assistant",
            tool.start_ms,
            text,
            raw,
        );
        extract_file_touches(&tool.name, &tool.input, &mut call.files_touched);
        call.tool_call = Some(record(match tool.outcome {
            Outcome::Unfinished => ToolStatus::Unknown,
            _ => ToolStatus::Ok,
        }));
        let (kind, status) = match tool.outcome {
            Outcome::Unfinished => return,
            Outcome::Ok => (EventKind::ToolResult, ToolStatus::Ok),
            Outcome::Failed => (EventKind::Error, ToolStatus::Error),
        };
        let mut result = record(status);
        result.exit_code = tool.exit_code;
        result.duration_ms = Some(tool.end_ms.saturating_sub(tool.start_ms).max(0));
        if status == ToolStatus::Error {
            let summary = truncate_chars(&tool.output, 400);
            result.error_fingerprint = Some(derive_error_fingerprint(&tool.name, &summary));
            result.error_summary = Some(summary);
        }
        self.push(
            &format!("{key}:result"),
            kind,
            "tool",
            tool.end_ms,
            tool.output,
            raw_id,
        )
        .tool_call = Some(result);
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Ok,
    Failed,
    Unfinished,
}

struct ToolRun {
    call_id: Option<String>,
    name: String,
    input: Value,
    output: String,
    outcome: Outcome,
    exit_code: Option<i32>,
    started: Option<String>,
    start_ms: i64,
    end_ms: i64,
}

fn tool_run(part: &Value, created_ms: i64) -> ToolRun {
    let state = &part["state"];
    let exit_code = exit_code(&state["metadata"]["exit"]);
    let outcome = match state["status"].as_str() {
        // why: a command that ran and failed is "completed" too
        Some("completed") if exit_code.is_some_and(|c| c != 0) => Outcome::Failed,
        Some("completed") => Outcome::Ok,
        Some("error") => Outcome::Failed,
        _ => Outcome::Unfinished,
    };
    let mut output: Vec<&str> = Vec::new();
    output.extend(
        state["error"]
            .as_str()
            .or_else(|| state["error"]["message"].as_str()),
    );
    output.extend(state["output"].as_str());
    output.extend(
        state["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["text"].as_str()),
    );
    // why: 1.x keeps the times in the state, 2.x beside it
    let start_ms = state["time"]["start"]
        .as_i64()
        .or_else(|| part["time"]["ran"].as_i64())
        .or_else(|| part["time"]["created"].as_i64())
        .unwrap_or(created_ms);
    let name = part["tool"]
        .as_str()
        .or_else(|| part["name"].as_str())
        .unwrap_or("unknown");
    // why: 1.x writes sessionId, 2.x sessionID
    let metadata = &state["metadata"];
    let started = ["sessionId", "sessionID"]
        .iter()
        .find_map(|key| metadata[key].as_str())
        .filter(|id| matches!(name, "task" | "subagent") && !id.is_empty());
    ToolRun {
        call_id: part["callID"]
            .as_str()
            .or_else(|| part["id"].as_str())
            .map(str::to_string),
        name: name.to_string(),
        started: started.map(str::to_string),
        input: state["input"].clone(),
        output: output.join("\n"),
        outcome,
        exit_code,
        start_ms,
        end_ms: state["time"]["end"]
            .as_i64()
            .or_else(|| part["time"]["completed"].as_i64())
            .unwrap_or(start_ms),
    }
}

fn message_events(
    namespace: &str,
    ses: &SessionUpsert,
    layout: Layout,
    msg: &Message,
) -> Vec<EventRecord> {
    let slug = ses.harness.as_str();
    let mut out = EventBuilder {
        namespace,
        harness: ses.harness,
        session_uid: ses.session_uid.clone(),
        slug,
        msg,
        first_seq: msg
            .created_ms
            .saturating_sub(ses.started_at.timestamp_millis()),
        model: message_model(&msg.data),
        events: Vec::new(),
    };
    let created = msg.created_ms;
    let whole = || json!({"id": msg.id, "message": msg.data, "parts": msg.parts});
    let text = msg.data["text"].as_str().unwrap_or("").to_string();
    match msg.kind.as_str() {
        "user" => {
            let (kind, body) = match layout {
                Layout::V1 => prompt_v1(&msg.parts),
                Layout::V2 => (
                    EventKind::UserMsg,
                    with_attachments(text, msg.data["files"].as_array(), "name"),
                ),
            };
            if !body.is_empty() {
                let role = if kind == EventKind::UserMsg {
                    "user"
                } else {
                    "system"
                };
                out.push("", kind, role, created, body, whole());
            }
        }
        "assistant" => {
            assistant_events(&mut out);
        }
        "shell" => {
            let failed = msg.data["exit"].as_i64().is_some_and(|c| c != 0);
            let output = &msg.data["output"];
            let tool = ToolRun {
                call_id: msg.data["shellID"].as_str().map(str::to_string),
                name: "shell".into(),
                started: None,
                input: json!({"command": msg.data["command"]}),
                output: output
                    .as_str()
                    .or_else(|| output["output"].as_str())
                    .or_else(|| output["text"].as_str())
                    .unwrap_or("")
                    .to_string(),
                outcome: match (msg.data["status"] == "running", failed) {
                    (true, _) => Outcome::Unfinished,
                    (_, true) => Outcome::Failed,
                    _ => Outcome::Ok,
                },
                exit_code: exit_code(&msg.data["exit"]),
                start_ms: created,
                end_ms: msg.data["time"]["completed"].as_i64().unwrap_or(created),
            };
            out.push_tool("", tool, whole());
        }
        "compaction" => {
            let summary = msg.data["summary"].as_str().unwrap_or("").to_string();
            let usage = message_usage(&msg.data, format!("{slug}:{}", msg.id));
            if !summary.is_empty() || usage.is_some() {
                out.push("", EventKind::Meta, "system", created, summary, whole())
                    .usage = usage;
            }
        }
        "synthetic" | "system" | "skill" if !text.is_empty() => {
            out.push("", EventKind::Meta, "system", created, text, whole());
        }
        _ => {}
    }
    out.events
}

fn assistant_events(out: &mut EventBuilder<'_>) {
    let msg = out.msg;
    let created = msg.created_ms;
    // why: the 2.x import keeps only these three kinds, so the position must count only them
    let content = msg
        .parts
        .iter()
        .filter(|p| matches!(p["type"].as_str(), Some("text" | "reasoning" | "tool")));
    for (i, part) in content.enumerate() {
        let key = format!(":{i}");
        let raw = json!({"message_id": msg.id, "part": part});
        let start = part["time"]["start"]
            .as_i64()
            .or_else(|| part["time"]["created"].as_i64())
            .unwrap_or(created);
        let kind = match part["type"].as_str() {
            Some("tool") => {
                out.push_tool(&key, tool_run(part, created), raw);
                continue;
            }
            Some("reasoning") => EventKind::Thinking,
            _ => EventKind::AssistantMsg,
        };
        let text = part["text"].as_str().unwrap_or("");
        if !text.trim().is_empty() {
            out.push(&key, kind, "assistant", start, text.to_string(), raw);
        }
    }

    let envelope = json!({"id": msg.id, "message": msg.data});
    let error = &msg.data["error"];
    if error.is_object() {
        let text = error["data"]["message"]
            .as_str()
            .or_else(|| error["message"].as_str())
            .or_else(|| error["name"].as_str())
            .unwrap_or("error")
            .to_string();
        let ms = msg.data["time"]["completed"].as_i64().unwrap_or(created);
        out.push(
            ":error",
            EventKind::Error,
            "assistant",
            ms,
            text,
            envelope.clone(),
        );
    }
    if let Some(usage) = message_usage(&msg.data, format!("{}:{}", out.slug, msg.id)) {
        if out.events.is_empty() {
            out.push(
                ":usage",
                EventKind::Usage,
                "assistant",
                created,
                String::new(),
                envelope,
            );
        }
        out.events[0].usage = Some(usage);
    }
}

fn prompt_v1(parts: &[Value]) -> (EventKind, String) {
    let texts = |synthetic: bool| {
        parts
            .iter()
            .filter(|p| p["type"] == "text" && p["ignored"] != true)
            .filter(|p| (p["synthetic"] == true) == synthetic)
            .filter_map(|p| p["text"].as_str())
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let files: Vec<Value> = parts
        .iter()
        .filter(|p| p["type"] == "file")
        .cloned()
        .collect();
    let typed = with_attachments(texts(false), Some(&files), "filename");
    if !typed.is_empty() {
        return (EventKind::UserMsg, typed);
    }
    let subtask = parts
        .iter()
        .find(|p| p["type"] == "subtask")
        .and_then(|p| p["prompt"].as_str());
    match subtask {
        Some(prompt) => (EventKind::UserMsg, prompt.to_string()),
        None => (EventKind::Meta, texts(true)),
    }
}

fn with_attachments(text: String, files: Option<&Vec<Value>>, name_field: &str) -> String {
    let names = files.into_iter().flatten().map(|f| {
        let name = f[name_field].as_str().or_else(|| f["mime"].as_str());
        format!("[attached: {}]", name.unwrap_or("file"))
    });
    std::iter::once(text)
        .filter(|t| !t.trim().is_empty())
        .chain(names)
        .collect::<Vec<_>>()
        .join("\n")
}

// why: pasted images sit inside the JSON, and one event over 4 MiB stops the whole upload
pub(crate) fn bounded_json(mut raw: Value) -> String {
    let text = raw.to_string();
    if text.len() <= MAX_RAW_EVENT_BYTES {
        return text;
    }
    shorten_strings(&mut raw);
    let text = raw.to_string();
    if text.len() <= MAX_RAW_EVENT_BYTES {
        return text;
    }
    json!({"left_out_bytes": text.len()}).to_string()
}

fn shorten_strings(v: &mut Value) {
    match v {
        Value::String(s) if s.len() > MAX_RAW_STRING_BYTES => {
            *s = format!("[{} bytes left out by Tapekeep]", s.len());
        }
        Value::Array(items) => items.iter_mut().for_each(shorten_strings),
        Value::Object(fields) => fields.values_mut().for_each(shorten_strings),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdapterTier;
    use std::path::PathBuf;

    const T0: i64 = 1_766_311_200_000;

    // why: these tables must match OpenCode's packages/core/src/session/sql.ts (v1.19.6, v2.6.6)
    const V1: &str = "
        CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT, directory TEXT NOT NULL, title TEXT NOT NULL, version TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
        CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
        CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);";
    const V2: &str = "
        CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT, directory TEXT NOT NULL, title TEXT, version TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
        CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal));";

    struct Db {
        dir: tempfile::TempDir,
        conn: Connection,
    }

    impl Db {
        fn new(schema: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("work");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::write(
                repo.join(".git/config"),
                "[remote \"origin\"]\n\turl = git@github.com:acme/alpha.git\n",
            )
            .unwrap();
            let conn = Connection::open(dir.path().join("opencode.db")).unwrap();
            conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
            conn.execute_batch(schema).unwrap();
            Self { dir, conn }
        }

        fn session(&self, table: &str) {
            let directory = self.dir.path().join("work").display().to_string();
            self.conn
                .execute(
                    &format!("INSERT INTO {table} VALUES ('ses_1','p',NULL,'s',?1,'Fix parser','1',?2,?2)"),
                    rusqlite::params![directory, T0],
                )
                .unwrap();
        }

        fn message(&self, id: &str, ms: i64, data: &Value) {
            self.conn
                .execute(
                    "INSERT INTO message VALUES (?1,'ses_1',?2,?2,?3)
                     ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                    rusqlite::params![id, ms, data.to_string()],
                )
                .unwrap();
        }

        fn part(&self, id: &str, message: &str, ms: i64, data: &Value) {
            self.conn
                .execute(
                    "INSERT INTO part VALUES (?1,?2,'ses_1',?3,?3,?4)
                     ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                    rusqlite::params![id, message, ms, data.to_string()],
                )
                .unwrap();
        }

        fn poll(&self, prev: &mut Option<SourceCheckpoint>) -> PollOutput {
            let path: PathBuf = self.dir.path().join("opencode.db");
            let source = DiscoveredSource {
                source_id: "opencode:test".into(),
                harness: HarnessKind::OpenCode,
                tier: AdapterTier::Tier1Verified,
                path,
                size_bytes: 0,
                note: String::new(),
                repo_slug: None,
            };
            let mut out =
                poll_opencode_db("team", &source, prev.as_ref(), HarnessKind::OpenCode).unwrap();
            assert!(!out.more || out.next_checkpoint.as_ref() != prev.as_ref());
            if let Some(cp) = out.next_checkpoint.take() {
                *prev = Some(cp);
            }
            out
        }

        fn prompt(&self, id: &str, ms: i64, text: &str) {
            self.message(id, ms, &json!({"role": "user", "time": {"created": ms}, "agent": "build", "model": {"providerID": "p", "modelID": "m-1"}}));
            self.part(
                &format!("prt_{id}"),
                id,
                ms,
                &json!({"type": "text", "text": text}),
            );
        }
    }

    fn reply_v1(ms: i64, completed: Option<i64>) -> Value {
        json!({"role": "assistant", "parentID": "msg_1", "modelID": "m-1", "providerID": "p", "mode": "build", "agent": "build",
            "path": {"cwd": "/x", "root": "/x"}, "cost": 0,
            "tokens": {"input": 100, "output": 20, "reasoning": 5, "cache": {"read": 10, "write": 3}},
            "time": {"created": ms, "completed": completed}})
    }

    fn tool_v1(status: &str) -> Value {
        json!({"type": "tool", "callID": "call_1", "tool": "edit", "state": {"status": status, "input": {"filePath": "src/parser.rs"},
            "output": "ok", "title": "edit", "metadata": {}, "time": {"start": T0 + 3000, "end": T0 + 4000}}})
    }

    fn texts(out: &PollOutput) -> Vec<&str> {
        out.events.iter().map(|e| e.text_body.as_str()).collect()
    }

    #[test]
    fn a_fork_keeps_the_copied_messages_but_not_their_tokens() {
        let db = Db::new(V1);
        db.session("session");
        db.prompt("msg_1", T0 + 1000, "Fix it");
        db.message("msg_2", T0 + 2000, &reply_v1(T0 + 2000, Some(T0 + 2500)));
        db.conn
            .execute_batch(&format!(
                "INSERT INTO session SELECT 'ses_2', project_id, NULL, slug, directory, 'Fix parser (fork #1)', version, {T0} + 9000, {T0} + 9000 FROM session;
                 INSERT INTO message SELECT 'copy_' || id, 'ses_2', time_created, time_updated, data FROM message;
                 INSERT INTO part SELECT 'copy_' || id, 'copy_' || message_id, 'ses_2', time_created, time_updated, data FROM part;"
            ))
            .unwrap();
        db.message(
            "msg_9",
            T0 + 10_000,
            &reply_v1(T0 + 10_000, Some(T0 + 11_000)),
        );
        db.conn
            .execute(
                "UPDATE message SET session_id = 'ses_2' WHERE id = 'msg_9'",
                [],
            )
            .unwrap();
        let out = db.poll(&mut None);
        let of = |id: &str| {
            let ses = out.sessions.iter().find(|s| s.external_session_id == id);
            let uid = &ses.unwrap().session_uid;
            let events = out.events.iter().filter(|e| &e.session_uid == uid);
            events
                .map(|e| (e.event_kind, e.usage.as_ref().map(|u| u.input_tokens)))
                .collect::<Vec<_>>()
        };
        let (prompt, reply) = ((EventKind::UserMsg, None), (EventKind::Usage, Some(100)));
        assert_eq!(of("ses_1"), [prompt, reply]);
        assert_eq!(of("ses_2"), [prompt, reply]);
        assert_eq!(out.events[3].occurred_at, at(T0 + 10_000));
    }

    #[test]
    fn v1_reads_text_tools_tokens_times_and_repo_from_the_part_table() {
        let db = Db::new(V1);
        db.session("session");
        db.prompt("msg_1", T0 + 1000, "Fix src/parser.rs");
        db.part(
            "prt_msg_1b",
            "msg_1",
            T0 + 1000,
            &json!({"type": "text", "synthetic": true, "text": "file dump"}),
        );
        db.message("msg_2", T0 + 2000, &reply_v1(T0 + 2000, Some(T0 + 5000)));
        db.part("prt_2a", "msg_2", T0 + 2000, &json!({"type": "step-start"}));
        db.part(
            "prt_2b",
            "msg_2",
            T0 + 2000,
            &json!({"type": "reasoning", "text": "hmm", "time": {"start": T0 + 2000}}),
        );
        db.part("prt_2c", "msg_2", T0 + 3000, &tool_v1("completed"));
        db.part(
            "prt_2d",
            "msg_2",
            T0 + 4500,
            &json!({"type": "text", "text": "Fixed it", "time": {"start": T0 + 4500}}),
        );

        let mut cp = None;
        let out = db.poll(&mut cp);
        assert_eq!(
            texts(&out),
            [
                "Fix src/parser.rs",
                "hmm",
                "edit({\"filePath\":\"src/parser.rs\"})",
                "ok",
                "Fixed it"
            ]
        );
        let kinds: Vec<_> = out.events.iter().map(|e| e.event_kind).collect();
        assert_eq!(
            kinds,
            [
                EventKind::UserMsg,
                EventKind::Thinking,
                EventKind::ToolCall,
                EventKind::ToolResult,
                EventKind::AssistantMsg
            ]
        );
        assert_eq!(out.events[0].occurred_at, at(T0 + 1000));
        assert_eq!(out.events[4].occurred_at, at(T0 + 4500));
        assert!(out.events.windows(2).all(|w| w[0].seq_num < w[1].seq_num));
        assert_eq!(out.events[2].files_touched[0].path_rel, "src/parser.rs");
        let result = out.events[3].tool_call.as_ref().unwrap();
        assert_eq!(
            (result.call_id.as_deref(), result.duration_ms),
            (Some("call_1"), Some(1000))
        );
        let usage: Vec<_> = out.events.iter().filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!(usage.len(), 1);
        assert_eq!(
            (
                usage[0].input_tokens,
                usage[0].output_tokens,
                usage[0].cache_read_tokens,
                usage[0].cache_write_tokens,
                usage[0].reasoning_tokens
            ),
            (100, 20, 10, 3, 5)
        );
        let ses = &out.sessions[0];
        assert_eq!(ses.started_at, at(T0));
        assert_eq!(ses.title.as_deref(), Some("Fix parser"));
        assert_eq!(ses.primary_model.as_deref(), Some("m-1"));
        assert_eq!(ses.repo_slug.as_deref(), Some("github.com/acme/alpha"));
        assert!(db.poll(&mut cp).events.is_empty());
    }

    #[test]
    fn a_reply_is_saved_once_and_only_when_it_is_complete() {
        let db = Db::new(V1);
        let now = Utc::now().timestamp_millis() - 60_000;
        db.session("session");
        db.prompt("msg_1", now, "Go");
        db.message("msg_2", now, &reply_v1(now, None));
        db.part(
            "prt_2",
            "msg_2",
            now,
            &json!({"type": "text", "text": "Fix"}),
        );

        let mut cp = None;
        assert_eq!(texts(&db.poll(&mut cp)), ["Go"]);
        assert!(db.poll(&mut cp).events.is_empty());
        db.part(
            "prt_2",
            "msg_2",
            now,
            &json!({"type": "text", "text": "Fixed the parser"}),
        );
        assert!(db.poll(&mut cp).events.is_empty());
        db.message("msg_2", now, &reply_v1(now, Some(now + 900)));
        assert_eq!(texts(&db.poll(&mut cp)), ["Fixed the parser"]);
        assert!(db.poll(&mut cp).events.is_empty());
    }

    #[test]
    fn an_interrupted_reply_is_saved_when_a_newer_one_starts() {
        let db = Db::new(V1);
        let now = Utc::now().timestamp_millis() - 60_000;
        db.session("session");
        db.message("msg_1", now, &reply_v1(now, None));
        db.part(
            "prt_1",
            "msg_1",
            now,
            &json!({"type": "text", "text": "Half"}),
        );
        let mut cp = None;
        assert!(db.poll(&mut cp).events.is_empty());
        db.message("msg_2", now + 1, &reply_v1(now + 1, None));
        assert_eq!(texts(&db.poll(&mut cp)), ["Half"]);
    }

    #[test]
    fn a_prompt_typed_after_an_undo_is_not_missed() {
        let db = Db::new(V1);
        db.session("session");
        db.prompt("msg_1", T0, "one");
        db.prompt("msg_2", T0 + 1, "two");
        let mut cp = None;
        assert_eq!(texts(&db.poll(&mut cp)), ["one", "two"]);
        db.conn
            .execute("DELETE FROM message WHERE id = 'msg_2'", [])
            .unwrap();
        db.prompt("msg_3", T0 + 2, "three");
        assert_eq!(texts(&db.poll(&mut cp)), ["three"]);
    }

    #[test]
    fn a_long_history_arrives_over_several_reads() {
        let db = Db::new(V1);
        db.session("session");
        for i in 0..300 {
            db.prompt(&format!("msg_{i:04}"), T0 + i, "hi");
        }
        let mut cp = None;
        let reads: Vec<_> = (0..4).map(|_| db.poll(&mut cp)).collect();
        let found: Vec<_> = reads.iter().map(|o| (o.events.len(), o.more)).collect();
        assert_eq!(found, [(128, true), (128, true), (44, false), (0, false)]);
    }

    #[test]
    fn a_pasted_image_does_not_block_the_upload() {
        let db = Db::new(V1);
        db.session("session");
        db.prompt("msg_1", T0, "Look at this");
        let url = format!("data:image/png;base64,{}", "A".repeat(5 * 1024 * 1024));
        db.part(
            "prt_z",
            "msg_1",
            T0,
            &json!({"type": "file", "mime": "image/png", "filename": "shot.png", "url": url}),
        );
        let out = db.poll(&mut None);
        assert_eq!(texts(&out), ["Look at this\n[attached: shot.png]"]);
        assert!(out.events[0].raw_verbatim_json.len() < 10_000);
        assert!(out.events[0].raw_verbatim_json.contains("shot.png"));
    }

    #[test]
    fn upgrading_to_v2_gives_the_same_events_and_keeps_reading() {
        let db = Db::new(V1);
        db.session("session");
        db.prompt("msg_1", T0 + 1000, "Fix src/parser.rs");
        db.message("msg_2", T0 + 2000, &reply_v1(T0 + 2000, Some(T0 + 5000)));
        db.part("prt_2a", "msg_2", T0 + 2000, &json!({"type": "step-start"}));
        db.part("prt_2b", "msg_2", T0 + 3000, &tool_v1("completed"));
        db.part(
            "prt_2c",
            "msg_2",
            T0 + 4000,
            &json!({"type": "text", "text": "Fixed it"}),
        );
        let mut cp = None;
        let v1 = db.poll(&mut cp);

        db.conn.execute_batch(V2).unwrap();
        db.session("session_v2");
        let add = |id: &str, kind: &str, seq: i64, data: &Value| {
            db.conn
                .execute(
                    "INSERT INTO session_message VALUES (?1,'ses_1',?2,?3,?4,?4,?5)",
                    rusqlite::params![id, kind, seq, T0 + (seq + 1) * 1000, data.to_string()],
                )
                .unwrap();
        };
        let tool = json!({"type": "tool", "id": "call_1", "name": "edit",
            "state": {"status": "completed", "input": {"filePath": "src/parser.rs"}, "content": [{"type": "text", "text": "ok"}]},
            "time": {"created": T0 + 3000, "ran": T0 + 3000, "completed": T0 + 4000}});
        let reply = |content: &Value| {
            json!({"agent": "build", "model": {"id": "m-1", "providerID": "p"}, "content": content,
            "tokens": {"input": 100, "output": 20, "reasoning": 5, "cache": {"read": 10, "write": 3}},
            "time": {"created": T0 + 2000, "completed": T0 + 5000}})
        };
        add(
            "msg_1",
            "user",
            0,
            &json!({"text": "Fix src/parser.rs", "time": {"created": T0 + 1000}}),
        );
        add(
            "msg_2",
            "assistant",
            1,
            &reply(&json!([tool, {"type": "text", "text": "Fixed it"}])),
        );
        let v2 = db.poll(&mut cp);
        let uids = |o: &PollOutput| {
            o.events
                .iter()
                .map(|e| (e.event_uid.clone(), e.seq_num))
                .collect::<Vec<_>>()
        };
        assert_eq!(uids(&v1), uids(&v2));
        assert_eq!(texts(&v1), texts(&v2));

        // why: new 2.x replies keep their content in session_part, one row per piece
        add("msg_3", "assistant", 2, &reply(&json!([])));
        db.conn
            .execute(
                "INSERT INTO session_part VALUES ('msg_3','ses_1',0,'tool','call_9',?1,?1,?2)",
                rusqlite::params![T0, json!({"type": "tool", "id": "call_9", "name": "shell",
                    "state": {"status": "error", "input": {"command": "cargo test"}, "error": {"type": "unknown", "message": "test failed"}},
                    "time": {"created": T0 + 6000}}).to_string()],
            )
            .unwrap();
        add(
            "msg_4",
            "shell",
            3,
            &json!({"shellID": "sh_1", "command": "ls", "status": "exited", "exit": 0,
            "output": {"output": "a.txt", "cursor": 5, "size": 5, "truncated": false}, "time": {"created": T0 + 7000}}),
        );
        let new = db.poll(&mut cp);
        assert_eq!(
            texts(&new),
            [
                "shell({\"command\":\"cargo test\"})",
                "test failed",
                "shell({\"command\":\"ls\"})",
                "a.txt"
            ]
        );
        assert_eq!(new.events[1].event_kind, EventKind::Error);
        assert_eq!(
            new.sessions[0].repo_slug.as_deref(),
            Some("github.com/acme/alpha")
        );
    }

    fn saved(out: &[PollOutput]) -> BTreeMap<String, String> {
        let events = out.iter().flat_map(|o| &o.events);
        let mut seen = BTreeMap::new();
        for ev in events {
            let twice = seen.insert(ev.event_uid.clone(), format!("{ev:?}"));
            assert!(twice.is_none(), "sent twice: {}", ev.text_body);
        }
        seen
    }

    #[test]
    fn a_new_session_is_saved_with_the_title_opencode_makes_for_it() {
        for table in ["session", "session_v2"] {
            let db = Db::new(V1);
            if table == "session_v2" {
                db.conn.execute_batch(V2).unwrap();
            }
            db.session(table);
            let now = Utc::now().timestamp_millis();
            let set = |title: &str, created: i64| {
                let sql = format!("UPDATE {table} SET title = ?1, time_created = ?2");
                db.conn
                    .execute(&sql, rusqlite::params![title, created])
                    .unwrap();
            };
            let interim = if table == "session" {
                db.message("msg_1", now, &reply_v1(now, Some(now)));
                db.part(
                    "prt_1",
                    "msg_1",
                    now,
                    &json!({"type": "text", "text": "Hi"}),
                );
                "New session - 2026-12-22T16:03:49.583Z"
            } else {
                let text = json!({"text": "Fix the\nparser please", "time": {"created": now}});
                db.conn
                    .execute(
                        "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
                         VALUES ('msg_1', 'ses_1', 'user', 1, ?1, ?1, ?2)",
                        rusqlite::params![now, text.to_string()],
                    )
                    .unwrap();
                "Fix the parser…"
            };
            let mut cp = None;
            set(interim, now);
            assert!(db.poll(&mut cp).events.is_empty(), "{table}");
            set("Repair parser", now);
            let out = db.poll(&mut cp);
            assert_eq!(out.sessions[0].title.as_deref(), Some("Repair parser"));

            set(interim, now - 60_000);
            assert_eq!(db.poll(&mut None).events.len(), out.events.len());
        }
    }

    #[test]
    fn reading_after_every_write_gives_the_same_as_reading_once() {
        let db = Db::new(V1);
        db.session("session");
        let mut cp = None;
        let mut pieces = Vec::new();
        for turn in 0..6 {
            let ms = T0 + turn * 10_000;
            let reply = format!("msg_{turn}b");
            db.prompt(&format!("msg_{turn}a"), ms, "Go on");
            pieces.push(db.poll(&mut cp));
            let mut open = reply_v1(ms + 1, None);
            // why: old timestamps count as finished, so mark this row as written just now
            db.message(&reply, ms + 1, &open);
            let touch = |id: &str| {
                db.conn
                    .execute(
                        "UPDATE message SET time_updated = ?2 WHERE id = ?1",
                        rusqlite::params![id, Utc::now().timestamp_millis()],
                    )
                    .unwrap();
            };
            touch(&reply);
            pieces.push(db.poll(&mut cp));
            for status in ["pending", "running", "completed"] {
                db.part(&format!("prt_{turn}b"), &reply, ms + 2, &tool_v1(status));
                pieces.push(db.poll(&mut cp));
            }
            db.part(
                &format!("prt_{turn}c"),
                &reply,
                ms + 3,
                &json!({"type": "text", "text": "Done"}),
            );
            pieces.push(db.poll(&mut cp));
            open["time"]["completed"] = json!(ms + 4);
            db.message(&reply, ms + 1, &open);
            pieces.push(db.poll(&mut cp));
        }
        let once = saved(&[db.poll(&mut None)]);
        assert_eq!(once.len(), 24);
        assert_eq!(saved(&pieces), once);
    }

    #[test]
    fn a_helper_is_linked_to_its_call_and_a_fork_to_its_source() {
        let uid = |id: &str| Some(derive_session_uid("team", HarnessKind::OpenCode, id));
        let links = |out: &PollOutput| -> Vec<_> {
            let mut links: Vec<_> = out
                .sessions
                .iter()
                .map(|s| {
                    (
                        s.external_session_id.clone(),
                        s.parent_session_uid.clone(),
                        s.parent_link,
                    )
                })
                .collect();
            links.sort_by(|a, b| a.0.cmp(&b.0));
            links
        };
        let started = |out: &PollOutput| -> Vec<_> {
            let calls = out.events.iter().filter_map(|e| e.tool_call.as_ref());
            calls
                .map(|c| (c.call_id.clone().unwrap(), c.started_session_uid.clone()))
                .collect()
        };
        let copy_to = |db: &Db, tables: &[&str], ids: &[(&str, &str, &str)]| {
            for (id, parent, fork) in ids {
                for table in tables {
                    let cols: Vec<String> = db
                        .conn
                        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                        .unwrap()
                        .query_map([], |r| r.get(0))
                        .unwrap()
                        .map(Result::unwrap)
                        .collect();
                    let values: Vec<String> = cols
                        .iter()
                        .map(|c| match c.as_str() {
                            "id" if table.ends_with("session") || table.ends_with("_v2") => {
                                format!("'{id}'")
                            }
                            "id" | "message_id" => format!("{c} || '{id}'"),
                            "session_id" => format!("'{id}'"),
                            "parent_id" => (*parent).to_string(),
                            "fork_session_id" => (*fork).to_string(),
                            other => other.to_string(),
                        })
                        .collect();
                    let from = if cols.contains(&"session_id".to_string()) {
                        "session_id"
                    } else {
                        "id"
                    };
                    let sql = format!(
                        "INSERT INTO {table} SELECT {} FROM {table} WHERE {from} = 'ses_1'",
                        values.join(",")
                    );
                    assert!(db.conn.execute(&sql, []).unwrap() > 0, "{table}");
                }
            }
        };
        let agent = Some(SessionLink::SubAgent);
        let family = [("ses_2", "'ses_1'", "NULL"), ("ses_3", "'ses_2'", "NULL")];

        let db = Db::new(V1);
        db.session("session");
        db.message("msg_2", T0 + 2000, &reply_v1(T0 + 2000, Some(T0 + 5000)));
        let mut task = tool_v1("completed");
        task["tool"] = json!("task");
        task["state"]["metadata"] = json!({"parentSessionId": "ses_1", "sessionId": "ses_2"});
        db.part("prt_1", "msg_2", T0 + 3000, &task);
        task["tool"] = json!("browser");
        db.part("prt_2", "msg_2", T0 + 3000, &task);
        let out = db.poll(&mut None);
        assert_eq!(links(&out), [("ses_1".into(), None, None)]);
        assert_eq!(
            started(&out),
            [uid("ses_2"), uid("ses_2"), None, None].map(|to| ("call_1".into(), to))
        );
        copy_to(&db, &["session", "message", "part"], &family);
        let three = [
            ("ses_1".into(), None, None),
            ("ses_2".into(), uid("ses_1"), agent),
            ("ses_3".into(), uid("ses_2"), agent),
        ];
        assert_eq!(links(&db.poll(&mut None)), three);

        let db = Db::new(V1);
        db.conn.execute_batch(V2).unwrap();
        db.conn
            .execute_batch(
                "ALTER TABLE session_v2 ADD COLUMN fork_session_id TEXT; DROP TABLE session;",
            )
            .unwrap();
        let directory = db.dir.path().display().to_string();
        db.conn
            .execute(
                "INSERT INTO session_v2 VALUES ('ses_1','p',NULL,'s',?1,'Fix parser','2',?2,?2,NULL)",
                rusqlite::params![directory, T0],
            )
            .unwrap();
        let reply = json!({"agent": "build", "model": {"id": "m-1", "providerID": "p"},
            "time": {"created": T0, "completed": T0 + 5000}});
        db.conn
            .execute(
                "INSERT INTO session_message VALUES ('msg_1','ses_1','assistant',1,?1,?1,?2)",
                rusqlite::params![T0, reply.to_string()],
            )
            .unwrap();
        let part = json!({"type": "tool", "id": "call_1", "name": "subagent", "state": {
            "status": "completed", "input": {}, "metadata": {"sessionID": "ses_2"}},
            "time": {"created": T0, "ran": T0, "completed": T0}});
        db.conn
            .execute(
                "INSERT INTO session_part VALUES ('msg_1','ses_1',0,'tool','call_1',?1,?1,?2)",
                rusqlite::params![T0, part.to_string()],
            )
            .unwrap();
        copy_to(
            &db,
            &["session_v2", "session_message", "session_part"],
            &[family[0], family[1], ("ses_4", "NULL", "'ses_1'")],
        );
        let out = db.poll(&mut None);
        let mut four = three.to_vec();
        four.push(("ses_4".into(), uid("ses_1"), Some(SessionLink::Fork)));
        assert_eq!(links(&out), four);
        assert!(started(&out).iter().all(|(_, to)| *to == uid("ses_2")));
        assert_eq!(started(&out).len(), 8);
    }
}
