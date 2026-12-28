use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tapekeep_schema::{
    EventKind, EventRecord, HarnessKind, SessionLink, SessionUpsert, ToolCallRecord, ToolStatus,
    UsageRecord, blake3_hex, derive_error_fingerprint, derive_event_uid, derive_session_uid,
    token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::opencode::{MAX_RAW_EVENT_BYTES, MAX_SOURCE_BYTES_PER_READ, bounded_json};
use crate::parsers::{compact_preview, exit_code, extract_file_touches, truncate_chars};
use crate::safe_fs::{open_regular_path, resolve_repo_context};
use crate::{DiscoveredSource, HarnessError, PollOutput, SQLITE_MICRO_BATCH_LIMIT};

const HARNESS: HarnessKind = HarnessKind::Cursor;
const REMEMBERED_ROWS: usize = 64;
const REMEMBERED_MESSAGES: usize = 512;
const REMEMBERED_CHATS: usize = 16;
const CHATS_IN_MEMORY: usize = 16;
const LOOK_BACK_FOR_A_TIME: usize = 32;
const FIRST_POSSIBLE_TIME: i64 = 1_577_836_800;
const TEXT_SETTLES_AFTER_SECS: i64 = 30;
const TEXT_IS_OLD_AFTER_SECS: i64 = 60 * 60;
const TOOL_ABANDONED_AFTER_SECS: i64 = 24 * 60 * 60;
const FOLDER_SETTLES_AFTER_SECS: i64 = 30;
const MAX_EVENTS_PER_BUBBLE: i64 = 4;
const EDITED_FILE_SETTLES_AFTER_SECS: i64 = 30;
const EDITED_FILE: &str = "composer.content.";
const EDIT_PREVIEW_CHARS: usize = 300;
const NEWEST_ROWS: usize = 8;
const HEADER_LIST: &str = "composer.composerHeaders";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct ReadState {
    // why: Cursor replaces rows, which moves them to new row numbers and frees the old ones
    recent: Vec<(i64, String)>,
    unfinished: BTreeMap<String, Unfinished>,
    look_again_at: i64,
    sent: VecDeque<String>,
    chats: VecDeque<KnownChat>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Unfinished {
    content_hash: String,
    unchanged_since: i64,
}

// why: these two take a search through many rows or files, so they are looked up once
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct KnownChat {
    id: String,
    earliest_ms: Option<i64>,
    folder: Option<String>,
}

struct Chat {
    id: String,
    title: Option<String>,
    parent: Option<String>,
    branch: Option<String>,
    model: Option<String>,
    repo_slug: Option<String>,
    cwd_hash: Option<String>,
    is_generating: bool,
    has_ended: bool,
    ended_at: Option<DateTime<Utc>>,
    newest_message: Option<DateTime<Utc>>,
    last_change: Option<DateTime<Utc>>,
    listed: Vec<String>,
    order: HashMap<String, usize>,
    started_at: Option<DateTime<Utc>>,
    is_start_told: bool,
}

struct Bubble<'a> {
    id: &'a str,
    data: &'a Value,
    time: Option<DateTime<Utc>>,
    // why: a message without a time belongs right after the last one that has it
    after: Option<(DateTime<Utc>, i64)>,
}

type Fields<'a> = HashMap<String, &'a RawValue>;

pub(crate) fn poll_cursor_db(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (_, ident) = open_regular_path(&source.path, u64::MAX)?;
    let changed_ns = ident.mtime_ns.max(crate::wal_mtime_ns(&source.path));
    let before: ReadState = prev
        .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
        .unwrap_or_default();
    let now = Utc::now();
    let is_due = !before.unfinished.is_empty() && now.timestamp() >= before.look_again_at;
    if !is_due
        && prev.is_some_and(|cp| cp.mtime_ns == changed_ns && cp.size_bytes == ident.size_bytes)
    {
        return Ok(PollOutput {
            waiting: before.unfinished.len(),
            ..PollOutput::default()
        });
    }
    let conn = open(&source.path)?;
    conn.execute_batch("BEGIN;")?;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'cursorDiskKV')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(PollOutput::default());
    }

    let has_just_changed = crate::has_just_changed(changed_ns);
    let mut reader = Reader {
        conn: &conn,
        namespace,
        workspaces: Workspaces::beside(&source.path),
        now,
        waiting_before: before.unfinished,
        waiting: BTreeMap::new(),
        look_again_at: i64::MAX,
        sent: before.sent,
        known: before.chats,
        chats: HashMap::new(),
        listed_headers: None,
        sessions: BTreeMap::new(),
        events: Vec::new(),
        bytes: 0,
        is_full: false,
        seen: HashSet::new(),
        undated: HashSet::new(),
    };

    reader.read_waiting()?;
    let mut recent = still_present(&conn, before.recent)?;
    let has_more = reader.is_full || reader.read_new_rows(&mut recent)?;
    forget_older(&mut recent);

    let waiting = reader.waiting.len();
    let state = ReadState {
        look_again_at: reader.look_again_at,
        unfinished: reader.waiting,
        recent,
        sent: reader.sent,
        chats: reader.known,
    };
    Ok(PollOutput {
        sessions: reader.sessions.into_values().collect(),
        events: reader.events,
        undated: reader.undated,
        next_checkpoint: Some(SourceCheckpoint {
            source_id: source.source_id.clone(),
            harness: HARNESS.as_str().into(),
            path: source.path.display().to_string(),
            dev_id: ident.dev_id,
            inode: ident.inode,
            header_blake3: String::new(),
            byte_offset: 0,
            line_num: 0,
            last_rowid: state.recent.last().map_or(0, |(rowid, _)| *rowid),
            last_updated_ts: 0,
            snapshot_hash: serde_json::to_string(&state).unwrap_or_default(),
            // why: an unchanged file is skipped, so an unfinished read must not look finished
            mtime_ns: if has_more || has_just_changed {
                0
            } else {
                changed_ns
            },
            size_bytes: ident.size_bytes,
        }),
        more: has_more,
        waiting,
        ..PollOutput::default()
    }
    .mark_retelling())
}

fn open(path: &Path) -> Result<Connection, HarnessError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 100;")?;
    Ok(conn)
}

fn with_value<T>(
    conn: &Connection,
    key: &str,
    read: impl FnOnce(&str) -> T,
) -> Result<Option<T>, HarnessError> {
    let mut stmt = conn.prepare_cached("SELECT value FROM cursorDiskKV WHERE key = ?1")?;
    let mut rows = stmt.query([key])?;
    Ok(match rows.next()? {
        Some(row) => text_in(row, 0)?.map(read),
        None => None,
    })
}

// why: a value can be many megabytes, so it is used where SQLite has it and never copied
fn text_in<'a>(row: &'a Row<'_>, column: usize) -> Result<Option<&'a str>, HarnessError> {
    let bytes = match row.get_ref(column)? {
        rusqlite::types::ValueRef::Text(b) | rusqlite::types::ValueRef::Blob(b) => b,
        _ => return Ok(None),
    };
    Ok(std::str::from_utf8(bytes).ok())
}

fn fields(raw: &str) -> Fields<'_> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn field(fields: &Fields<'_>, name: &str) -> Value {
    fields
        .get(name)
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or(Value::Null)
}

fn items<'a>(list: Option<&&'a RawValue>) -> Vec<&'a RawValue> {
    list.and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or_default()
}

// why: this field only points into Cursor's own store and lists every file of the chat so far, also private ones
fn read_message(raw: &str) -> Option<Value> {
    let mut message: Value = serde_json::from_str(raw).ok()?;
    if let Some(fields) = message.as_object_mut() {
        fields.remove("conversationState");
    }
    Some(message)
}

// why: older rows are kept further and further apart, so that a rewritten chat costs a short step back
fn forget_older(recent: &mut Vec<(i64, String)>) {
    let Some((newest, _)) = recent.last().cloned() else {
        return;
    };
    let older = recent.len().saturating_sub(REMEMBERED_ROWS);
    let mut distance = newest - recent[older].0;
    let mut keep = vec![true; recent.len()];
    for at in (0..older).rev() {
        keep[at] = newest - recent[at].0 >= distance.saturating_mul(2);
        if keep[at] {
            distance = newest - recent[at].0;
        }
    }
    let mut keep = keep.into_iter();
    recent.retain(|_| keep.next().unwrap_or(true));
}

fn still_present(
    conn: &Connection,
    mut recent: Vec<(i64, String)>,
) -> Result<Vec<(i64, String)>, HarnessError> {
    let mut stmt = conn.prepare("SELECT CAST(key AS TEXT) FROM cursorDiskKV WHERE rowid = ?1")?;
    while let Some((rowid, key)) = recent.last() {
        let found: Option<Option<String>> = stmt.query_row([rowid], |r| r.get(0)).optional()?;
        if found.flatten().as_ref() == Some(key) {
            break;
        }
        recent.pop();
    }
    Ok(recent)
}

struct Reader<'a> {
    conn: &'a Connection,
    namespace: &'a str,
    workspaces: Workspaces,
    now: DateTime<Utc>,
    waiting_before: BTreeMap<String, Unfinished>,
    waiting: BTreeMap<String, Unfinished>,
    look_again_at: i64,
    sent: VecDeque<String>,
    known: VecDeque<KnownChat>,
    chats: HashMap<String, Chat>,
    listed_headers: Option<HashMap<String, String>>,
    sessions: BTreeMap<String, SessionUpsert>,
    events: Vec<EventRecord>,
    bytes: usize,
    is_full: bool,
    seen: HashSet<String>,
    undated: HashSet<String>,
}

