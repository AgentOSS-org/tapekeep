use std::collections::{BTreeMap, HashMap, HashSet, btree_map::Entry};
use std::io::Read;
use std::path::Path;

use chrono::{DateTime, NaiveDateTime, Utc};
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
use crate::opencode::{MAX_SOURCE_BYTES_PER_READ, bounded_json};
use crate::parsers::{
    compact_preview, exit_code, extract_file_touches, parse_timestamp, truncate_chars,
};
use crate::safe_fs::{FileIdentity, MAX_SAFE_FILE_BYTES, open_regular_path, resolve_repo_context};
use crate::undated::is_well_before;
use crate::{DiscoveredSource, HarnessError, PollOutput, SQLITE_MICRO_BATCH_LIMIT};

const HARNESS: HarnessKind = HarnessKind::Goose;
const PLACEHOLDER_TITLES: [&str; 4] = [
    "CLI Session",
    "Goose Term Session",
    "New Chat",
    "New session",
];
const TOTALS_SETTLE_AFTER_SECS: i64 = 24 * 60 * 60;
// why: Goose writes the token row just before the message it belongs to
const USAGE_SETTLES_AFTER_SECS: i64 = 30;

type Totals = [i64; 4];

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct ReadState {
    last_usage_id: i64,
    // why: Goose repeats these totals in its token ledger when an old session is used again
    totals_sent: BTreeMap<String, Totals>,
}

#[derive(Clone, Default)]
struct SessionInfo {
    id: String,
    title: Option<String>,
    directory: Option<String>,
    parent: Option<Box<SessionInfo>>,
    model: Option<String>,
    started_at: Option<DateTime<Utc>>,
}

struct Message {
    seq: i64,
    key: String,
    role: String,
    at: DateTime<Utc>,
    is_dated: bool,
    content: Value,
    metadata: Value,
}

struct Columns(HashSet<String>);

impl Columns {
    fn of(conn: &Connection, table: &str) -> Result<Self, HarnessError> {
        let names = conn
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |r| r.get(1))?
            .collect::<Result<_, _>>()?;
        Ok(Self(names))
    }

    fn first(&self, names: &[&str], fallback: &str) -> String {
        names
            .iter()
            .find(|n| self.0.contains(**n))
            .map_or_else(|| fallback.to_string(), ToString::to_string)
    }

    fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }
}

pub(crate) fn poll_goose_db(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (_, ident) = open_regular_path(&source.path, u64::MAX)?;
    let changed_ns = ident.mtime_ns.max(crate::wal_mtime_ns(&source.path));
    if prev.is_some_and(|cp| cp.mtime_ns == changed_ns && cp.size_bytes == ident.size_bytes) {
        return Ok(PollOutput::default());
    }
    let has_just_changed = crate::has_just_changed(changed_ns);
    let conn = open_database(&source.path, &ident)?;
    conn.execute_batch("BEGIN;")?;
    let messages = Columns::of(&conn, "messages")?;
    if !messages.has("content_json") && !messages.has("content") {
        return Ok(PollOutput::default());
    }
    let sessions = Columns::of(&conn, "sessions")?;

    let mut state: ReadState = prev
        .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
        .unwrap_or_default();
    let mut cursor = prev.map_or(0, |cp| cp.last_rowid);
    let is_replaced = prev.is_some_and(|cp| cp.inode != ident.inode || cp.dev_id != ident.dev_id);
    if is_replaced || highest_id(&conn, "messages")? < cursor {
        cursor = 0;
        state.last_usage_id = 0;
    }

    let mut out = Collected::new(namespace);
    let has_more_messages = read_messages(&conn, &messages, &sessions, &mut cursor, &mut out)?;
    let (has_more_usage, is_waiting) = read_usage(&conn, &sessions, &mut state, &mut out)?;
    let has_more = has_more_messages || has_more_usage;
    let is_complete = !has_more && !is_waiting && !has_just_changed;

    out.mark_copied_chats(&conn, &messages)?;
    Ok(PollOutput {
        sessions: out.sessions.into_values().collect(),
        events: out.events,
        undated: out.undated,
        next_checkpoint: Some(SourceCheckpoint {
            last_rowid: cursor,
            snapshot_hash: serde_json::to_string(&state).unwrap_or_default(),
            // why: an unchanged file is skipped, so an unfinished read must not look finished
            mtime_ns: if is_complete { changed_ns } else { 0 },
            ..checkpoint(source, &ident)
        }),
        more: has_more,
        ..PollOutput::default()
    }
    .mark_retelling())
}

fn checkpoint(source: &DiscoveredSource, ident: &FileIdentity) -> SourceCheckpoint {
    SourceCheckpoint {
        source_id: source.source_id.clone(),
        harness: HARNESS.as_str().into(),
        path: source.path.display().to_string(),
        dev_id: ident.dev_id,
        inode: ident.inode,
        header_blake3: String::new(),
        byte_offset: 0,
        line_num: 0,
        last_rowid: 0,
        last_updated_ts: 0,
        snapshot_hash: String::new(),
        mtime_ns: ident.mtime_ns,
        size_bytes: ident.size_bytes,
    }
}

// why: deleting the newest session lowers MAX(rowid), but SQLite never hands those numbers out again
fn highest_id(conn: &Connection, table: &str) -> Result<i64, HarnessError> {
    let counts_up = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'sqlite_sequence')",
        [],
        |r| r.get(0),
    )?;
    let last_used: Option<i64> = if counts_up {
        conn.query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
            [table],
            |r| r.get(0),
        )
        .optional()?
    } else {
        None
    };
    match last_used {
        Some(id) => Ok(id),
        None => Ok(conn.query_row(
            &format!("SELECT COALESCE(MAX(rowid), 0) FROM {table}"),
            [],
            |r| r.get(0),
        )?),
    }
}

fn read_messages(
    conn: &Connection,
    cols: &Columns,
    session_cols: &Columns,
    cursor: &mut i64,
    out: &mut Collected<'_>,
) -> Result<bool, HarnessError> {
    let session_id = cols.first(&["session_id"], "'goose-default'");
    let message_id = cols.first(&["message_id"], "NULL");
    let content = cols.first(&["content_json", "content"], "NULL");
    let created = cols.first(&["created_timestamp", "created_at", "created"], "NULL");
    let role = cols.first(&["role"], "'assistant'");
    let metadata = cols.first(&["metadata_json"], "NULL");
    // why: Goose may store one reply as several rows with the same message id
    let repeat = if cols.has("message_id") {
        "(SELECT COUNT(*) FROM messages b
           WHERE b.message_id = m.message_id AND b.session_id = m.session_id AND b.id < m.id)"
    } else {
        "0"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT rowid, {session_id}, {message_id}, {role}, CAST({content} AS TEXT), {created},
                {metadata}, {repeat}
         FROM messages m WHERE rowid > ?1 ORDER BY rowid LIMIT ?2"
    ))?;
    let mut rows = stmt.query(rusqlite::params![*cursor, SQLITE_MICRO_BATCH_LIMIT])?;
    let (mut read, mut bytes) = (0, 0);
    while let Some(r) = rows.next()? {
        let rowid: i64 = r.get(0)?;
        let ext_id: Option<String> = r.get(1)?;
        let ext_id = ext_id.unwrap_or_else(|| "goose-default".into());
        let raw: String = r.get::<_, Option<String>>(4)?.unwrap_or_default();
        let created: rusqlite::types::Value = r.get(5)?;
        let metadata: Option<String> = r.get(6)?;
        let repeat: i64 = r.get(7)?;
        let key = match r.get::<_, Option<String>>(2)? {
            Some(id) if repeat == 0 => id,
            Some(id) => format!("{id}#{repeat}"),
            None => format!("row:{rowid}"),
        };
        *cursor = rowid;
        read += 1;
        bytes += raw.len();
        let info = out.session_info(conn, session_cols, &ext_id)?;
        let own_time = stored_time(&created);
        let msg = Message {
            seq: rowid,
            key,
            role: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            at: own_time.or(info.started_at).unwrap_or_else(Utc::now),
            is_dated: own_time.is_some(),
            content: serde_json::from_str(&raw).unwrap_or(Value::String(raw)),
            metadata: metadata
                .and_then(|m| serde_json::from_str(&m).ok())
                .unwrap_or(Value::Null),
        };
        let mut names = tool_requests(&msg.content);
        for id in answered_calls(&msg.content) {
            if !names.contains_key(&id)
                && let Some(name) = earlier_tool_name(conn, cols, &content, &ext_id, rowid, &id)?
            {
                names.insert(id, name);
            }
        }
        out.find_started(conn, session_cols, &msg.content)?;
        out.push_message(&info, &msg, &names);
        if bytes >= MAX_SOURCE_BYTES_PER_READ {
            return Ok(true);
        }
    }
    Ok(read >= SQLITE_MICRO_BATCH_LIMIT)
}

fn earlier_tool_name(
    conn: &Connection,
    cols: &Columns,
    content: &str,
    session_id: &str,
    before: i64,
    call_id: &str,
) -> Result<Option<String>, HarnessError> {
    if !cols.has("session_id") {
        return Ok(None);
    }
    let raw: Option<String> = conn
        .prepare_cached(&format!(
            "SELECT CAST({content} AS TEXT) FROM messages
             WHERE session_id = ?1 AND rowid < ?2 AND instr({content}, ?3) > 0
             ORDER BY rowid DESC LIMIT 1"
        ))?
        .query_row(rusqlite::params![session_id, before, call_id], |r| r.get(0))
        .optional()?;
    Ok(raw
        .and_then(|r| serde_json::from_str(&r).ok())
        .and_then(|content| tool_requests(&content).remove(call_id)))
}

fn read_usage(
    conn: &Connection,
    session_cols: &Columns,
    state: &mut ReadState,
    out: &mut Collected<'_>,
) -> Result<(bool, bool), HarnessError> {
    let has_ledger = !Columns::of(conn, "usage_ledger")?.0.is_empty();
    let mut read = 0;
    if has_ledger {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, created_timestamp, model, input_tokens, output_tokens,
                    cache_read_tokens, cache_write_tokens, cost_source
             FROM usage_ledger WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![
            state.last_usage_id,
            SQLITE_MICRO_BATCH_LIMIT
        ])?;
        while let Some(r) = rows.next()? {
            let created = stored_time(&r.get(2)?);
            if created.is_some_and(|t| is_within(t, USAGE_SETTLES_AFTER_SECS)) {
                return Ok((false, true));
            }
            read += 1;
            let id: i64 = r.get(0)?;
            state.last_usage_id = id;
            let ext_id: String = r.get(1)?;
            let mut totals = read_totals(r, 4)?;
            let source: Option<String> = r.get(8)?;
            if source.as_deref() == Some("carried_forward")
                && let Some(sent) = state.totals_sent.remove(&ext_id)
            {
                totals = added(totals, sent);
            }
            let info = out.session_info(conn, session_cols, &ext_id)?;
            let at = created.or(info.started_at);
            let model: Option<String> = r.get(3)?;
            let after = last_message_before(conn, &ext_id, at)?;
            // why: this row repeats the tokens of everything that was in the chat before
            out.is_total = source.as_deref() == Some("carried_forward") || created.is_none();
            out.push_usage(&info, &format!("usage:{id}"), (after, at), model, totals);
        }
    }
    let has_more = read >= SQLITE_MICRO_BATCH_LIMIT;
    let is_waiting = !has_more && read_old_totals(conn, session_cols, has_ledger, state, out)?;
    Ok((has_more, is_waiting))
}

fn read_old_totals(
    conn: &Connection,
    cols: &Columns,
    has_ledger: bool,
    state: &mut ReadState,
    out: &mut Collected<'_>,
) -> Result<bool, HarnessError> {
    if !cols.has("accumulated_input_tokens") || !cols.has("updated_at") {
        return Ok(false);
    }
    let cache_read = cols.first(&["accumulated_cache_read_tokens"], "0");
    let cache_write = cols.first(&["accumulated_cache_write_tokens"], "0");
    let not_in_ledger = if has_ledger {
        "AND NOT EXISTS (SELECT 1 FROM usage_ledger l WHERE l.session_id = s.id)"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT id, updated_at, accumulated_input_tokens, accumulated_output_tokens,
                {cache_read}, {cache_write}
         FROM sessions s
         WHERE COALESCE(accumulated_input_tokens, 0) + COALESCE(accumulated_output_tokens, 0) > 0
         {not_in_ledger} ORDER BY id"
    ))?;
    let mut rows = stmt.query([])?;
    let mut is_waiting = false;
    while let Some(r) = rows.next()? {
        let ext_id: String = r.get(0)?;
        let totals = read_totals(r, 2)?;
        let sent = state.totals_sent.get(&ext_id).copied().unwrap_or_default();
        if totals == sent {
            continue;
        }
        let updated = stored_time(&r.get(1)?);
        // why: a running total can only be saved once, so wait until the session has gone quiet
        if updated.is_some_and(|t| (Utc::now() - t).num_seconds() < TOTALS_SETTLE_AFTER_SECS) {
            is_waiting = true;
            continue;
        }
        let info = out.session_info(conn, cols, &ext_id)?;
        let key = format!("totals:{}:{}", totals[0], totals[1]);
        let after = last_message_before(conn, &ext_id, updated)?;
        out.is_total = true;
        out.push_usage(&info, &key, (after, updated), None, added(totals, sent));
        state.totals_sent.insert(ext_id, totals);
    }
    Ok(is_waiting)
}

fn is_within(t: DateTime<Utc>, secs: i64) -> bool {
    // why: after the clock was set back, a time in the future would hold everything up
    (0..secs).contains(&(Utc::now() - t).num_seconds())
}

fn last_message_before(
    conn: &Connection,
    session_id: &str,
    at: Option<DateTime<Utc>>,
) -> Result<i64, HarnessError> {
    let cols = Columns::of(conn, "messages")?;
    if !cols.has("session_id") || !cols.has("created_timestamp") {
        return Ok(0);
    }
    let at_ms = at.map_or(i64::MAX, |t| t.timestamp_millis());
    // why: messages of the same second may still be on their way, so they cannot decide the position
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(MAX(rowid), 0) FROM messages WHERE session_id = ?1
         AND CASE WHEN created_timestamp > 10000000000 THEN created_timestamp
                  ELSE created_timestamp * 1000 END < ?2",
    )?;
    Ok(stmt.query_row(rusqlite::params![session_id, at_ms], |r| r.get(0))?)
}