impl Reader<'_> {
    fn read_waiting(&mut self) -> Result<(), HarnessError> {
        let conn = self.conn;
        let mut rows: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        for key in self.waiting_before.keys() {
            let (row, inside) = key.split_once('\n').unwrap_or((key, ""));
            rows.entry(row.to_string())
                .or_default()
                .insert(inside.to_string());
        }
        for (key, inside) in &rows {
            let only = (!inside.contains("")).then_some(inside);
            with_value(conn, key, |raw| self.read_row(key, raw, only))?.transpose()?;
        }
        Ok(())
    }

    fn read_new_rows(&mut self, recent: &mut Vec<(i64, String)>) -> Result<bool, HarnessError> {
        let conn = self.conn;
        let after = recent.last().map_or(0, |(rowid, _)| *rowid);
        let mut stmt = conn.prepare(
            "SELECT rowid, key, value FROM cursorDiskKV
             WHERE rowid > ?1 AND (key LIKE 'bubbleId:%' OR key LIKE 'composerData:%')
             ORDER BY rowid LIMIT ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![after, SQLITE_MICRO_BATCH_LIMIT])?;
        let mut read = 0;
        while let Some(r) = rows.next()? {
            let key: String = r.get(1)?;
            if let Some(raw) = text_in(r, 2)? {
                self.read_row(&key, raw, None)?;
            }
            recent.push((r.get(0)?, key));
            read += 1;
            if self.is_full {
                return Ok(true);
            }
        }
        if read >= SQLITE_MICRO_BATCH_LIMIT {
            return Ok(true);
        }
        // why: Cursor also keeps large rows of other kinds here; the next look starts after them
        let newest: Option<(i64, Option<String>)> = conn
            .prepare(
                "SELECT rowid, CAST(key AS TEXT) FROM cursorDiskKV ORDER BY rowid DESC LIMIT 1",
            )?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((rowid, Some(key))) = newest
            && recent.last().is_none_or(|(last, _)| rowid > *last)
        {
            recent.push((rowid, key));
        }
        Ok(false)
    }

    fn read_row(
        &mut self,
        key: &str,
        raw: &str,
        only: Option<&HashSet<String>>,
    ) -> Result<(), HarnessError> {
        if let Some(chat_id) = key.strip_prefix("composerData:") {
            // why: old Cursor versions kept the whole conversation inside this row
            let row = fields(raw);
            let mut last_time = None;
            for (i, raw) in items(row.get("conversation")).iter().enumerate() {
                let number = i.to_string();
                let id = field(&fields(raw.get()), "bubbleId");
                let id = id.as_str().unwrap_or(&number);
                let time = time_in(raw.get(), self.now);
                last_time = match (time, last_time) {
                    (Some(t), _) => Some((t, 0)),
                    (None, Some((t, steps))) => Some((t, steps + 1)),
                    (None, None) => None,
                };
                if only.is_some_and(|only| !only.contains(id)) {
                    continue;
                }
                let Some(data) = read_message(raw.get()) else {
                    continue;
                };
                let bubble = Bubble {
                    id,
                    data: &data,
                    time,
                    after: last_time,
                };
                self.read_bubble(&format!("{key}\n{id}"), raw.get(), chat_id, bubble)?;
            }
        } else if let Some((chat_id, id)) = key
            .strip_prefix("bubbleId:")
            .and_then(|rest| rest.split_once(':'))
            && let Some(data) = read_message(raw)
        {
            let bubble = Bubble {
                id,
                data: &data,
                time: bubble_time(&data, self.now),
                after: None,
            };
            self.read_bubble(key, raw, chat_id, bubble)?;
        }
        Ok(())
    }

    fn read_bubble(
        &mut self,
        key: &str,
        raw: &str,
        chat_id: &str,
        mut bubble: Bubble<'_>,
    ) -> Result<(), HarnessError> {
        if !self.seen.insert(key.to_string()) {
            return Ok(());
        }
        let hash = blake3_hex(raw.as_bytes())[..16].to_string();
        let copy = blake3_hex(format!("{key}\n{hash}").as_bytes())[..16].to_string();
        if self.sent.contains(&copy) {
            return Ok(());
        }
        let now = self.now.timestamp();
        let unchanged_since = self
            .waiting_before
            .get(key)
            .filter(|w| w.content_hash == hash)
            .map_or(now, |w| w.unchanged_since);
        let unfinished = Unfinished {
            content_hash: hash,
            unchanged_since,
        };
        if self.is_full {
            self.waiting.insert(key.to_string(), unfinished);
            return Ok(());
        }
        if !self.chats.contains_key(chat_id) {
            if self.chats.len() >= CHATS_IN_MEMORY {
                self.chats.clear();
            }
            let chat = self.read_chat(chat_id)?;
            self.chats.insert(chat_id.to_string(), chat);
        }
        let chat = &self.chats[chat_id];
        let edit = self.read_edit(&bubble.data["toolFormerData"])?;
        let ready_at = folder_settles_at(chat, now)
            .max(settles_at(chat, &bubble, unchanged_since))
            .max(edit_settles_at(&edit, &bubble, unchanged_since));
        if ready_at > now {
            self.look_again_at = self.look_again_at.min(ready_at);
            self.waiting.insert(key.to_string(), unfinished);
            return Ok(());
        }
        if bubble.time.is_none() && bubble.after.is_none() {
            bubble.after = self.last_time_before(chat, bubble.id)?;
        }
        let session = self.session(chat, &bubble);
        let is_start_told = chat.is_start_told;
        let events = bubble_events(&session, chat, &bubble, &edit);
        self.sent.push_back(copy);
        if self.sent.len() > REMEMBERED_MESSAGES {
            self.sent.pop_front();
        }
        if !events.is_empty() {
            self.bytes += events
                .iter()
                .map(|e| e.raw_verbatim_json.len() + e.text_body.len())
                .sum::<usize>();
            self.is_full = self.bytes >= MAX_SOURCE_BYTES_PER_READ;
            if bubble.time.is_none() {
                let uids = events.iter().map(|e| e.event_uid.clone());
                self.undated.extend(uids);
            }
            if !is_start_told {
                self.undated.insert(session.session_uid.clone());
            }
            self.sessions.insert(session.session_uid.clone(), session);
            self.events.extend(events);
        }
        Ok(())
    }

    fn read_edit(&self, tool: &Value) -> Result<Edit, HarnessError> {
        let is_file = |id: &String| id.starts_with(EDITED_FILE);
        let ids: EditedFiles = result_of(tool);
        let Some(after) = ids.after.filter(is_file) else {
            return Ok(Edit::None);
        };
        let found = with_value(self.conn, &after, |after| {
            match ids.before.filter(is_file) {
                Some(before) => with_value(self.conn, &before, |before| changed(before, after)),
                None => Ok(Some(changed("", after))),
            }
        })?;
        Ok(match found.transpose()?.flatten() {
            Some(change) => Edit::Changed(change),
            None => Edit::NotStoredYet,
        })
    }

    fn last_time_before(
        &self,
        chat: &Chat,
        id: &str,
    ) -> Result<Option<(DateTime<Utc>, i64)>, HarnessError> {
        let at = chat.order.get(id).copied().unwrap_or(0);
        let earlier = chat.listed[..at].iter().rev().take(LOOK_BACK_FOR_A_TIME);
        for (steps, id) in (1..).zip(earlier) {
            if let Some(time) = self.time_of(&format!("bubbleId:{}:{id}", chat.id))? {
                return Ok(Some((time, steps)));
            }
        }
        Ok(None)
    }

    fn time_of(&self, key: &str) -> Result<Option<DateTime<Utc>>, HarnessError> {
        Ok(with_value(self.conn, key, |raw| time_in(raw, self.now))?.flatten())
    }

    fn read_chat(&mut self, id: &str) -> Result<Chat, HarnessError> {
        // why: Cursor 3.x keeps some of a chat's details, such as its folder, only in this header
        let header = self.read_header(id)?;
        let header = fields(&header);
        let conn = self.conn;
        let key = format!("composerData:{id}");
        let mut chat = match with_value(conn, &key, |raw| self.describe(id, &fields(raw), &header))?
        {
            Some(chat) => chat?,
            None => self.describe(id, &Fields::new(), &header)?,
        };
        if chat.listed.is_empty() {
            chat.newest_message = self.newest_message(id)?;
        }
        Ok(chat)
    }

    fn newest_message(&self, id: &str) -> Result<Option<DateTime<Utc>>, HarnessError> {
        let keys: Vec<String> = self
            .conn
            .prepare_cached(
                "SELECT key FROM cursorDiskKV WHERE key >= ?1 AND key < ?2
                 ORDER BY rowid DESC LIMIT ?3",
            )?
            .query_map(
                (
                    format!("bubbleId:{id}:"),
                    format!("bubbleId:{id};"),
                    NEWEST_ROWS as i64,
                ),
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        let mut newest = None;
        for key in keys {
            newest = newest.max(self.time_of(&key)?);
        }
        Ok(newest)
    }

    fn describe(
        &mut self,
        id: &str,
        row: &Fields<'_>,
        header: &Fields<'_>,
    ) -> Result<Chat, HarnessError> {
        let detail = |name: &str| {
            let own = field(row, name);
            let is_missing = match &own {
                Value::Null => true,
                Value::String(s) => s.trim().is_empty(),
                Value::Array(a) => a.is_empty(),
                _ => false,
            };
            if is_missing { field(header, name) } else { own }
        };
        let mut listed = bubble_ids(row.get("fullConversationHeadersOnly"));
        if listed.is_empty() {
            listed = self.listed_in_chunks(id)?;
        }
        let inline = items(row.get("conversation"));
        let mut known: HashSet<String> = listed.iter().cloned().collect();
        listed.extend(
            bubble_ids(row.get("conversation"))
                .into_iter()
                .filter(|id| known.insert(id.clone())),
        );
        let first_message = match (listed.first(), inline.first()) {
            (Some(first), _) => self.time_of(&format!("bubbleId:{id}:{first}"))?,
            (None, None) => self.earliest_message(id)?,
            (None, Some(_)) => None,
        };
        let first_message =
            first_message.or_else(|| inline.first().and_then(|raw| time_in(raw.get(), self.now)));
        let workspace = detail("workspaceIdentifier");
        let repos = detail("trackedGitRepos");
        let folder = uri_folder(&workspace["uri"])
            .or_else(|| {
                let repo = repos[0]["repoPath"].as_str()?;
                Some(repo.to_string()).filter(|f| !f.is_empty())
            })
            .or_else(|| self.workspaces.folder_with_id(workspace["id"].as_str()?))
            .or_else(|| self.folder_listed_elsewhere(id));
        let text = |v: &Value| v.as_str().map(str::to_string);
        // why: the chat's own creation time can be weeks away from its first message
        let told_start = first_message.or_else(|| plausible_time(&detail("createdAt"), self.now));
        let started_at = told_start.or_else(|| plausible_time(&detail("lastUpdatedAt"), self.now));
        Ok(Chat {
            id: id.to_string(),
            title: text(&detail("name")).filter(|t| !t.trim().is_empty()),
            parent: text(&detail("subagentInfo")["parentComposerId"]),
            branch: text(&repos[0]["branches"][0]["branchName"]),
            model: text(&field(row, "modelConfig")["modelName"]),
            repo_slug: folder
                .as_deref()
                .and_then(|f| resolve_repo_context(Path::new(f)))
                .and_then(|r| r.repo_slug),
            cwd_hash: folder.map(|f| blake3_hex(f.as_bytes())[..16].to_string()),
            is_generating: field(row, "status") == "generating",
            has_ended: ["completed", "aborted"]
                .iter()
                .any(|s| field(row, "status") == *s),
            ended_at: plausible_time(&detail("conversationCheckpointLastUpdatedAt"), self.now),
            newest_message: None,
            last_change: plausible_time(&detail("lastUpdatedAt"), self.now),
            started_at,
            is_start_told: told_start.is_some(),
            order: listed
                .iter()
                .enumerate()
                .map(|(i, id)| (id.clone(), i))
                .collect(),
            listed,
        })
    }

    fn read_header(&mut self, id: &str) -> Result<String, HarnessError> {
        if has_columns(self.conn, "composerHeaders", ["composerId", "value"])? {
            let raw: Option<Option<String>> = self
                .conn
                .prepare_cached(
                    "SELECT CAST(value AS TEXT) FROM composerHeaders WHERE composerId = ?1",
                )?
                .query_row([id], |r| r.get(0))
                .optional()?;
            if let Some(header) = raw.flatten().filter(|raw| !fields(raw).is_empty()) {
                return Ok(header);
            }
        }
        // why: before it had that table, Cursor kept all headers in one list
        if self.listed_headers.is_none() {
            let mut listed = HashMap::new();
            if has_columns(self.conn, "ItemTable", ["key", "value"])? {
                chat_list(self.conn, &[HEADER_LIST], |id, raw| {
                    listed.insert(id, raw.to_string());
                })?;
            }
            self.listed_headers = Some(listed);
        }
        let listed = self.listed_headers.as_ref().and_then(|l| l.get(id));
        Ok(listed.cloned().unwrap_or_default())
    }

    // why: newer Cursor versions move the message list out of a long chat's own row
    fn listed_in_chunks(&self, id: &str) -> Result<Vec<String>, HarnessError> {
        let mut listed = Vec::new();
        self.each_under(&format!("composerConvHeaders:{id}:"), |raw| {
            listed.extend(bubble_ids(serde_json::from_str(raw).ok().as_ref()));
        })?;
        Ok(listed)
    }

    fn earliest_message(&mut self, id: &str) -> Result<Option<DateTime<Utc>>, HarnessError> {
        let known = self.known.iter().find(|c| c.id == id);
        if let Some(ms) = known.and_then(|c| c.earliest_ms) {
            return Ok(DateTime::from_timestamp_millis(ms));
        }
        let mut earliest: Option<DateTime<Utc>> = None;
        self.each_under(&format!("bubbleId:{id}:"), |raw| {
            let time = time_in(raw, self.now);
            earliest = [earliest, time].into_iter().flatten().min();
        })?;
        if let Some(time) = earliest {
            self.remember(id).earliest_ms = Some(time.timestamp_millis());
        }
        Ok(earliest)
    }

    fn folder_listed_elsewhere(&mut self, id: &str) -> Option<String> {
        let known = self.known.iter().find(|c| c.id == id);
        if let Some(folder) = known.and_then(|c| c.folder.clone()) {
            return Some(folder);
        }
        let folder = self.workspaces.folder_of(id)?;
        self.remember(id).folder = Some(folder.clone());
        Some(folder)
    }

    fn remember(&mut self, id: &str) -> &mut KnownChat {
        let at = self.known.iter().position(|c| c.id == id);
        let chat = at.and_then(|at| self.known.remove(at));
        if self.known.len() >= REMEMBERED_CHATS {
            self.known.pop_back();
        }
        self.known.push_front(chat.unwrap_or_else(|| KnownChat {
            id: id.to_string(),
            ..KnownChat::default()
        }));
        &mut self.known[0]
    }

    fn each_under(&self, prefix: &str, mut read: impl FnMut(&str)) -> Result<(), HarnessError> {
        let end = format!("{};", prefix.trim_end_matches(':'));
        let mut stmt = self.conn.prepare_cached(
            "SELECT value FROM cursorDiskKV WHERE key >= ?1 AND key < ?2 ORDER BY key",
        )?;
        let mut rows = stmt.query([prefix, &end])?;
        while let Some(r) = rows.next()? {
            if let Some(raw) = text_in(r, 0)? {
                read(raw);
            }
        }
        Ok(())
    }

    fn session(&self, chat: &Chat, bubble: &Bubble<'_>) -> SessionUpsert {
        let uid = |id: &str| derive_session_uid(self.namespace, HARNESS, id);
        SessionUpsert {
            session_uid: uid(&chat.id),
            harness: HARNESS,
            external_session_id: chat.id.clone(),
            parent_session_uid: chat.parent.as_deref().map(uid),
            parent_link: chat.parent.as_ref().map(|_| SessionLink::SubAgent),
            parent_call_id: None,
            title: chat.title.clone(),
            repo_slug: chat.repo_slug.clone(),
            git_branch: chat.branch.clone(),
            cwd_hash: chat.cwd_hash.clone(),
            primary_model: chat.model.clone().or_else(|| {
                let own = bubble.data["modelInfo"]["modelName"].as_str();
                own.map(str::to_string)
            }),
            visibility: None,
            title_from_tool: false,
            started_at: chat.started_at.or(bubble.time).unwrap_or(self.now),
        }
    }
}