fn read_totals(r: &rusqlite::Row<'_>, first: usize) -> Result<Totals, HarnessError> {
    let mut totals = Totals::default();
    for (i, total) in totals.iter_mut().enumerate() {
        *total = r.get::<_, Option<i64>>(first + i)?.unwrap_or(0).max(0);
    }
    Ok(totals)
}

fn added(now: Totals, before: Totals) -> Totals {
    std::array::from_fn(|i| (now[i] - before[i]).max(0))
}

fn stored_time(v: &rusqlite::types::Value) -> Option<DateTime<Utc>> {
    match v {
        rusqlite::types::Value::Integer(n) => epoch_time(*n),
        rusqlite::types::Value::Text(s) => text_time(s),
        _ => None,
    }
}

fn epoch_time(n: i64) -> Option<DateTime<Utc>> {
    parse_timestamp(Some(&json!(n)))
}

fn text_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").map(|t| t.and_utc()))
        .ok()
}

pub(crate) fn poll_goose_jsonl(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (mut file, ident) = open_regular_path(&source.path, MAX_SAFE_FILE_BYTES)?;
    let is_same_file = prev.is_some_and(|cp| cp.inode == ident.inode && cp.dev_id == ident.dev_id);
    if is_same_file
        && prev.is_some_and(|cp| cp.mtime_ns == ident.mtime_ns && cp.size_bytes == ident.size_bytes)
    {
        return Ok(PollOutput::default());
    }
    let id = source.path.file_stem().and_then(|s| s.to_str());
    let id = id.unwrap_or("goose-session");
    // why: Goose copied these files into sessions.db and no longer uses them
    if source
        .path
        .parent()
        .is_some_and(|dir| is_in_database(&dir.join("sessions.db"), id))
    {
        return Ok(PollOutput {
            next_checkpoint: Some(checkpoint(source, &ident)),
            ..PollOutput::default()
        });
    }

    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let raw = String::from_utf8_lossy(&bytes);
    let mut info = SessionInfo {
        id: id.to_string(),
        ..SessionInfo::default()
    };
    let lines: Vec<(&str, Value)> = raw
        .split_inclusive('\n')
        .map(|l| (l, serde_json::from_str(l).unwrap_or(Value::Null)))
        // why: a last line that is still being written is not valid JSON yet
        .filter(|(l, val)| l.ends_with('\n') || val.is_object())
        .collect();
    for (_, val) in &lines {
        if is_header(val) {
            read_jsonl_header(val, &mut info);
        }
        info.started_at = info
            .started_at
            .or_else(|| parse_timestamp(val.get("created")));
    }
    let has_messages = lines.iter().any(|(_, val)| val["role"].is_string());
    let mut names = HashMap::new();
    let mut out = Collected::new(namespace);
    let was_shortened = prev.is_some_and(|cp| cp.size_bytes > ident.size_bytes);
    let mut done = prev
        .filter(|_| is_same_file && !was_shortened)
        .map_or(0, |cp| cp.line_num);
    let mut size = 0;
    let mut is_complete = true;
    let mut last_time = info.started_at.unwrap_or_else(Utc::now);
    // why: the session key needs the start time, which a file with only a header may not have yet
    for (line_num, (line, val)) in (1..).zip(&lines).filter(|_| has_messages) {
        let own_time = parse_timestamp(val.get("created"));
        last_time = own_time.unwrap_or(last_time);
        names.extend(tool_requests(&val["content"]));
        if line_num <= done {
            continue;
        }
        if size >= MAX_SOURCE_BYTES_PER_READ {
            is_complete = false;
            break;
        }
        size += line.len();
        done = line_num;
        let title = info.title.as_deref().unwrap_or("Goose session");
        let header = json!([{"type": "text", "text": title}]);
        let (content, metadata) = if is_header(val) {
            (&header, json!({"userVisible": false, "header": val}))
        } else {
            (&val["content"], val["metadata"].clone())
        };
        let msg = Message {
            seq: i64::try_from(line_num).unwrap_or(i64::MAX),
            key: val["id"].as_str().filter(|_| !is_header(val)).map_or_else(
                || {
                    format!(
                        "line:{line_num}:{}",
                        &blake3_hex(line.trim_end().as_bytes())[..12]
                    )
                },
                str::to_string,
            ),
            role: val["role"].as_str().unwrap_or_default().to_string(),
            at: last_time,
            is_dated: own_time.is_some(),
            content: content.clone(),
            metadata,
        };
        out.push_message(&info, &msg, &names);
    }
    let mut out = PollOutput {
        sessions: out.sessions.into_values().collect(),
        events: out.events,
        undated: out.undated,
        next_checkpoint: Some(SourceCheckpoint {
            line_num: done,
            mtime_ns: if is_complete { ident.mtime_ns } else { 0 },
            ..checkpoint(source, &ident)
        }),
        more: !is_complete,
        ..PollOutput::default()
    };
    out.mark_chats_with_older_entries();
    Ok(out.mark_retelling())
}

fn is_in_database(db: &Path, id: &str) -> bool {
    let sql = "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)";
    open_regular_path(db, u64::MAX)
        .map_err(HarnessError::from)
        .and_then(|(_, ident)| open_database(db, &ident))
        .and_then(|conn| Ok(conn.query_row(sql, [id], |r| r.get(0))?))
        .unwrap_or(false)
}

fn is_header(val: &Value) -> bool {
    val.is_object() && val.get("role").is_none()
}

fn read_jsonl_header(val: &Value, info: &mut SessionInfo) {
    let text = |key: &str| val[key].as_str().filter(|s| !s.trim().is_empty());
    info.title = text("description")
        .or_else(|| text("name"))
        .map(str::to_string);
    info.directory = text("working_dir").map(str::to_string);
    info.started_at = text("created_at")
        .and_then(text_time)
        .or_else(|| parse_timestamp(val.get("created")));
}

fn tool_requests(content: &Value) -> HashMap<String, String> {
    let blocks = content.as_array().into_iter().flatten();
    blocks
        .filter(|b| matches!(b["type"].as_str(), Some("toolRequest" | "tool_use")))
        .filter_map(|b| Some((b["id"].as_str()?.to_string(), requested_tool(b).0)))
        .collect()
}

fn answered_calls(content: &Value) -> Vec<String> {
    let blocks = content.as_array().into_iter().flatten();
    blocks
        .filter(|b| matches!(b["type"].as_str(), Some("toolResponse" | "tool_result")))
        .filter_map(|b| b["id"].as_str().map(str::to_string))
        .collect()
}

fn requested_tool(block: &Value) -> (String, Value) {
    let call = [&block["toolCall"]["value"], &block["toolCall"], block]
        .into_iter()
        .find(|c| c["name"].is_string())
        .unwrap_or(&Value::Null);
    let args = call.get("arguments").or_else(|| call.get("input"));
    (
        call["name"].as_str().unwrap_or("unknown").to_string(),
        args.cloned().unwrap_or(Value::Null),
    )
}

fn tool_outcome(block: &Value) -> (ToolStatus, String) {
    let result = &block["toolResult"];
    let value = &result["value"];
    let failed = result["status"] == "error" || value["isError"] == true;
    let content = if value["content"].is_array() {
        &value["content"]
    } else {
        value
    };
    let text = match result["error"].as_str() {
        Some(error) => error.to_string(),
        None => block_text(content),
    };
    let status = if failed {
        ToolStatus::Error
    } else {
        ToolStatus::Ok
    };
    (status, text)
}

fn block_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(block_text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        item => {
            let text = item["text"]
                .as_str()
                .or_else(|| item["resource"]["text"].as_str());
            match (text, item["mimeType"].as_str()) {
                (Some(text), _) => text.to_string(),
                (None, Some(mime)) => {
                    format!("[attached: {}]", item["name"].as_str().unwrap_or(mime))
                }
                _ => compact_preview(item, 1024),
            }
        }
    }
}

struct Collected<'a> {
    namespace: &'a str,
    known: HashMap<String, SessionInfo>,
    sessions: BTreeMap<String, SessionUpsert>,
    events: Vec<EventRecord>,
    uids: HashMap<String, String>,
    undated: HashSet<String>,
    is_total: bool,
}

impl<'a> Collected<'a> {
    fn new(namespace: &'a str) -> Self {
        Self {
            namespace,
            known: HashMap::new(),
            sessions: BTreeMap::new(),
            events: Vec::new(),
            uids: HashMap::new(),
            undated: HashSet::new(),
            is_total: false,
        }
    }

    // why: the key of a session needs its start time, which only its own row has
    fn find_started(
        &mut self,
        conn: &Connection,
        cols: &Columns,
        content: &Value,
    ) -> Result<(), HarnessError> {
        for id in content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(started_id)
        {
            let info = self.session_info(conn, cols, id)?;
            if info.started_at.is_some() {
                self.uids.insert(id.to_string(), self.session_uid(&info));
            }
        }
        Ok(())
    }

    fn session_info(
        &mut self,
        conn: &Connection,
        cols: &Columns,
        id: &str,
    ) -> Result<SessionInfo, HarnessError> {
        if let Some(known) = self.known.get(id) {
            return Ok(known.clone());
        }
        let mut info = read_session(conn, cols, id)?;
        if let Some(parent) = info.parent.take() {
            info.parent = Some(Box::new(read_session(conn, cols, &parent.id)?));
        }
        self.known.insert(id.to_string(), info.clone());
        Ok(info)
    }

    // why: a fork gets the old messages with their old times, but a later read only sees the new ones
    fn mark_copied_chats(&mut self, conn: &Connection, cols: &Columns) -> Result<(), HarnessError> {
        let created = cols.first(&["created_timestamp", "created_at", "created"], "NULL");
        let has_sessions = cols.has("session_id");
        for session in self.sessions.values().filter(|_| has_sessions) {
            let first: rusqlite::types::Value = conn
                .prepare_cached(&format!(
                    "SELECT MIN({created}) FROM messages WHERE session_id = ?1"
                ))?
                .query_row([&session.external_session_id], |r| r.get(0))?;
            if stored_time(&first).is_some_and(|t| is_well_before(t, session.started_at)) {
                self.undated.insert(session.session_uid.clone());
            }
        }
        Ok(())
    }

    // why: Goose numbers sessions per day (20261222_1), so two machines often use the same id
    fn session_uid(&self, info: &SessionInfo) -> String {
        let started = info.started_at.map_or(0, |t| t.timestamp());
        derive_session_uid(self.namespace, HARNESS, &format!("{}@{started}", info.id))
    }

    fn session(&mut self, info: &SessionInfo, seen_at: DateTime<Utc>) -> &mut SessionUpsert {
        let uid = self.session_uid(info);
        let parent = info.parent.as_ref().map(|p| self.session_uid(p));
        if info.started_at.is_none() {
            self.undated.insert(uid.clone());
        }
        match self.sessions.entry(uid.clone()) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => new.insert(SessionUpsert {
                session_uid: uid,
                harness: HARNESS,
                external_session_id: info.id.clone(),
                parent_link: parent.as_ref().map(|_| SessionLink::SubAgent),
                parent_session_uid: parent,
                parent_call_id: None,
                title: info.title.clone(),
                repo_slug: info
                    .directory
                    .as_deref()
                    .and_then(|d| resolve_repo_context(Path::new(d)))
                    .and_then(|r| r.repo_slug),
                git_branch: None,
                cwd_hash: info
                    .directory
                    .as_ref()
                    .map(|d| blake3_hex(d.as_bytes())[..16].to_string()),
                primary_model: info.model.clone(),
                visibility: None,
                title_from_tool: false,
                started_at: info.started_at.unwrap_or(seen_at),
            }),
        }
    }

    fn push_usage(
        &mut self,
        info: &SessionInfo,
        key: &str,
        (after, at): (i64, Option<DateTime<Utc>>),
        model: Option<String>,
        totals: Totals,
    ) {
        let [input, output, cache_read, cache_write] = totals.map(|n| token_count(Some(n)));
        if [input, output, cache_read, cache_write] == [0; 4] {
            return;
        }
        let at = at.unwrap_or_else(Utc::now);
        let ses = self.session(info, at);
        let model = model.or_else(|| info.model.clone());
        let session_uid = ses.session_uid.clone();
        let event_uid = derive_event_uid(&session_uid, &format!("goose:{key}"));
        if self.is_total {
            self.undated.insert(event_uid.clone());
        }
        self.events.push(EventRecord {
            event_uid,
            seq_num: after.saturating_mul(1000).saturating_add(999),
            parent_event_uid: None,
            event_kind: EventKind::Usage,
            role: Some("assistant".into()),
            model,
            occurred_at: at,
            text_body: String::new(),
            tool_call: None,
            usage: Some(UsageRecord {
                dedup_key: format!("goose:{session_uid}:{key}"),
                // why: Goose counts cached tokens as part of the input
                input_tokens: (input - cache_read - cache_write).max(0),
                output_tokens: output,
                cache_read_tokens: cache_read,
                cache_write_tokens: cache_write,
                reasoning_tokens: 0,
            }),
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: json!({
                "usage": key, "input_tokens": input, "output_tokens": output,
                "cache_read_tokens": cache_read, "cache_write_tokens": cache_write,
            })
            .to_string(),
            session_uid,
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
    }

    fn push_message(
        &mut self,
        info: &SessionInfo,
        msg: &Message,
        tool_names: &HashMap<String, String>,
    ) {
        let inference = &msg.metadata["inference"];
        let used_model = inference["resolvedModel"]
            .as_str()
            .or_else(|| inference["requestedModel"].as_str())
            .map(str::to_string);
        let ses = self.session(info, msg.at);
        if used_model.is_some() {
            ses.primary_model.clone_from(&used_model);
        }
        let mut row = RowEvents {
            session_uid: ses.session_uid.clone(),
            model: (msg.role == "assistant")
                .then(|| used_model.or_else(|| info.model.clone()))
                .flatten(),
            msg,
            events: Vec::new(),
        };
        row.read_blocks(tool_names);
        for ev in &mut row.events {
            if let Some(call) = &mut ev.tool_call
                && let Some(started) = call.started_session_uid.take()
            {
                call.started_session_uid = self.uids.get(&started).cloned();
            }
        }
        if !msg.is_dated {
            let uids = row.events.iter().map(|e| e.event_uid.clone());
            self.undated.extend(uids);
        }
        self.events.append(&mut row.events);
    }
}

fn read_session(conn: &Connection, cols: &Columns, id: &str) -> Result<SessionInfo, HarnessError> {
    let mut info = SessionInfo {
        id: id.to_string(),
        ..SessionInfo::default()
    };
    if !cols.has("id") {
        return Ok(info);
    }
    let [name, description, directory, created, parent, model] = [
        "name",
        "description",
        "working_dir",
        "created_at",
        "parent_session_id",
        "model_config_json",
    ]
    .map(|c| cols.first(&[c], "NULL"));
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {name}, {description}, {directory}, {created}, {parent}, {model}
         FROM sessions WHERE id = ?1"
    ))?;
    let mut rows = stmt.query([id])?;
    if let Some(r) = rows.next()? {
        let text = |i: usize| -> Result<Option<String>, HarnessError> {
            let found: Option<String> = r.get(i)?;
            Ok(found.filter(|t| !t.trim().is_empty()))
        };
        // why: Goose replaces these titles later, and the archive keeps the first one
        info.title = text(0)?
            .or(text(1)?)
            .filter(|t| !PLACEHOLDER_TITLES.contains(&t.as_str()));
        info.directory = text(2)?;
        info.started_at = stored_time(&r.get(3)?);
        info.parent = text(4)?.map(|id| {
            Box::new(SessionInfo {
                id,
                ..SessionInfo::default()
            })
        });
        info.model = text(5)?
            .and_then(|m| serde_json::from_str::<Value>(&m).ok())
            .and_then(|m| m["model_name"].as_str().map(str::to_string));
    }
    Ok(info)
}