fn has_columns(conn: &Connection, table: &str, names: [&str; 2]) -> Result<bool, HarnessError> {
    let found: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name IN (?2, ?3)")?
        .query_row([table, names[0], names[1]], |r| r.get(0))?;
    Ok(found == 2)
}

fn chat_list(
    conn: &Connection,
    keys: &[&str],
    mut found: impl FnMut(String, &str),
) -> Result<(), HarnessError> {
    let mut stmt = conn.prepare_cached("SELECT value FROM ItemTable WHERE key = ?1")?;
    for key in keys {
        let mut rows = stmt.query([key])?;
        let Some(row) = rows.next()? else {
            continue;
        };
        for raw in items(fields(text_in(row, 0)?.unwrap_or("")).get("allComposers")) {
            if let Some(id) = field(&fields(raw.get()), "composerId").as_str() {
                found(id.to_string(), raw.get());
            }
        }
    }
    Ok(())
}

fn uri_folder(uri: &Value) -> Option<String> {
    let filled = |key: &str| uri[key].as_str().filter(|s| !s.is_empty());
    // why: Cursor writes `fsPath` only if something has asked for it before, but always `path`
    let path = filled("fsPath").or_else(|| {
        let path = filled("path").filter(|_| uri["scheme"] == "file")?;
        let drive = path.strip_prefix('/');
        let drive = drive.filter(|p| p.as_bytes().get(1) == Some(&b':'));
        Some(drive.unwrap_or(path))
    })?;
    Some(path.to_string())
}

// why: the first upload decides which repo a chat belongs to
fn folder_settles_at(chat: &Chat, now: i64) -> i64 {
    match chat.started_at.map(|t| t.timestamp()) {
        Some(start) if chat.cwd_hash.is_none() && start <= now => start + FOLDER_SETTLES_AFTER_SECS,
        _ => 0,
    }
}

fn bubble_ids(list: Option<&&RawValue>) -> Vec<String> {
    let ids = items(list).into_iter().map(|b| {
        let id = field(&fields(b.get()), "bubbleId");
        id.as_str().map(str::to_string)
    });
    ids.flatten().collect()
}

// why: Cursor sometimes writes the time since it was started, which is no date
fn plausible_time(value: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let time = match value {
        Value::String(s) => DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc),
        Value::Number(n) => {
            let whole = n.to_string();
            DateTime::from_timestamp_millis(whole.split('.').next()?.parse().ok()?)?
        }
        _ => return None,
    };
    let is_possible = time.timestamp() >= FIRST_POSSIBLE_TIME
        && time.signed_duration_since(now) <= chrono::Duration::days(1);
    is_possible.then_some(time)
}