struct RowEvents<'a> {
    session_uid: String,
    model: Option<String>,
    msg: &'a Message,
    events: Vec<EventRecord>,
}

impl RowEvents<'_> {
    fn push(
        &mut self,
        key: &str,
        kind: EventKind,
        role: &str,
        text: String,
        raw: &Value,
    ) -> &mut EventRecord {
        let position = self.events.len();
        self.events.push(EventRecord {
            event_uid: derive_event_uid(&self.session_uid, &format!("goose:{}{key}", self.msg.key)),
            session_uid: self.session_uid.clone(),
            seq_num: self
                .msg
                .seq
                .saturating_mul(1000)
                .saturating_add(position.min(999) as i64),
            parent_event_uid: None,
            event_kind: kind,
            role: Some(role.into()),
            model: self.model.clone(),
            occurred_at: self.msg.at,
            text_body: text,
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: bounded_json(json!({
                "message_id": self.msg.key,
                "metadata": self.msg.metadata,
                "content": raw,
            })),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
        &mut self.events[position]
    }

    fn read_blocks(&mut self, tool_names: &HashMap<String, String>) {
        let meta = &self.msg.metadata;
        let is_internal = meta["userVisible"] == false
            || meta["turnContext"] == true
            || meta["compactionSummary"] == true;
        let (said, role) = match self.msg.role.as_str() {
            _ if is_internal => (EventKind::Meta, "system"),
            "user" => (EventKind::UserMsg, "user"),
            _ => (EventKind::AssistantMsg, "assistant"),
        };
        let whole = [self.msg.content.clone()];
        let blocks = self
            .msg
            .content
            .as_array()
            .map_or(&whole[..], Vec::as_slice);
        let mut spoken: Vec<Value> = Vec::new();
        let mut spoken_at = 0;
        for (i, block) in blocks.iter().enumerate() {
            let block_type = block["type"].as_str().unwrap_or("text");
            if matches!(block_type, "text" | "image" | "document") {
                if spoken.is_empty() {
                    spoken_at = i;
                }
                spoken.push(block.clone());
                continue;
            }
            self.push_text(said, role, spoken_at, &mut spoken);
            let key = format!(":{i}");
            match block_type {
                "thinking" | "reasoning" => {
                    let text = block["thinking"]
                        .as_str()
                        .or_else(|| block["text"].as_str());
                    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                        let text = text.to_string();
                        self.push(&key, EventKind::Thinking, "assistant", text, block);
                    }
                }
                "toolRequest" | "tool_use" => self.push_call(&key, block),
                "toolResponse" | "tool_result" => self.push_result(&key, block, tool_names),
                "error" => {
                    let text = block["message"].as_str().unwrap_or("error").to_string();
                    self.push(&key, EventKind::Error, "assistant", text, block);
                }
                "redactedThinking" | "conversationCompacted" => {}
                _ => {
                    let text = block["msg"]
                        .as_str()
                        .map_or_else(|| compact_preview(block, 1024), str::to_string);
                    self.push(&key, EventKind::Meta, "system", text, block);
                }
            }
        }
        self.push_text(said, role, spoken_at, &mut spoken);
    }

    fn push_text(&mut self, kind: EventKind, role: &str, at: usize, blocks: &mut Vec<Value>) {
        let raw = Value::Array(std::mem::take(blocks));
        let text = block_text(&raw);
        if !text.trim().is_empty() {
            self.push(&format!(":{at}"), kind, role, text, &raw);
        }
    }

    fn push_call(&mut self, key: &str, block: &Value) {
        let (name, args) = requested_tool(block);
        let text = format!("{name}({})", compact_preview(&args, 512));
        let event = self.push(key, EventKind::ToolCall, "assistant", text, block);
        // why: Goose writes the extension in front, as in developer__shell
        let short = name.rsplit("__").next().unwrap_or(&name);
        extract_file_touches(short, &args, &mut event.files_touched);
        event.tool_call = Some(tool_record(block, name, ToolStatus::Unknown));
    }

    fn push_result(&mut self, key: &str, block: &Value, tool_names: &HashMap<String, String>) {
        let name = block["id"]
            .as_str()
            .and_then(|id| tool_names.get(id))
            .map_or("unknown", String::as_str);
        let (status, output) = tool_outcome(block);
        let mut record = tool_record(block, name.to_string(), status);
        let mut kind = EventKind::ToolResult;
        if status == ToolStatus::Error {
            kind = EventKind::Error;
            let summary = truncate_chars(&output, 400);
            record.error_fingerprint = Some(derive_error_fingerprint(name, &summary));
            record.error_summary = Some(summary);
        }
        self.push(key, kind, "tool", output, block).tool_call = Some(record);
    }
}

fn started_id(block: &Value) -> Option<&str> {
    block["toolResult"]["value"]["_meta"]["subagent_session_id"].as_str()
}