fn bubble_time(bubble: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    plausible_time(&bubble["createdAt"], now)
        .or_else(|| plausible_time(&bubble["timingInfo"]["clientStartTime"], now))
}

fn time_in(raw: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let bubble = fields(raw);
    plausible_time(&field(&bubble, "createdAt"), now)
        .or_else(|| plausible_time(&field(&bubble, "timingInfo")["clientStartTime"], now))
}

fn tool_status(tool: &Value) -> Option<ToolStatus> {
    match tool["status"].as_str()? {
        "completed" => Some(ToolStatus::Ok),
        "error" => Some(ToolStatus::Error),
        "cancelled" | "rejected" => Some(ToolStatus::Denied),
        _ => None,
    }
}

// why: the archive keeps the first copy of an event, so a reply still being written has to wait
fn settles_at(chat: &Chat, bubble: &Bubble<'_>, unchanged_since: i64) -> i64 {
    if bubble.data["type"].as_i64() == Some(1) {
        return 0;
    }
    let written = bubble.time.or(chat.last_change);
    let written = written.map_or(unchanged_since, |t| t.timestamp());
    if bubble.data["toolFormerData"].is_object() {
        return match tool_status(&bubble.data["toolFormerData"]) {
            Some(_) => 0,
            None => written.min(unchanged_since) + TOOL_ABANDONED_AFTER_SECS,
        };
    }
    let is_followed = match chat.order.get(bubble.id) {
        Some(at) => at + 1 < chat.order.len(),
        None => bubble.time.is_some() && bubble.time < chat.newest_message,
    };
    // why: while a new reply is being written, the chat can still say how the one before it ended
    let is_from_before = chat.ended_at.is_some() && bubble.time > chat.ended_at;
    if is_followed || (chat.has_ended && !is_from_before) {
        return 0;
    }
    let is_old_at = written + TEXT_IS_OLD_AFTER_SECS;
    if chat.is_generating {
        is_old_at
    } else {
        is_old_at.min(unchanged_since + TEXT_SETTLES_AFTER_SECS)
    }
}

fn edit_settles_at(edit: &Edit, bubble: &Bubble<'_>, unchanged_since: i64) -> i64 {
    match edit {
        // why: Cursor can write the file's text after the call, or clear it away much later
        Edit::NotStoredYet => {
            let written = bubble.time.map_or(unchanged_since, |t| t.timestamp());
            written.min(unchanged_since) + EDITED_FILE_SETTLES_AFTER_SECS
        }
        Edit::None | Edit::Changed(_) => 0,
    }
}

fn bubble_events(
    session: &SessionUpsert,
    chat: &Chat,
    bubble: &Bubble<'_>,
    edit: &Edit,
) -> Vec<EventRecord> {
    let data = bubble.data;
    let started_at = session.started_at;
    let position = chat.order.get(bubble.id).copied().unwrap_or(0);
    let position = i64::try_from(position).unwrap_or(0);
    let (first_seq, at) = match (bubble.time, bubble.after) {
        (Some(t), _) => ((t - started_at).num_milliseconds(), t),
        (None, Some((t, steps))) => (
            (t - started_at)
                .num_milliseconds()
                .saturating_add(steps * MAX_EVENTS_PER_BUBBLE),
            t,
        ),
        (None, None) => (position, started_at),
    };
    let mut out = BubbleEvents {
        session_uid: &session.session_uid,
        bubble_id: bubble.id,
        data,
        first_seq,
        at,
        model: data["modelInfo"]["modelName"]
            .as_str()
            .map(str::to_string)
            .or_else(|| session.primary_model.clone()),
        events: Vec::new(),
    };
    let is_user = data["type"].as_i64() == Some(1);
    if is_user {
        out.model = None;
    }
    if let Some(thought) = said(&data["thinking"]["text"]) {
        out.push(":thinking", EventKind::Thinking, "assistant", thought);
    }
    if let Some(text) = said(&data["text"]).or_else(|| said(&data["rawText"])) {
        let (kind, role) = if is_user {
            (EventKind::UserMsg, "user")
        } else {
            (EventKind::AssistantMsg, "assistant")
        };
        out.push("", kind, role, text);
    }
    if data["toolFormerData"]["name"].is_string() {
        out.push_tool(&data["toolFormerData"], edit);
    }
    if let Some(shown) = shown_error(&data["errorDetails"]) {
        out.push(":error", EventKind::Error, "system", shown);
    }
    out.attach_tokens(&data["tokenCount"]);
    out.events
}

fn said(text: &Value) -> Option<String> {
    text.as_str()
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string)
}

fn shown_error(error: &Value) -> Option<String> {
    let shown = &error["error"]["details"];
    let lines: Vec<String> = [&shown["title"], &shown["detail"]]
        .into_iter()
        .filter_map(said)
        .collect();
    if lines.is_empty() {
        said(&error["message"])
    } else {
        Some(lines.join("\n"))
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CommandResult {
    #[serde(rename = "exitCodeV2")]
    exit_code: Value,
    #[serde(rename = "exitCode")]
    other_exit_code: Value,
    rejected: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct EditedFiles {
    #[serde(rename = "beforeContentId")]
    before: Option<String>,
    #[serde(rename = "afterContentId")]
    after: Option<String>,
}

enum Edit {
    None,
    NotStoredYet,
    Changed(Change),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Change {
    Created {
        contents: String,
    },
    Replaced {
        old_string: String,
        new_string: String,
    },
}

fn result_of<T: Default + serde::de::DeserializeOwned>(tool: &Value) -> T {
    let result = match &tool["result"] {
        Value::String(json) => serde_json::from_str(json).ok(),
        Value::Object(_) => T::deserialize(&tool["result"]).ok(),
        _ => None,
    };
    result.unwrap_or_default()
}

// why: Cursor keeps the whole file before and after, so leave out the lines that stayed the same
fn changed(before: &str, after: &str) -> Change {
    if before.is_empty() {
        return Change::Created {
            contents: after.to_string(),
        };
    }
    let lines = |text| str::split_inclusive(text, '\n');
    let same = |(a, b): &(&str, &str)| a == b;
    let start: usize = lines(before)
        .zip(lines(after))
        .take_while(same)
        .map(|(line, _)| line.len())
        .sum();
    let (before, after) = (&before[start..], &after[start..]);
    let end: usize = lines(before)
        .rev()
        .zip(lines(after).rev())
        .take_while(same)
        .map(|(line, _)| line.len())
        .sum();
    Change::Replaced {
        old_string: before[..before.len() - end].to_string(),
        new_string: after[..after.len() - end].to_string(),
    }
}

impl Change {
    fn preview(&self) -> Self {
        match self {
            Self::Created { contents } => Self::Created {
                contents: truncate_chars(contents, EDIT_PREVIEW_CHARS),
            },
            Self::Replaced {
                old_string,
                new_string,
            } => Self::Replaced {
                old_string: truncate_chars(old_string, EDIT_PREVIEW_CHARS / 2),
                new_string: truncate_chars(new_string, EDIT_PREVIEW_CHARS / 2),
            },
        }
    }
}

struct BubbleEvents<'a> {
    session_uid: &'a str,
    bubble_id: &'a str,
    data: &'a Value,
    first_seq: i64,
    at: DateTime<Utc>,
    model: Option<String>,
    events: Vec<EventRecord>,
}

impl BubbleEvents<'_> {
    fn push(
        &mut self,
        suffix: &str,
        kind: EventKind,
        role: &str,
        text: String,
    ) -> &mut EventRecord {
        let position = self.events.len();
        let raw = if position == 0 {
            let whole = format!("{{\"bubble\":{}}}", self.data);
            if whole.len() <= MAX_RAW_EVENT_BYTES {
                whole
            } else {
                bounded_json(json!({"bubble": self.data}))
            }
        } else {
            json!({"bubble_id": self.bubble_id}).to_string()
        };
        self.events.push(EventRecord {
            event_uid: derive_event_uid(
                self.session_uid,
                &format!("bubble:{}{suffix}", self.bubble_id),
            ),
            session_uid: self.session_uid.to_string(),
            seq_num: self.first_seq.saturating_add(position as i64),
            parent_event_uid: None,
            event_kind: kind,
            role: Some(role.into()),
            model: self.model.clone(),
            occurred_at: self.at,
            text_body: text,
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: raw,
        });
        &mut self.events[position]
    }

    fn push_tool(&mut self, tool: &Value, edit: &Edit) {
        let name = tool["name"].as_str().unwrap_or("unknown");
        let mut args = [&tool["rawArgs"], &tool["params"]]
            .into_iter()
            .find_map(|a| match a {
                Value::String(s) if !s.is_empty() => {
                    Some(serde_json::from_str(s).unwrap_or_else(|_| a.clone()))
                }
                Value::Object(_) => Some(a.clone()),
                _ => None,
            })
            .unwrap_or(Value::Null);
        let status = tool_status(tool);
        let record = |status| ToolCallRecord {
            started_session_uid: None,
            call_id: tool["toolCallId"].as_str().map(str::to_string),
            tool_name: name.to_string(),
            status,
            exit_code: None,
            duration_ms: None,
            error_fingerprint: None,
            error_summary: None,
        };
        if let (Edit::Changed(change), Value::Object(args)) = (edit, &mut args)
            && let Ok(Value::Object(change)) = serde_json::to_value(change.preview())
        {
            args.extend(change);
        }
        let text = format!("{name}({})", compact_preview(&args, 512));
        let is_first = self.events.is_empty();
        let (data, bubble_id) = (self.data, self.bubble_id);
        let call = self.push(":tool", EventKind::ToolCall, "assistant", text);
        if let Edit::Changed(change) = edit {
            call.raw_verbatim_json = bounded_json(if is_first {
                json!({"bubble": data, "edit": change})
            } else {
                json!({"bubble_id": bubble_id, "edit": change})
            });
        }
        extract_file_touches(name, &args, &mut call.files_touched);
        call.tool_call = Some(record(
            status.map_or(ToolStatus::Unknown, |_| ToolStatus::Ok),
        ));

        let Some(status) = status else {
            return;
        };
        let output = match (&tool["result"], &tool["error"]) {
            (Value::Null, Value::Null) => String::new(),
            (Value::Null, found) | (found, _) => found
                .as_str()
                .map_or_else(|| found.to_string(), str::to_string),
        };
        let ended: CommandResult = result_of(tool);
        let exit_code = exit_code(&ended.exit_code).or_else(|| exit_code(&ended.other_exit_code));
        let status = match status {
            // why: for Cursor, a command that failed or that the person refused is completed too
            ToolStatus::Ok if ended.rejected == Some(true) => ToolStatus::Denied,
            ToolStatus::Ok if exit_code.is_some_and(|code| code != 0) => ToolStatus::Error,
            _ => status,
        };
        let mut result = record(status);
        result.exit_code = exit_code;
        let mut kind = EventKind::ToolResult;
        if status == ToolStatus::Error {
            kind = EventKind::Error;
            let summary = truncate_chars(&output, 400);
            result.error_fingerprint = Some(derive_error_fingerprint(name, &summary));
            result.error_summary = Some(summary);
        }
        self.push(":tool:result", kind, "tool", output).tool_call = Some(result);
    }

    fn attach_tokens(&mut self, count: &Value) {
        let tokens = |key: &str| token_count(count[key].as_i64());
        let usage = UsageRecord {
            dedup_key: format!("cursor:{}:{}", self.session_uid, self.bubble_id),
            input_tokens: tokens("inputTokens"),
            output_tokens: tokens("outputTokens"),
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        };
        if usage.input_tokens == 0 && usage.output_tokens == 0 {
            return;
        }
        if self.events.is_empty() {
            self.push(":usage", EventKind::Usage, "assistant", String::new());
        }
        self.events[0].usage = Some(usage);
    }
}

struct Workspaces {
    storage: Option<PathBuf>,
    folders: Option<HashMap<String, String>>,
}

impl Workspaces {
    fn beside(db: &Path) -> Self {
        Self {
            storage: db
                .parent()
                .filter(|dir| dir.file_name().is_some_and(|n| n == "globalStorage"))
                .map(|dir| dir.with_file_name("workspaceStorage")),
            folders: None,
        }
    }

    fn folder_with_id(&self, id: &str) -> Option<String> {
        let is_plain = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        workspace_folder(&self.storage.as_deref().filter(|_| is_plain)?.join(id))
    }

    // why: older chats don't name their folder; Cursor lists them in each workspace's own database
    fn folder_of(&mut self, chat_id: &str) -> Option<String> {
        let storage = self.storage.clone();
        self.folders
            .get_or_insert_with(|| {
                storage
                    .as_deref()
                    .map(workspace_folders)
                    .unwrap_or_default()
            })
            .get(chat_id)
            .cloned()
    }
}

fn workspace_folders(storage: &Path) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for dir in std::fs::read_dir(storage).into_iter().flatten().flatten() {
        let Some(folder) = workspace_folder(&dir.path()) else {
            continue;
        };
        for id in workspace_chats(&dir.path().join("state.vscdb")).unwrap_or_default() {
            found.insert(id, folder.clone());
        }
    }
    found
}

fn workspace_folder(dir: &Path) -> Option<String> {
    let (mut file, _) = open_regular_path(&dir.join("workspace.json"), 256 * 1024).ok()?;
    let mut raw = String::new();
    file.read_to_string(&mut raw).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let path = crate::decode_file_uri_to_path(val["folder"].as_str()?)?;
    Some(path.to_string_lossy().into_owned())
}

fn workspace_chats(db: &Path) -> Result<HashSet<String>, HarnessError> {
    open_regular_path(db, u64::MAX)?;
    let conn = open(db)?;
    let mut chats = HashSet::new();
    chat_list(&conn, &["composer.composerData", HEADER_LIST], |id, _| {
        chats.insert(id);
    })?;
    Ok(chats)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use crate::AdapterTier;
    use tempfile::{TempDir, tempdir};

    const T0: i64 = 1_766_300_000;

    struct Fixture {
        dir: TempDir,
        conn: Connection,
        checkpoint: Option<SourceCheckpoint>,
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
            std::fs::create_dir_all(dir.path().join("User/globalStorage")).unwrap();
            let conn = Connection::open(dir.path().join("User/globalStorage/state.vscdb")).unwrap();
            conn.execute_batch(
                "PRAGMA synchronous = OFF;
                 CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
            )
            .unwrap();
            Self {
                dir,
                conn,
                checkpoint: None,
            }
        }

        fn folder(&self) -> String {
            self.dir.path().join("alpha").to_str().unwrap().to_string()
        }

        fn put_text(&self, key: &str, text: &str) {
            self.conn
                .execute("INSERT INTO cursorDiskKV VALUES (?1, ?2)", [key, text])
                .unwrap();
        }

        fn put(&self, key: &str, value: &Value) {
            self.put_text(key, &value.to_string());
        }

        fn chat(&self, bubbles: &[&str], more: &Value) {
            let listed: Vec<_> = bubbles.iter().map(|b| json!({"bubbleId": b})).collect();
            let mut data = json!({
                "composerId": "c1", "name": "Fix the parser", "createdAt": (T0 - 900_000) * 1000,
                "modelConfig": {"modelName": "cursor-m"}, "fullConversationHeadersOnly": listed,
                "workspaceIdentifier": {"uri": {"fsPath": self.folder()}},
            });
            for (k, v) in more.as_object().into_iter().flatten() {
                data[k] = v.clone();
            }
            self.put("composerData:c1", &data);
        }

        fn poll(&mut self) -> PollOutput {
            let source = DiscoveredSource {
                source_id: "cursor:test".into(),
                harness: HARNESS,
                tier: AdapterTier::Tier1Verified,
                path: self.dir.path().join("User/globalStorage/state.vscdb"),
                size_bytes: 0,
                note: String::new(),
                repo_slug: None,
            };
            let out = poll_cursor_db("team", &source, self.checkpoint.as_ref()).unwrap();
            assert!(!out.more || out.next_checkpoint.as_ref() != self.checkpoint.as_ref());
            self.checkpoint = out.next_checkpoint.clone().or(self.checkpoint.take());
            out
        }

        fn wait(&mut self, secs: i64) {
            let cp = self.checkpoint.as_mut().unwrap();
            let mut state: ReadState = serde_json::from_str(&cp.snapshot_hash).unwrap();
            for w in state.unfinished.values_mut() {
                w.unchanged_since -= secs;
            }
            state.look_again_at -= secs;
            cp.snapshot_hash = serde_json::to_string(&state).unwrap();
        }
    }

    fn bubble(kind: i64, secs: i64, text: &str) -> Value {
        json!({"_v": 3, "type": kind, "text": text, "createdAt": iso(T0 + secs)})
    }

    fn iso(secs: i64) -> String {
        DateTime::<Utc>::from_timestamp(secs, 0)
            .unwrap()
            .to_rfc3339()
    }

    fn tool(secs: i64, id: &str, name: &str, status: &str) -> Value {
        let mut b = bubble(2, secs, "");
        b["toolFormerData"] = json!({"toolCallId": id, "name": name, "status": status,
            "rawArgs": "{\"target_file\":\"src/parser.rs\"}", "result": "out"});
        b
    }

    fn texts(outputs: &[PollOutput]) -> Vec<String> {
        let events = outputs.iter().flat_map(|o| &o.events);
        events.map(|e| e.text_body.clone()).collect()
    }

    pub(crate) fn parse_anything(raw: &str) {
        let data: Value = serde_json::from_str(raw).unwrap_or_else(|_| raw.into());
        let now = Utc::now();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);")
            .unwrap();
        let mut reader = Reader {
            conn: &conn,
            namespace: "fuzz",
            workspaces: Workspaces::beside(Path::new("state.vscdb")),
            now,
            waiting_before: BTreeMap::new(),
            waiting: BTreeMap::new(),
            look_again_at: i64::MAX,
            sent: VecDeque::new(),
            known: VecDeque::new(),
            chats: HashMap::new(),
            listed_headers: None,
            sessions: BTreeMap::new(),
            events: Vec::new(),
            bytes: 0,
            is_full: false,
            seen: HashSet::new(),
            undated: HashSet::new(),
        };
        let chat = reader.describe("c1", &fields(raw), &fields(raw)).unwrap();
        let bubble = Bubble {
            id: "b1",
            data: &data,
            time: bubble_time(&data, now),
            after: None,
        };
        settles_at(&chat, &bubble, 0);
        bubble_events(&reader.session(&chat, &bubble), &chat, &bubble, &Edit::None);
    }

    #[test]
    fn a_chat_keeps_its_tools_tokens_times_model_and_repo() {
        let mut fx = Fixture::new();
        fx.chat(&["b1", "b2", "b3", "b4"], &Value::Null);
        fx.put("bubbleId:c1:b1", &bubble(1, 0, "Fix the parser"));
        fx.put(
            "bubbleId:c1:b2",
            &tool(1, "t1", "edit_file_v2", "completed"),
        );
        fx.put(
            "bubbleId:c1:b3",
            &tool(2, "t2", "run_terminal_cmd", "error"),
        );
        let mut reply = bubble(2, 3, "Done.");
        reply["thinking"] = json!({"text": "Check it"});
        reply["tokenCount"] = json!({"inputTokens": 100, "outputTokens": 30});
        reply["modelInfo"] = json!({"modelName": "cursor-m2"});
        fx.put("bubbleId:c1:b4", &reply);

        let out = fx.poll();
        let ses = &out.sessions[0];
        assert_eq!(ses.started_at.timestamp(), T0);
        assert_eq!(ses.title.as_deref(), Some("Fix the parser"));
        assert_eq!(ses.repo_slug.as_deref(), Some("github.com/acme/alpha"));
        assert_eq!(ses.primary_model.as_deref(), Some("cursor-m"));
        assert!(ses.cwd_hash.is_some());
        let seen: Vec<_> = out
            .events
            .iter()
            .map(|e| {
                (
                    e.event_kind,
                    e.role.as_deref().unwrap(),
                    e.text_body.as_str(),
                )
            })
            .collect();
        let edit = "edit_file_v2({\"target_file\":\"src/parser.rs\"})";
        let run = "run_terminal_cmd({\"target_file\":\"src/parser.rs\"})";
        assert_eq!(
            seen,
            [
                (EventKind::UserMsg, "user", "Fix the parser"),
                (EventKind::ToolCall, "assistant", edit),
                (EventKind::ToolResult, "tool", "out"),
                (EventKind::ToolCall, "assistant", run),
                (EventKind::Error, "tool", "out"),
                (EventKind::Thinking, "assistant", "Check it"),
                (EventKind::AssistantMsg, "assistant", "Done."),
            ]
        );
        assert_eq!(out.events[1].files_touched[0].path_rel, "src/parser.rs");
        assert_eq!(out.events[6].model.as_deref(), Some("cursor-m2"));
        assert_eq!(out.events[6].occurred_at.timestamp(), T0 + 3);
        assert!(out.events.is_sorted_by_key(|e| e.seq_num));
        let usage: Vec<_> = out.events.iter().filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!(usage.len(), 1);
        assert_eq!((usage[0].input_tokens, usage[0].output_tokens), (100, 30));
        assert!(fx.poll().events.is_empty());
    }

    #[test]
    fn a_reply_is_saved_at_once_when_its_chat_has_ended() {
        let now = Utc::now().timestamp() - T0;
        let ended_at = |secs: i64| {
            let mut chat = json!({"status": "completed", "fullConversationHeadersOnly": []});
            chat["conversationCheckpointLastUpdatedAt"] = json!((T0 + secs) * 1000);
            chat
        };
        let mut fx = Fixture::new();
        fx.chat(&[], &ended_at(now - 5));
        fx.put("bubbleId:c1:b1", &bubble(1, now - 9, "Explain"));
        fx.put("bubbleId:c1:b2", &bubble(2, now - 8, "First"));
        fx.put("bubbleId:c1:b3", &bubble(2, now - 6, "Last"));
        let out = fx.poll();
        assert_eq!(
            texts(std::slice::from_ref(&out)),
            ["Explain", "First", "Last"]
        );
        assert_eq!(out.waiting, 0);

        fx.put("bubbleId:c1:b4", &bubble(1, now - 3, "And then?"));
        fx.put("bubbleId:c1:b5", &bubble(2, now - 2, "It re"));
        let out = fx.poll();
        assert_eq!(texts(std::slice::from_ref(&out)), ["And then?"]);
        assert_eq!((out.waiting, fx.poll().waiting), (1, 1));
        fx.put("bubbleId:c1:b5", &bubble(2, now - 2, "It reads"));
        fx.put("bubbleId:c1:b6", &bubble(2, now - 1, "Do"));
        let out = fx.poll();
        assert_eq!(texts(std::slice::from_ref(&out)), ["It reads"]);
        assert_eq!(out.waiting, 1);
        fx.put("bubbleId:c1:b6", &bubble(2, now - 1, "Done"));
        fx.chat(&[], &ended_at(now));
        let out = fx.poll();
        assert_eq!(texts(std::slice::from_ref(&out)), ["Done"]);
        assert_eq!(out.waiting, 0);
    }

    #[test]
    fn an_edit_is_saved_with_the_lines_it_changed() {
        let mut fx = Fixture::new();
        let now = Utc::now().timestamp() - T0;
        let file = |name: &str| format!("{EDITED_FILE}{name}");
        let edit = |secs: i64, id: &str, before: &str, after: &str| {
            let mut b = tool(secs, id, "edit_file_v2", "completed");
            b["toolFormerData"]["rawArgs"] = json!("");
            b["toolFormerData"]["params"] = json!(r#"{"relativeWorkspacePath":"/w/a.txt"}"#);
            let result = json!({"beforeContentId": file(before), "afterContentId": file(after)});
            b["toolFormerData"]["result"] = json!(result.to_string());
            b
        };
        let long = "é".repeat(5000);
        let versions = [
            ("v0", String::new()),
            ("v1", "one\ntwo\nthree\n".to_string()),
            ("v2", "one\n2\nthree\n".to_string()),
            ("v3", format!("one\n2\n{long}\nthree\n")),
        ];
        for (name, text) in &versions {
            fx.put_text(&file(name), text);
        }
        fx.chat(&["b1", "b2", "b3", "b4", "b5"], &json!({}));
        fx.put("bubbleId:c1:b1", &edit(1, "t1", "v0", "v1"));
        fx.put("bubbleId:c1:b2", &edit(2, "t2", "v1", "v2"));
        fx.put("bubbleId:c1:b3", &edit(3, "t3", "v2", "v3"));
        fx.put("bubbleId:c1:b4", &edit(4, "t4", "v3", "cleared"));
        fx.put("bubbleId:c1:b5", &edit(now, "t5", "v2", "late"));
        let mut events = fx.poll().events;
        assert_eq!(fx.poll().waiting, 1);
        fx.put_text(&file("late"), "one\nthree\n");
        fx.put("bubbleId:c1:b6", &bubble(1, now, "Thanks"));
        events.extend(fx.poll().events);
        let calls: Vec<_> = events
            .iter()
            .filter(|e| e.event_kind == EventKind::ToolCall)
            .collect();
        let raw: Vec<Value> = calls
            .iter()
            .map(|e| serde_json::from_str(&e.raw_verbatim_json).unwrap())
            .collect();
        let edits: Vec<_> = raw.iter().map(|r| r["edit"].clone()).collect();
        assert_eq!(
            edits,
            [
                json!({"contents": "one\ntwo\nthree\n"}),
                json!({"old_string": "two\n", "new_string": "2\n"}),
                json!({"old_string": "", "new_string": format!("{long}\n")}),
                Value::Null,
                json!({"old_string": "2\n", "new_string": ""}),
            ]
        );
        assert_eq!(raw[1]["bubble"]["toolFormerData"]["toolCallId"], "t2");
        let path = r#""relativeWorkspacePath":"/w/a.txt"})"#;
        let said = |change: &str| format!("edit_file_v2({{{change}{path}");
        assert_eq!(
            calls[1].text_body,
            said(r#""new_string":"2\n","old_string":"two\n","#)
        );
        assert_eq!(calls[3].text_body, said(""));
        assert!(calls[2].text_body.contains('…') && calls[2].text_body.ends_with(path));
        assert_eq!(calls[2].files_touched[0].path_rel, "/w/a.txt");
    }

    #[test]
    fn a_reply_is_saved_only_after_it_stops_growing() {
        let mut fx = Fixture::new();
        let now = Utc::now().timestamp() - T0;
        fx.chat(&["b1", "b2"], &json!({"status": "generating"}));
        fx.put("bubbleId:c1:b1", &bubble(1, now, "Explain"));
        fx.put("bubbleId:c1:b2", &bubble(2, now, "The par"));
        assert_eq!(texts(&[fx.poll()]), ["Explain"]);
        fx.wait(60);
        assert!(fx.poll().events.is_empty());
        fx.put("bubbleId:c1:b2", &bubble(2, now, "The parser reads"));
        fx.chat(&["b1", "b2"], &json!({}));
        assert!(fx.poll().events.is_empty());
        fx.wait(60);
        assert_eq!(texts(&[fx.poll()]), ["The parser reads"]);
        assert!(fx.poll().events.is_empty());
    }

    #[test]
    fn a_command_that_failed_or_was_refused_is_not_saved_as_successful() {
        let mut fx = Fixture::new();
        let results = [
            json!(r#"{"output":"no such file","exitCodeV2":2}"#),
            json!({"output": "no such file", "exitCodeV2": -1}),
            json!(r#"{"output":"no such file","exitCode":1}"#),
            json!(r#"{"output":"fine","exitCodeV2":0}"#),
            json!(r#"{"output":"in the background"}"#),
            json!("plain text"),
            json!(r#"{"output":"","rejected":true}"#),
            json!(r#"{"output":"^C","exitCodeV2":3221225786}"#),
        ];
        let ids = ["b1", "b2", "b3", "b4", "b5", "b6", "b7", "b8"];
        fx.chat(&ids, &json!({"status": "completed"}));
        for (secs, (id, result)) in (1..).zip(ids.iter().zip(&results)) {
            let mut b = tool(secs, id, "run_terminal_cmd", "completed");
            b["toolFormerData"]["result"] = result.clone();
            fx.put(&format!("bubbleId:c1:{id}"), &b);
        }
        let out = fx.poll();
        let saved: Vec<_> = out
            .events
            .iter()
            .filter(|e| e.event_kind != EventKind::ToolCall)
            .map(|e| {
                let call = e.tool_call.as_ref().unwrap();
                let has_summary = call.error_summary.is_some();
                (e.event_kind, call.status, call.exit_code, has_summary)
            })
            .collect();
        let failed = |code| (EventKind::Error, ToolStatus::Error, Some(code), true);
        let fine = |code| (EventKind::ToolResult, ToolStatus::Ok, code, false);
        assert_eq!(
            saved,
            [
                failed(2),
                failed(-1),
                failed(1),
                fine(Some(0)),
                fine(None),
                fine(None),
                (EventKind::ToolResult, ToolStatus::Denied, None, false),
                failed(-1_073_741_510),
            ]
        );
    }

    #[test]
    fn an_error_shown_in_the_chat_is_saved() {
        let mut fx = Fixture::new();
        fx.chat(&["b1", "b2", "b3"], &json!({"status": "aborted"}));
        let mut titled = bubble(2, 1, "");
        titled["errorDetails"] = json!({
            "error": {"error": "ERROR_CUSTOM", "details": {"title": "Try later", "detail": "Too many requests."}},
            "message": "[resource_exhausted] Error", "stackTrace": "at x"});
        let mut plain = bubble(2, 2, "Half an answer");
        plain["errorDetails"] = json!({"message": "Connection failed", "stackTrace": "at x"});
        let mut empty = bubble(2, 3, "");
        empty["errorDetails"] = json!({});
        fx.put("bubbleId:c1:b1", &titled);
        fx.put("bubbleId:c1:b2", &plain);
        fx.put("bubbleId:c1:b3", &empty);
        let mut events = fx.poll().events;
        fx.wait(3600);
        events.extend(fx.poll().events);
        let saved: Vec<_> = events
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
            saved,
            [
                (EventKind::Error, "system", "Try later\nToo many requests."),
                (EventKind::AssistantMsg, "assistant", "Half an answer"),
                (EventKind::Error, "system", "Connection failed"),
            ]
        );
    }

    #[test]
    fn a_reply_that_paused_and_went_on_is_sent_again_in_full() {
        let mut fx = Fixture::new();
        let now = Utc::now().timestamp() - T0;
        fx.chat(&["b1"], &json!({}));
        fx.put("bubbleId:c1:b1", &bubble(2, now, "The par"));
        assert!(fx.poll().events.is_empty());
        fx.wait(60);
        let half = fx.poll().events;
        fx.put("bubbleId:c1:b1", &bubble(2, now, "The parser reads"));
        assert!(fx.poll().events.is_empty());
        fx.wait(60);
        let whole = fx.poll().events;
        assert_eq!((half.len(), whole.len()), (1, 1));
        assert_eq!(half[0].event_uid, whole[0].event_uid);
        assert_eq!(half[0].text_body, "The par");
        assert_eq!(whole[0].text_body, "The parser reads");
    }

    #[test]
    fn a_running_tool_is_saved_with_its_result() {
        let mut fx = Fixture::new();
        let now = Utc::now().timestamp() - T0;
        fx.chat(&["b1", "b2"], &Value::Null);
        fx.put("bubbleId:c1:b1", &tool(now, "t1", "read_file", "loading"));
        fx.put("bubbleId:c1:b2", &bubble(1, now, "next"));
        assert_eq!(texts(&[fx.poll()]), ["next"]);
        fx.put("bubbleId:c1:b1", &tool(now, "t1", "read_file", "completed"));
        assert_eq!(fx.poll().events.len(), 2);
    }

    #[test]
    fn reading_after_every_write_gives_the_same_as_reading_once() {
        let mut fx = Fixture::new();
        let now = Utc::now().timestamp() - T0 - 7200;
        let mut pieces = Vec::new();
        let names = ["b1", "b2", "b3", "b4"];
        for (i, name) in names.iter().enumerate() {
            let at = now + i as i64;
            let value = match i {
                0 | 3 => bubble(1, at, "ask"),
                1 => tool(at, "t1", "read_file", "completed"),
                _ => bubble(2, at, "answer"),
            };
            fx.put(&format!("bubbleId:c1:{name}"), &value);
            pieces.push(fx.poll());
            fx.chat(&names[..=i], &Value::Null);
            pieces.push(fx.poll());
        }
        fx.checkpoint = None;
        let once = [fx.poll()];
        let archived = |outputs: &[PollOutput]| {
            let mut kept = BTreeMap::new();
            for e in outputs.iter().flat_map(|o| &o.events) {
                kept.entry(e.event_uid.clone()).or_insert_with(|| {
                    (
                        e.text_body.clone(),
                        e.occurred_at,
                        e.seq_num,
                        e.role.clone(),
                    )
                });
            }
            kept
        };
        assert_eq!(archived(&pieces), archived(&once));
        let starts: HashSet<_> = pieces
            .iter()
            .flat_map(|o| &o.sessions)
            .map(|s| s.started_at)
            .collect();
        assert_eq!(starts.len(), 1);
    }

    #[test]
    fn a_message_written_right_after_a_look_is_not_missed() {
        let mut fx = Fixture::new();
        fx.put("bubbleId:c1:b1", &bubble(1, 0, "one"));
        let db = std::fs::File::options()
            .write(true)
            .open(fx.dir.path().join("User/globalStorage/state.vscdb"))
            .unwrap();
        let time = db.metadata().unwrap().modified().unwrap();
        assert_eq!(fx.poll().events.len(), 1);
        fx.put("bubbleId:c1:b2", &bubble(1, 1, "two"));
        db.set_modified(time).unwrap();
        assert_eq!(texts(&[fx.poll()]), ["two"]);
    }

    #[test]
    fn a_message_that_takes_over_a_freed_row_number_is_not_missed() {
        let mut fx = Fixture::new();
        fx.chat(&["b1", "b2"], &Value::Null);
        fx.put("bubbleId:c1:b1", &bubble(1, 0, "one"));
        fx.put("bubbleId:c1:b2", &bubble(1, 1, "two"));
        assert_eq!(fx.poll().events.len(), 2);
        fx.conn
            .execute_batch("DELETE FROM cursorDiskKV WHERE key = 'bubbleId:c1:b2'; VACUUM;")
            .unwrap();
        fx.put("bubbleId:c1:b3", &bubble(1, 2, "three"));
        assert!(texts(&[fx.poll()]).contains(&"three".to_string()));
    }

    #[test]
    fn a_long_history_arrives_over_several_reads() {
        let mut fx = Fixture::new();
        fx.chat(&[], &json!({}));
        for i in 0..300 {
            fx.put(&format!("bubbleId:c1:b{i}"), &bubble(1, i, "hi"));
        }
        let mut found = 0;
        for more in [true, true, false] {
            let out = fx.poll();
            found += out.events.len();
            assert_eq!(out.more, more);
        }
        assert_eq!(found, 300);
    }

    #[test]
    fn long_chats_with_a_split_message_list_are_read_the_same() {
        let mut fx = Fixture::new();
        fx.chat(&[], &json!({"headerLog": {"count": 2, "chunkCount": 2}}));
        fx.put(
            "composerConvHeaders:c1:000000",
            &json!([{"bubbleId": "b1"}]),
        );
        fx.put(
            "composerConvHeaders:c1:000001",
            &json!([{"bubbleId": "b2"}]),
        );
        let now = Utc::now().timestamp() - T0;
        fx.put("bubbleId:c1:b2", &bubble(1, now, "later"));
        fx.put("bubbleId:c1:b1", &bubble(2, now - 5, "first"));
        let out = fx.poll();
        assert_eq!(out.events.len(), 2);
        assert_eq!(out.sessions[0].started_at.timestamp(), T0 + now - 5);
    }

    // why: this table must match the one Cursor 3.35.11 makes
    const HEADERS: &str = "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY,
        workspaceId TEXT, createdAt INTEGER, lastUpdatedAt INTEGER, isArchived INTEGER,
        isSubagent INTEGER, recency INTEGER, checkpointAt INTEGER, subagentTypeName TEXT,
        value TEXT)";

    #[test]
    fn a_chat_finds_its_folder_in_its_header() {
        let fx = Fixture::new();
        let folder = fx.folder();
        let ws = fx.dir.path().join("User/workspaceStorage/ab12");
        std::fs::create_dir_all(&ws).unwrap();
        let about = json!({"folder": crate::tests::file_uri(Path::new(&folder))});
        std::fs::write(ws.join("workspace.json"), about.to_string()).unwrap();

        let known = json!({"id": "ab12", "uri": {"$mid": 1, "fsPath": folder, "path": folder, "scheme": "file"}});
        let never_asked = json!({"id": "x", "uri": {"$mid": 1, "path": folder, "scheme": "file"}});
        for workspace in [known, never_asked, json!({"id": "ab12"})] {
            for in_table in [true, false] {
                let mut fx = Fixture::new();
                let storage = fx.dir.path().join("User/workspaceStorage/ab12");
                std::fs::create_dir_all(&storage).unwrap();
                std::fs::copy(ws.join("workspace.json"), storage.join("workspace.json")).unwrap();
                fx.chat(
                    &["b1"],
                    &json!({"name": null, "workspaceIdentifier": null, "trackedGitRepos": []}),
                );
                fx.put("bubbleId:c1:b1", &bubble(1, 0, "Fix the parser"));
                let header = json!({"type": "head", "composerId": "c1", "name": "Parser",
                    "createdAt": T0 * 1000, "workspaceIdentifier": workspace,
                    "subagentInfo": {"parentComposerId": "c0"}});
                if in_table {
                    fx.conn.execute_batch(HEADERS).unwrap();
                    let sql = "INSERT INTO composerHeaders (composerId, value) VALUES ('c1', ?1)";
                    fx.conn.execute(sql, [header.to_string()]).unwrap();
                } else {
                    fx.conn
                        .execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE, value BLOB)")
                        .unwrap();
                    let list = json!({"allComposers": [header]}).to_string();
                    let sql = "INSERT INTO ItemTable VALUES ('composer.composerHeaders', ?1)";
                    fx.conn.execute(sql, [list]).unwrap();
                }
                let out = fx.poll();
                let ses = &out.sessions[0];
                assert_eq!(
                    ses.repo_slug.as_deref(),
                    Some("github.com/acme/alpha"),
                    "{workspace} {in_table}"
                );
                assert_eq!(ses.title.as_deref(), Some("Parser"));
                assert!(ses.parent_session_uid.is_some());
            }
        }
    }

    #[test]
    fn a_new_chat_waits_until_its_folder_is_known() {
        let mut fx = Fixture::new();
        fx.conn.execute_batch(HEADERS).unwrap();
        fx.chat(&["b1"], &json!({"workspaceIdentifier": null}));
        let mut first = bubble(1, 0, "Fix the parser");
        first["createdAt"] = json!(Utc::now().to_rfc3339());
        fx.put("bubbleId:c1:b1", &first);
        let out = fx.poll();
        assert!(out.events.is_empty() && out.sessions.is_empty());
        let header = json!({"workspaceIdentifier": {"uri": {"fsPath": fx.folder()}}});
        let sql = "INSERT INTO composerHeaders (composerId, value) VALUES ('c1', ?1)";
        fx.conn.execute(sql, [header.to_string()]).unwrap();
        let out = fx.poll();
        assert_eq!(
            out.sessions[0].repo_slug.as_deref(),
            Some("github.com/acme/alpha")
        );
        assert_eq!(texts(&[out]), ["Fix the parser"]);
    }

    #[test]
    fn an_older_chat_finds_its_folder_in_the_workspace_list() {
        let mut fx = Fixture::new();
        let ws = fx.dir.path().join("User/workspaceStorage/ab12");
        std::fs::create_dir_all(&ws).unwrap();
        let folder = crate::tests::file_uri(Path::new(&fx.folder()));
        std::fs::write(
            ws.join("workspace.json"),
            json!({"folder": folder}).to_string(),
        )
        .unwrap();
        let list = json!({"allComposers": [{"composerId": "c1"}]}).to_string();
        let conn = Connection::open(ws.join("state.vscdb")).unwrap();
        conn.execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE, value BLOB);")
            .unwrap();
        conn.execute(
            "INSERT INTO ItemTable VALUES ('composer.composerData', ?1)",
            [list],
        )
        .unwrap();
        fx.put(
            "composerData:c1",
            &json!({"createdAt": T0 * 1000, "conversation": [
                {"bubbleId": "b1", "type": 1, "text": "hello"}, {"bubbleId": "b2", "type": 2, "text": "hi"},
                {"bubbleId": "b3", "type": 1, "text": "bye"}]}),
        );
        let out = fx.poll();
        assert_eq!(texts(&[out]), ["hello", "hi", "bye"]);
        fx.checkpoint = None;
        let out = fx.poll();
        assert_eq!(
            out.sessions[0].repo_slug.as_deref(),
            Some("github.com/acme/alpha")
        );
        assert_eq!(out.sessions[0].started_at.timestamp(), T0);
        assert!(out.events.is_sorted_by_key(|e| e.seq_num));
    }

    #[test]
    fn an_old_chat_with_an_unfinished_message_is_sent_once() {
        let mut fx = Fixture::new();
        let mut stopped = tool(0, "t1", "read_file", "loading");
        stopped["bubbleId"] = "b2".into();
        stopped["createdAt"] = Value::Null;
        let message = |id: &str| json!({"bubbleId": id, "type": 1, "text": id});
        let chat = |last_change: i64| {
            json!({"createdAt": T0 * 1000, "lastUpdatedAt": last_change * 1000,
                "conversation": [message("b1"), stopped, message("b3")]})
        };
        let now = Utc::now().timestamp();
        fx.put("composerData:c1", &chat(now));
        assert_eq!(texts(&[fx.poll()]), ["b1", "b3"]);
        for _ in 0..3 {
            fx.put("other", &Value::Null);
            let out = fx.poll();
            assert!(out.events.is_empty() && out.sessions.is_empty() && !out.more);
        }
        fx.wait(TOOL_ABANDONED_AFTER_SECS);
        assert_eq!(fx.poll().events.len(), 1);
        assert!(fx.poll().events.is_empty());

        fx.checkpoint = None;
        fx.put(
            "composerData:c1",
            &chat(now - TOOL_ABANDONED_AFTER_SECS - 60),
        );
        assert_eq!(fx.poll().events.len(), 3);
    }

    #[test]
    fn a_very_long_chat_in_one_row_is_sent_in_parts() {
        let mut fx = Fixture::new();
        let long = "word ".repeat(40_000);
        let conversation: Vec<_> = (0..60)
            .map(|i| json!({"bubbleId": format!("b{i}"), "type": 1, "text": format!("{i} {long}")}))
            .collect();
        fx.put(
            "composerData:c1",
            &json!({"createdAt": T0 * 1000, "conversation": conversation}),
        );
        fx.put("bubbleId:c2:b1", &bubble(1, 0, "last"));
        let mut found = Vec::new();
        loop {
            let out = fx.poll();
            let size: usize = out.events.iter().map(|e| e.text_body.len()).sum();
            assert!(size < 2 * MAX_SOURCE_BYTES_PER_READ);
            found.extend(texts(std::slice::from_ref(&out)));
            if !out.more {
                break;
            }
        }
        assert_eq!(found.len(), 61);
        assert_eq!(found.iter().collect::<HashSet<_>>().len(), 61);
        assert_eq!(found[60], "last");
    }

    #[test]
    fn a_message_written_again_unchanged_is_not_sent_again() {
        let mut fx = Fixture::new();
        fx.chat(&["b1", "b2"], &Value::Null);
        let mut reply = bubble(2, 1, "two");
        fx.put("bubbleId:c1:b1", &bubble(1, 0, "one"));
        fx.put("bubbleId:c1:b2", &reply);
        assert_eq!(fx.poll().events.len(), 2);
        fx.put("bubbleId:c1:b1", &bubble(1, 0, "one"));
        fx.put("bubbleId:c1:b2", &reply);
        assert!(fx.poll().events.is_empty());
        reply["tokenCount"] = json!({"inputTokens": 100, "outputTokens": 30});
        fx.put("bubbleId:c1:b2", &reply);
        let out = fx.poll();
        assert_eq!(out.events.len(), 1);
        assert!(out.events[0].usage.is_some());
    }

    #[test]
    fn rewriting_the_newest_messages_does_not_start_over() {
        let mut fx = Fixture::new();
        for i in 0..2_000 {
            fx.put(&format!("bubbleId:c1:b{i}"), &bubble(1, i, "hi"));
        }
        while fx.poll().more {}
        for i in 1_800..2_000 {
            fx.put(&format!("bubbleId:c1:b{i}"), &bubble(1, i, "changed"));
        }
        let mut seen = 0;
        loop {
            let out = fx.poll();
            seen += out.events.len();
            if !out.more {
                break;
            }
        }
        assert!((200..800).contains(&seen), "{seen}");
        let cp = fx.checkpoint.as_ref().unwrap();
        let state: ReadState = serde_json::from_str(&cp.snapshot_hash).unwrap();
        assert!(state.recent.len() < REMEMBERED_ROWS + 20);
    }

    #[test]
    fn times_that_are_no_dates_are_not_used() {
        let mut fx = Fixture::new();
        let names = ["b0", "b1", "b2", "b3", "b4", "b5"];
        fx.chat(&names, &Value::Null);
        fx.put("bubbleId:c1:b0", &bubble(1, 0, "0"));
        let hour = 3_600_000_i64;
        // why: 300 hours, 440 hours and 3 years after Cursor was started
        for (i, since_start) in (1..).zip([300 * hour, 440 * hour, 26_000 * hour]) {
            let mut b = bubble(1, 0, &i.to_string());
            b["createdAt"] = Value::Null;
            b["timingInfo"] = json!({"clientStartTime": since_start});
            fx.put(&format!("bubbleId:c1:b{i}"), &b);
        }
        let mut zero = bubble(1, 0, "4");
        zero["createdAt"] = "1970-01-01T00:00:00.000Z".into();
        fx.put("bubbleId:c1:b4", &zero);
        let mut real = bubble(1, 0, "5");
        real["createdAt"] = Value::Null;
        real["timingInfo"] = json!({"clientStartTime": (T0 * 1000 + 9_000) as f64 + 0.5});
        fx.put("bubbleId:c1:b5", &real);
        let out = fx.poll();
        let times: Vec<_> = out
            .events
            .iter()
            .map(|e| e.occurred_at.timestamp() - T0)
            .collect();
        assert_eq!(times, [0, 0, 0, 0, 0, 9]);
        assert!(out.events.is_sorted_by_key(|e| e.seq_num));
        assert_eq!(texts(&[out]), ["0", "1", "2", "3", "4", "5"]);
    }

    #[test]
    fn a_chat_that_lost_its_own_row_starts_at_its_first_message() {
        let mut fx = Fixture::new();
        for i in 0..300 {
            fx.put(&format!("bubbleId:c1:b{i}"), &bubble(1, 299 - i, "hi"));
        }
        let mut starts = HashSet::new();
        loop {
            let out = fx.poll();
            starts.extend(out.sessions.iter().map(|s| s.started_at.timestamp()));
            if !out.more {
                break;
            }
        }
        assert_eq!(starts, HashSet::from([T0]));
    }
}