fn tool_record(block: &Value, tool_name: String, status: ToolStatus) -> ToolCallRecord {
    ToolCallRecord {
        started_session_uid: started_id(block).map(str::to_string),
        call_id: block["id"].as_str().map(str::to_string),
        tool_name,
        status,
        exit_code: exit_code(&block["toolResult"]["value"]["structuredContent"]["exit_code"]),
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use crate::AdapterTier;
    use std::path::PathBuf;
    use tempfile::{TempDir, tempdir};

    // why: these tables must match Goose's crates/goose/src/session/session_manager.rs (v1.64.0)
    const TABLES: &str = "
        CREATE TABLE sessions (id TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL DEFAULT '', working_dir TEXT NOT NULL,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP, updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            accumulated_input_tokens INTEGER, accumulated_output_tokens INTEGER,
            accumulated_cache_read_tokens INTEGER, accumulated_cache_write_tokens INTEGER,
            model_config_json TEXT, parent_session_id TEXT);
        CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT,
            session_id TEXT NOT NULL, role TEXT NOT NULL, content_json TEXT NOT NULL,
            created_timestamp INTEGER NOT NULL, timestamp TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            tokens INTEGER, metadata_json TEXT);
        CREATE TABLE usage_ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
            created_timestamp INTEGER NOT NULL, model TEXT, input_tokens INTEGER, output_tokens INTEGER,
            total_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, cost REAL,
            cost_source TEXT, is_compaction INTEGER DEFAULT 0);";
    const T0: i64 = 1_766_300_000;

    struct Fixture {
        dir: TempDir,
        conn: Connection,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempdir().unwrap();
            let repo = dir.path().join("alpha");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::write(
                repo.join(".git/config"),
                "[remote \"origin\"]\n\turl = git@github.com:acme/alpha.git\n",
            )
            .unwrap();
            let conn = Connection::open(dir.path().join("sessions.db")).unwrap();
            conn.execute_batch(TABLES).unwrap();
            let fx = Self { dir, conn };
            fx.session("20251221_1", "Fix the parser", None);
            fx
        }

        fn session(&self, id: &str, name: &str, parent: Option<&str>) {
            self.conn
                .execute(
                    "INSERT INTO sessions (id, name, working_dir, created_at, updated_at,
                        model_config_json, parent_session_id)
                     VALUES (?1, ?2, ?3, '2025-12-21T06:53:20.5+00:00', '2025-12-21 07:00:00',
                        '{\"model_name\":\"goose-m\"}', ?4)",
                    rusqlite::params![
                        id,
                        name,
                        self.dir.path().join("alpha").to_str().unwrap(),
                        parent
                    ],
                )
                .unwrap();
        }

        fn message(&self, id: &str, role: &str, secs: i64, content: &Value, metadata: &Value) {
            self.conn
                .execute(
                    "INSERT INTO messages (message_id, session_id, role, content_json,
                        created_timestamp, metadata_json) VALUES (?1, '20251221_1', ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        id,
                        role,
                        content.to_string(),
                        T0 + secs,
                        metadata.to_string()
                    ],
                )
                .unwrap();
        }

        fn usage(&self, secs: i64, tokens: Totals, source: Option<&str>) {
            self.conn
                .execute(
                    "INSERT INTO usage_ledger (session_id, created_timestamp, model, input_tokens,
                        output_tokens, cache_read_tokens, cache_write_tokens, cost_source)
                     VALUES ('20251221_1', ?1, 'goose-m2', ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        T0 + secs,
                        tokens[0],
                        tokens[1],
                        tokens[2],
                        tokens[3],
                        source
                    ],
                )
                .unwrap();
        }

        fn conversation(&self) -> Vec<Box<dyn Fn() + '_>> {
            let shown = || json!({"userVisible": true, "agentVisible": true});
            vec![
                Box::new(move || {
                    let hidden =
                        json!({"userVisible": false, "agentVisible": true, "turnContext": true});
                    self.message(
                        "m0",
                        "user",
                        0,
                        &json!([{"type":"text","text":"It is Sunday"}]),
                        &hidden,
                    );
                }),
                Box::new(move || {
                    self.message(
                        "m1",
                        "user",
                        1,
                        &json!([{"type":"text","text":"Fix the parser"}]),
                        &shown(),
                    );
                }),
                Box::new(move || {
                    let content = json!([
                        {"type":"thinking","thinking":"Look first","signature":"x"},
                        {"type":"text","text":"Let me look."},
                        {"type":"toolRequest","id":"t1","toolCall":{"status":"success","value":{"name":"developer__view","arguments":{"path":"src/parser.rs"}}}},
                        {"type":"toolRequest","id":"t2","toolCall":{"status":"success","value":{"name":"developer__shell","arguments":{"command":"cargo test"}}}}
                    ]);
                    self.message("m2", "assistant", 2, &content, &shown());
                }),
                Box::new(|| self.usage(3, [100, 20, 30, 10], None)),
                Box::new(move || {
                    let content = json!([
                        {"type":"toolResponse","id":"t1","toolResult":{"status":"success","value":{"content":[{"type":"text","text":"fn parse()"}],"isError":false}}},
                        {"type":"toolResponse","id":"t2","toolResult":{"status":"error","error":"-32603: test failed"}}
                    ]);
                    self.message("m3", "user", 3, &content, &shown());
                }),
                Box::new(move || {
                    let used = json!({"userVisible": true, "agentVisible": true,
                        "inference": {"provider":"p","requestedModel":"auto","resolvedModel":"goose-m3"}});
                    self.message(
                        "m4",
                        "assistant",
                        4,
                        &json!([{"type":"text","text":"Part one."}]),
                        &used,
                    );
                }),
                Box::new(move || {
                    self.message(
                        "m4",
                        "assistant",
                        4,
                        &json!([{"type":"text","text":"Part two."}]),
                        &shown(),
                    );
                }),
                Box::new(|| self.usage(5, [200, 40, 0, 0], None)),
            ]
        }

        fn source(&self, file: &str) -> DiscoveredSource {
            source(self.dir.path().join(file))
        }

        fn read_all(
            &self,
            file: &str,
            checkpoint: &mut Option<SourceCheckpoint>,
        ) -> Vec<PollOutput> {
            let source = self.source(file);
            let mut outputs = Vec::new();
            for _ in 0..50 {
                let out = poll(&source, checkpoint.as_ref());
                let is_done = !out.more;
                *checkpoint = out.next_checkpoint.clone().or(checkpoint.take());
                outputs.push(out);
                if is_done {
                    return outputs;
                }
            }
            panic!("still not finished after 50 reads");
        }
    }

    fn source(path: PathBuf) -> DiscoveredSource {
        DiscoveredSource {
            source_id: "goose:test".into(),
            harness: HARNESS,
            tier: AdapterTier::Tier1Verified,
            path,
            size_bytes: 0,
            note: String::new(),
            repo_slug: None,
        }
    }

    fn poll(source: &DiscoveredSource, prev: Option<&SourceCheckpoint>) -> PollOutput {
        let out = if source.path.extension().is_some_and(|e| e == "db") {
            poll_goose_db("team", source, prev).unwrap()
        } else {
            poll_goose_jsonl("team", source, prev).unwrap()
        };
        assert!(!out.more || out.next_checkpoint.as_ref() != prev);
        out
    }

    fn archived(outputs: &[PollOutput]) -> BTreeMap<String, String> {
        let mut kept = BTreeMap::new();
        for event in outputs.iter().flat_map(|o| &o.events) {
            kept.entry(event.event_uid.clone())
                .or_insert_with(|| serde_json::to_string(event).unwrap());
        }
        kept
    }

    fn total_tokens(outputs: &[PollOutput]) -> Totals {
        let mut sum = Totals::default();
        for u in outputs
            .iter()
            .flat_map(|o| &o.events)
            .filter_map(|e| e.usage.as_ref())
        {
            sum[0] += u.input_tokens;
            sum[1] += u.output_tokens;
            sum[2] += u.cache_read_tokens;
            sum[3] += u.cache_write_tokens;
        }
        sum
    }

    pub(crate) fn parse_anything(raw: &str) {
        let content: Value = serde_json::from_str(raw).unwrap_or_else(|_| raw.into());
        let msg = Message {
            is_dated: true,
            seq: i64::MAX,
            key: "m".into(),
            role: "assistant".into(),
            at: DateTime::UNIX_EPOCH,
            metadata: content.clone(),
            content,
        };
        let names = tool_requests(&msg.content);
        Collected::new("fuzz").push_message(&SessionInfo::default(), &msg, &names);
    }

    #[test]
    fn token_counts_too_large_to_add_up_are_read() {
        let fx = Fixture::new();
        fx.usage(1, [i64::MAX, 5, i64::MAX, 7], None);
        fx.usage(2, [i64::MAX; 4], None);
        let outputs = fx.read_all("sessions.db", &mut None);
        let read = outputs.iter().flat_map(|o| &o.events);
        let read: Vec<_> = read.filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!(read.len(), 1);
        let u = read[0];
        assert_eq!(
            [
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens
            ],
            [0, 5, 0, 7]
        );
    }

    #[test]
    fn a_session_keeps_every_block_its_times_tokens_model_and_repo() {
        let fx = Fixture::new();
        fx.conversation().iter().for_each(|write| write());
        let outputs = fx.read_all("sessions.db", &mut None);
        let ses = &outputs[0].sessions[0];
        assert_eq!(ses.external_session_id, "20251221_1");
        assert_eq!(ses.title.as_deref(), Some("Fix the parser"));
        assert_eq!(ses.repo_slug.as_deref(), Some("github.com/acme/alpha"));
        assert!(ses.cwd_hash.is_some());
        assert_eq!(ses.started_at.to_rfc3339(), "2025-12-21T06:53:20.500+00:00");

        let mut events: Vec<_> = outputs.iter().flat_map(|o| &o.events).collect();
        events.sort_by_key(|e| e.seq_num);
        let seen: Vec<_> = events
            .iter()
            .map(|e| {
                (
                    e.event_kind,
                    e.role.as_deref().unwrap(),
                    e.text_body.as_str(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (EventKind::Meta, "system", "It is Sunday"),
                (EventKind::UserMsg, "user", "Fix the parser"),
                (EventKind::Thinking, "assistant", "Look first"),
                (EventKind::AssistantMsg, "assistant", "Let me look."),
                (
                    EventKind::ToolCall,
                    "assistant",
                    "developer__view({\"path\":\"src/parser.rs\"})"
                ),
                (
                    EventKind::ToolCall,
                    "assistant",
                    "developer__shell({\"command\":\"cargo test\"})"
                ),
                (EventKind::Usage, "assistant", ""),
                (EventKind::ToolResult, "tool", "fn parse()"),
                (EventKind::Error, "tool", "-32603: test failed"),
                (EventKind::AssistantMsg, "assistant", "Part one."),
                (EventKind::AssistantMsg, "assistant", "Part two."),
                (EventKind::Usage, "assistant", ""),
            ]
        );
        assert_eq!(events[4].files_touched[0].path_rel, "src/parser.rs");
        let failed = events[8].tool_call.as_ref().unwrap();
        assert_eq!(
            (failed.tool_name.as_str(), failed.status),
            ("developer__shell", ToolStatus::Error)
        );
        assert_eq!(events[9].model.as_deref(), Some("goose-m3"));
        assert_eq!(events[6].model.as_deref(), Some("goose-m2"));
        assert_eq!(events[1].occurred_at.timestamp(), T0 + 1);
        assert_eq!(total_tokens(&outputs), [260, 60, 30, 10]);
    }

    #[test]
    fn reading_after_every_write_gives_the_same_as_reading_once() {
        let fx = Fixture::new();
        let mut checkpoint = None;
        let mut pieces = Vec::new();
        for write in fx.conversation() {
            write();
            pieces.extend(fx.read_all("sessions.db", &mut checkpoint));
        }
        let once = fx.read_all("sessions.db", &mut None);
        assert_eq!(archived(&pieces), archived(&once));
        assert_eq!(total_tokens(&pieces), total_tokens(&once));
        let starts: HashSet<_> = pieces
            .iter()
            .flat_map(|o| &o.sessions)
            .map(|s| s.started_at)
            .collect();
        assert_eq!(starts.len(), 1);
    }

    #[test]
    fn a_token_row_waits_for_the_message_goose_writes_after_it() {
        let fx = Fixture::new();
        let text = |t: &str| json!([{"type": "text", "text": t}]);
        let now = Utc::now().timestamp() - T0;
        fx.message("m1", "user", now - 5, &text("Hi"), &Value::Null);
        fx.usage(now, [10, 2, 0, 0], None);
        let first = poll(&fx.source("sessions.db"), None);
        assert!(first.events.iter().all(|e| e.usage.is_none()));
        let mut cp = first.next_checkpoint;
        assert_eq!(cp.as_ref().unwrap().mtime_ns, 0);

        fx.message("m2", "assistant", now - 1, &text("Hello"), &Value::Null);
        fx.conn
            .execute_batch(
                "UPDATE usage_ledger SET created_timestamp = created_timestamp - 60;
                 UPDATE messages SET created_timestamp = created_timestamp - 60;",
            )
            .unwrap();
        let later = fx.read_all("sessions.db", &mut cp);
        let seq = |wanted: EventKind| {
            let mut all = later.iter().flat_map(|o| &o.events);
            all.find(|e| e.event_kind == wanted).unwrap().seq_num
        };
        assert_eq!(total_tokens(&later), [10, 2, 0, 0]);
        assert!(seq(EventKind::Usage) > seq(EventKind::AssistantMsg));
    }

    #[test]
    fn rewriting_a_conversation_adds_only_what_is_new() {
        let fx = Fixture::new();
        fx.conversation().iter().for_each(|write| write());
        let mut checkpoint = None;
        let before = archived(&fx.read_all("sessions.db", &mut checkpoint));
        fx.conn
            .execute_batch(
                "CREATE TEMP TABLE kept AS SELECT * FROM messages;
                 DELETE FROM messages;
                 INSERT INTO messages (message_id, session_id, role, content_json, created_timestamp, metadata_json)
                   SELECT message_id, session_id, role, content_json, created_timestamp, metadata_json FROM kept ORDER BY id;",
            )
            .unwrap();
        fx.message(
            "m9",
            "user",
            9,
            &json!([{"type":"text","text":"Go on"}]),
            &Value::Null,
        );
        let after = archived(&fx.read_all("sessions.db", &mut checkpoint));
        let new: Vec<_> = after.keys().filter(|k| !before.contains_key(*k)).collect();
        assert_eq!(new.len(), 1);
    }

    #[test]
    fn totals_from_before_the_token_ledger_are_counted_once() {
        let fx = Fixture::new();
        fx.message(
            "m1",
            "user",
            1,
            &json!([{"type":"text","text":"hi"}]),
            &Value::Null,
        );
        fx.conn
            .execute_batch("UPDATE sessions SET accumulated_input_tokens = 400, accumulated_output_tokens = 140;")
            .unwrap();
        let mut checkpoint = None;
        let mut all = fx.read_all("sessions.db", &mut checkpoint);
        assert_eq!(total_tokens(&all), [400, 140, 0, 0]);
        fx.usage(50, [450, 150, 0, 0], Some("carried_forward"));
        fx.usage(51, [100, 20, 0, 0], None);
        fx.conn
            .execute_batch("UPDATE sessions SET accumulated_input_tokens = 550, accumulated_output_tokens = 170;")
            .unwrap();
        all.extend(fx.read_all("sessions.db", &mut checkpoint));
        assert_eq!(total_tokens(&all), [550, 170, 0, 0]);
        assert_eq!(
            total_tokens(&fx.read_all("sessions.db", &mut None)),
            [550, 170, 0, 0]
        );
    }

    #[test]
    fn totals_of_a_session_in_use_wait_until_it_is_quiet() {
        let fx = Fixture::new();
        fx.conn
            .execute_batch(
                "UPDATE sessions SET accumulated_input_tokens = 7, updated_at = datetime('now');",
            )
            .unwrap();
        let out = poll(&fx.source("sessions.db"), None);
        assert!(out.events.is_empty() && !out.more);
        assert_eq!(out.next_checkpoint.unwrap().mtime_ns, 0);
    }

    #[test]
    fn a_long_history_arrives_over_several_reads_and_survives_a_deleted_session() {
        let fx = Fixture::new();
        for i in 0..300 {
            fx.message(
                &format!("m{i}"),
                "user",
                i,
                &json!([{"type":"text","text":format!("p{i}")}]),
                &Value::Null,
            );
        }
        let mut checkpoint = None;
        let outputs = fx.read_all("sessions.db", &mut checkpoint);
        let more: Vec<_> = outputs.iter().map(|o| o.more).collect();
        assert_eq!(more, [true, true, false]);
        assert_eq!(archived(&outputs).len(), 300);
        fx.conn
            .execute_batch("DELETE FROM messages WHERE id > 290;")
            .unwrap();
        fx.message(
            "new",
            "user",
            400,
            &json!([{"type":"text","text":"new"}]),
            &Value::Null,
        );
        let outputs = fx.read_all("sessions.db", &mut checkpoint);
        assert_eq!(archived(&outputs).len(), 1);
    }

    #[test]
    fn the_same_session_number_on_two_machines_stays_two_sessions() {
        let (one, two) = (Fixture::new(), Fixture::new());
        two.conn
            .execute_batch("UPDATE sessions SET created_at = '2025-12-21 09:00:00';")
            .unwrap();
        let uids: HashSet<_> = [&one, &two]
            .iter()
            .map(|fx| {
                fx.message(
                    "m1",
                    "user",
                    1,
                    &json!([{"type":"text","text":"hi"}]),
                    &Value::Null,
                );
                poll(&fx.source("sessions.db"), None).sessions[0]
                    .session_uid
                    .clone()
            })
            .collect();
        assert_eq!(uids.len(), 2);
    }

    #[test]
    fn subagent_sessions_point_to_their_parent() {
        let fx = Fixture::new();
        fx.session("20251221_2", "CLI Session", Some("20251221_1"));
        fx.message(
            "m1",
            "user",
            1,
            &json!([{"type":"text","text":"hi"}]),
            &Value::Null,
        );
        fx.conn
            .execute_batch(
                "INSERT INTO messages (message_id, session_id, role, content_json, created_timestamp)
                 VALUES ('s1', '20251221_2', 'user', '[{\"type\":\"text\",\"text\":\"sub\"}]', 1766300002);",
            )
            .unwrap();
        let out = poll(&fx.source("sessions.db"), None);
        let by_id = |id: &str| {
            out.sessions
                .iter()
                .find(|s| s.external_session_id == id)
                .unwrap()
        };
        let (parent, child) = (by_id("20251221_1"), by_id("20251221_2"));
        assert_eq!(child.parent_session_uid.as_ref(), Some(&parent.session_uid));
        assert_eq!(child.parent_link, Some(SessionLink::SubAgent));
        assert_eq!(child.title, None);

        let answer = |id: &str, helper: &str| {
            json!([{"type": "toolResponse", "id": id, "toolResult": {"status": "success", "value": {
                "content": [{"type": "text", "text": "done"}], "_meta": {"subagent_session_id": helper}}}}])
        };
        for (id, helper) in [("m2", "20251221_2"), ("m3", "20251221_9")] {
            fx.message(id, "user", 3, &answer(id, helper), &Value::Null);
        }
        let out = poll(&fx.source("sessions.db"), None);
        let calls = out.events.iter().filter_map(|e| e.tool_call.as_ref());
        let started: Vec<_> = calls
            .map(|c| (c.call_id.as_deref(), c.started_session_uid.as_ref()))
            .collect();
        assert_eq!(
            started,
            [(Some("m2"), Some(&child.session_uid)), (Some("m3"), None)]
        );
    }

    #[test]
    fn old_jsonl_files_read_the_same_in_pieces_and_stop_once_goose_has_imported_them() {
        let fx = Fixture::new();
        let path = fx.dir.path().join("20240101_120000.jsonl");
        let header = json!({"description":"Old run","working_dir":fx.dir.path().join("alpha")});
        let call = json!({"role":"assistant","created":T0 + 1,"content":[{"type":"toolRequest","id":"t1","toolCall":{"status":"success","value":{"name":"developer__shell","arguments":{}}}}]});
        let result = json!({"id":"x3","role":"user","created":T0 + 2,"content":[{"type":"toolResponse","id":"t1","toolResult":{"status":"success","value":[{"type":"text","text":"ok"}]}}]});
        let user = json!({"id":"x1","role":"user","created":T0,"content":[{"type":"text","text":"hello"}]});
        let mut written = String::new();
        let mut checkpoint = None;
        let mut pieces = Vec::new();
        for line in [header, user, call, result] {
            let line = line.to_string();
            let (start, rest) = line.split_at(line.len() / 2);
            for part in [start, rest, "\n"] {
                written.push_str(part);
                std::fs::write(&path, &written).unwrap();
                pieces.extend(fx.read_all("20240101_120000.jsonl", &mut checkpoint));
            }
        }
        std::fs::write(&path, written.trim_end()).unwrap();
        let without_line_break = fx.read_all("20240101_120000.jsonl", &mut None);
        assert_eq!(archived(&pieces), archived(&without_line_break));
        std::fs::write(&path, &written).unwrap();
        let once = fx.read_all("20240101_120000.jsonl", &mut None);
        assert_eq!(archived(&pieces), archived(&once));
        let events = &once[0].events;
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[3].tool_call.as_ref().unwrap().tool_name,
            "developer__shell"
        );
        assert_eq!(once[0].sessions[0].started_at.timestamp(), T0);
        assert_eq!(
            once[0].sessions[0].repo_slug.as_deref(),
            Some("github.com/acme/alpha")
        );

        fx.session("20240101_120000", "Old run", None);
        assert!(
            poll(&fx.source("20240101_120000.jsonl"), None)
                .events
                .is_empty()
        );
    }

    #[test]
    fn a_message_written_right_after_a_look_is_not_missed() {
        let fx = Fixture::new();
        let say = |id: &str, secs: i64| {
            let content = json!([{"type": "text", "text": id}]);
            fx.message(id, "user", secs, &content, &json!({"userVisible": true}));
        };
        say("one", 0);
        let source = fx.source("sessions.db");
        let db = std::fs::File::options()
            .write(true)
            .open(&source.path)
            .unwrap();
        let time = db.metadata().unwrap().modified().unwrap();
        let first = poll(&source, None);
        assert_eq!(first.events.len(), 1);
        say("two", 1);
        db.set_modified(time).unwrap();
        let second = poll(&source, first.next_checkpoint.as_ref());
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].text_body, "two");
    }
}
