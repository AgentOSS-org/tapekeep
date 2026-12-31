use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::types::ValueRef;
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
use crate::grok_log::{chat_in_log, has_chat_log};
use crate::opencode::{MAX_SOURCE_BYTES_PER_READ, bounded_json};
use crate::parsers::{compact_preview, extract_file_touches, parse_timestamp, truncate_chars};
use crate::proto::{ProtoValue, proto_values};
use crate::safe_fs::{FileIdentity, MAX_SAFE_FILE_BYTES, open_regular_path, resolve_repo_context};
use crate::{DiscoveredSource, HarnessError, PollOutput, SQLITE_MICRO_BATCH_LIMIT};

const HARNESS: HarnessKind = HarnessKind::Grok;
pub(crate) const CHAT_DATABASE: &str = "session.sqlite";
const HASH_BYTES: usize = 32;
const SHORT_HASH: usize = 16;
const FORK_GENERATIONS: usize = 16;
const PLACES_PER_STEP: usize = 16;
// why: Grok writes the parts of a chat within milliseconds of each other, but not all at once
pub(crate) const PARTS_ARRIVE_WITHIN_SECS: i64 = 60;
const STOPPED_BY_USER: i64 = 2;
const IMPORTED: &str = "grok-legacy:";
const BY_HAND: &str = "Run the following command: ";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct ReadState {
    turns: BTreeMap<String, SentTurn>,
    helper_usage: Vec<String>,
    last_message: String,
    message_turn: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct SentTurn {
    version: String,
    steps: usize,
}

// why: Grok saves a chat as small values named by their hash, and the newest root lists them in order
struct Store(Connection);

impl Store {
    fn open(path: &Path, seen: &FileIdentity) -> Result<Self, HarnessError> {
        let conn = open_database(path, seen)?;
        conn.execute_batch("BEGIN;")?;
        Ok(Self(conn))
    }

    fn is_ready(&self) -> Result<bool, HarnessError> {
        let sql =
            "SELECT COUNT(*) = 2 FROM sqlite_master WHERE name IN ('ItemTable', 'cursorDiskKV')";
        Ok(self.0.query_row(sql, [], |r| r.get(0))?)
    }

    fn value(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, HarnessError> {
        let sql = format!("SELECT value FROM {table} WHERE key = ?1");
        let mut stmt = self.0.prepare_cached(&sql)?;
        let found = stmt.query_row([key], |r| {
            Ok(match r.get_ref(0)? {
                ValueRef::Text(v) | ValueRef::Blob(v) => v.to_vec(),
                _ => Vec::new(),
            })
        });
        Ok(found.optional()?)
    }

    fn item(&self, key: &str) -> Result<Value, HarnessError> {
        let raw = self.value("ItemTable", key)?.unwrap_or_default();
        Ok(serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }

    fn blob(&self, hash: &str) -> Result<Option<Vec<u8>>, HarnessError> {
        self.value("cursorDiskKV", &format!("agentKv:blob:{hash}"))
    }

    fn node(&self, hash: &str) -> Result<Vec<u8>, HarnessError> {
        Ok(self.blob(hash)?.unwrap_or_default())
    }
}

struct Node<'a>(Vec<(u64, ProtoValue<'a>)>);

impl<'a> Node<'a> {
    fn of(data: &'a [u8]) -> Self {
        Self(proto_values(data))
    }

    fn all(&self, field: u64) -> impl Iterator<Item = &'a [u8]> {
        self.0.iter().filter_map(move |(f, value)| match value {
            ProtoValue::Bytes(bytes) if *f == field => Some(*bytes),
            _ => None,
        })
    }

    fn at(&self, field: u64) -> Option<Node<'a>> {
        self.all(field).next().map(Node::of)
    }

    fn text(&self, field: u64) -> String {
        let bytes = self.all(field).next().unwrap_or_default();
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn number(&self, field: u64) -> i64 {
        let found = self.0.iter().find_map(|(f, value)| match value {
            ProtoValue::Number(n) if *f == field => i64::try_from(*n).ok(),
            _ => None,
        });
        found.unwrap_or(0)
    }

    fn time(&self, field: u64) -> Option<DateTime<Utc>> {
        Some(self.number(field))
            .filter(|ms| *ms > 0)
            .and_then(DateTime::from_timestamp_millis)
    }

    fn hashes(&self, field: u64) -> Vec<String> {
        self.all(field)
            .filter(|b| b.len() == HASH_BYTES)
            .map(hex::encode)
            .collect()
    }
}

fn short(hash: &str) -> &str {
    hash.get(..SHORT_HASH).unwrap_or(hash)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Origin {
    Own,
    HelperOf { chat: String, call: Option<String> },
    ForkOf(String),
}

#[derive(Debug, Clone)]
pub(crate) struct Chat {
    pub(crate) id: String,
    pub(crate) title: Option<String>,
    pub(crate) folder: Option<String>,
    pub(crate) created_at: Option<DateTime<Utc>>,
    pub(crate) is_start_told: bool,
    pub(crate) origin: Origin,
    pub(crate) is_listed: bool,
}

impl Chat {
    fn read(dir: &Path) -> Result<Option<Self>, HarnessError> {
        let (Some(id), Some(meta)) = (
            dir.file_name().and_then(|n| n.to_str()),
            read_json(&dir.join("meta.json")),
        ) else {
            return Ok(None);
        };
        let title = meta["title"].as_str().filter(|t| !t.trim().is_empty());
        // why: Grok 2 has the time of its copy in meta.json, and no word of where a Grok 1 chat came from
        let is_copy = dir.join("grok-imported-created-at").is_file();
        let grok_dir = dir.ancestors().nth(3).filter(|_| is_copy);
        let before = grok_dir.and_then(|grok_dir| chat_in_log(grok_dir, id));
        let origin = match read_origin(dir, id)? {
            Some(Origin::Own) => Some(before.as_ref().map_or(Origin::Own, |b| b.origin.clone())),
            origin => origin,
        };
        let first_start = before.and_then(|b| b.created_at);
        let own_start = parse_timestamp(meta.get("createdAtMs"));
        Ok(Some(Self {
            is_listed: origin.is_some(),
            origin: origin.unwrap_or(Origin::Own),
            title: title.map(str::to_string),
            folder: meta["workspacePaths"][0].as_str().map(str::to_string),
            created_at: first_start.or(own_start),
            is_start_told: first_start.or(own_start.filter(|_| !is_copy)).is_some(),
            id: id.to_string(),
        }))
    }
}

pub(crate) fn is_plain_id(id: &str) -> bool {
    !id.is_empty() && !id.contains(['/', '\\', ':']) && id != ".."
}

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    let (mut file, _) = open_regular_path(path, MAX_SAFE_FILE_BYTES).ok()?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).ok()?;
    serde_json::from_slice(&raw).ok()
}

// why: a chat does not name the chat it came from; only the list beside all chats does
fn read_origin(dir: &Path, id: &str) -> Result<Option<Origin>, HarnessError> {
    let list = dir.ancestors().nth(2).map(|p| p.join("data.sqlite"));
    let Some((list, (_, ident))) =
        list.and_then(|p| open_regular_path(&p, u64::MAX).ok().map(|f| (p, f)))
    else {
        return Ok(None);
    };
    let store = Store::open(&list, &ident)?;
    if !store.is_ready()? {
        return Ok(None);
    }
    let config = store.item(&format!("agentHostDaemon:execConfig:{id}"))?;
    if config.is_null() {
        return Ok(None);
    }
    let named = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let origin = named(&config["parent"]["parentSessionId"])
        .map(|chat| Origin::HelperOf {
            chat,
            call: named(&config["parent"]["parentToolCallId"]),
        })
        .or_else(|| named(&config["forkedFromSessionId"]).map(Origin::ForkOf));
    Ok(Some(origin.unwrap_or(Origin::Own)))
}

struct Family {
    sessions_dir: PathBuf,
    own: Chat,
    others: HashMap<String, Option<Chat>>,
}

impl Family {
    fn other(&mut self, id: &str) -> Result<Option<Chat>, HarnessError> {
        if let Some(known) = self.others.get(id) {
            return Ok(known.clone());
        }
        let found = if is_plain_id(id) {
            Chat::read(&self.sessions_dir.join(id))?
        } else {
            None
        };
        self.others.insert(id.to_string(), found.clone());
        Ok(found)
    }

    // why: a fork starts with a copy of the older chat; under that chat's id the copy is stored only once
    fn owner_of(&mut self, at: DateTime<Utc>) -> Result<Chat, HarnessError> {
        let mut chat = self.own.clone();
        for _ in 0..FORK_GENERATIONS {
            let Origin::ForkOf(older) = chat.origin.clone() else {
                break;
            };
            if chat.created_at.is_none_or(|created| at >= created) {
                break;
            }
            chat = self.other(&older)?.unwrap_or(Chat {
                id: older,
                title: None,
                created_at: None,
                is_start_told: false,
                origin: Origin::Own,
                is_listed: true,
                folder: chat.folder,
            });
        }
        Ok(chat)
    }
}

pub(crate) fn poll_grok_chat(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (_, ident) = open_regular_path(&source.path, u64::MAX)?;
    let dir = source.path.parent().unwrap_or(Path::new(""));
    let usage_file = dir.join("usage.json");
    let changed_ns = [
        ident.mtime_ns,
        crate::wal_mtime_ns(&source.path),
        crate::mtime_ns(&usage_file),
        crate::mtime_ns(&dir.join("meta.json")),
    ];
    let changed_ns = changed_ns.into_iter().max().unwrap_or(0);
    if prev.is_some_and(|cp| cp.mtime_ns == changed_ns && cp.size_bytes == ident.size_bytes) {
        return Ok(PollOutput::default());
    }
    let has_just_changed = crate::has_just_changed(changed_ns);
    let quiet_ns = Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX) - changed_ns;
    let is_quiet = quiet_ns / 1_000_000_000 >= PARTS_ARRIVE_WITHIN_SECS;
    let store = Store::open(&source.path, &ident)?;
    let (true, Some(own)) = (store.is_ready()?, Chat::read(dir)?) else {
        return Ok(PollOutput::default());
    };
    // why: without its parent a helper would look like a chat of its own
    if !own.is_listed && !is_quiet {
        return Ok(PollOutput::default());
    }
    let state: ReadState = prev
        .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
        .unwrap_or_default();

    let mut reader = Reader::new(namespace, &store, dir, own, state)?;
    reader.is_quiet = is_quiet;
    let progress = reader.read_turns()?;
    if progress != Progress::Full {
        reader.read_helper_usage(&usage_file)?;
    }
    reader.send_new_title();
    reader.keep_message_position();
    reader.out.name_repos();
    Ok(PollOutput {
        sessions: reader.out.sessions.into_values().collect(),
        events: reader.out.events,
        undated: reader.out.undated,
        next_checkpoint: Some(SourceCheckpoint {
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
            snapshot_hash: serde_json::to_string(&reader.state).unwrap_or_default(),
            // why: an unchanged file is skipped, so an unfinished read must not look finished
            mtime_ns: if progress == Progress::Whole && !has_just_changed {
                changed_ns
            } else {
                0
            },
            size_bytes: ident.size_bytes,
        }),
        more: progress == Progress::Full,
        ..PollOutput::default()
    }
    .mark_retelling())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Progress {
    Whole,
    Full,
    Waiting,
}

struct Asked {
    name: String,
    args: Value,
    message: usize,
    spoken: usize,
}

struct Messages {
    list: Vec<String>,
    next: usize,
    turn: String,
    not_listed: String,
    spoken: usize,
    asked: HashMap<String, Asked>,
    answered: HashMap<String, Value>,
}

impl Messages {
    fn listed_in(store: &Store, root: &Node<'_>) -> Result<Vec<String>, HarnessError> {
        let mut list = Vec::new();
        // why: a compaction moves the older messages out of the root and into a list of their own
        for older in root.hashes(13) {
            list.extend(Node::of(&store.node(&older)?).hashes(1));
        }
        list.extend(root.hashes(1));
        let mut seen = HashSet::new();
        list.retain(|hash| seen.insert(hash.clone()));
        Ok(list)
    }

    fn message(&self, store: &Store, at: usize) -> Result<Value, HarnessError> {
        let raw = store.node(&self.list[at])?;
        Ok(serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }

    fn enter(&mut self, store: &Store, turn: &str) -> Result<bool, HarnessError> {
        if self.turn == turn {
            return Ok(true);
        }
        if self.not_listed == turn {
            return Ok(false);
        }
        for at in self.next..self.list.len() {
            if request_of(&self.message(store, at)?) == Some(turn) {
                self.next = at + 1;
                self.turn = turn.to_string();
                self.asked.clear();
                self.answered.clear();
                return Ok(true);
            }
        }
        self.not_listed = turn.to_string();
        Ok(false)
    }

    fn read_until(
        &mut self,
        store: &Store,
        turn: &str,
        call: Option<&str>,
    ) -> Result<(), HarnessError> {
        if !self.enter(store, turn)? {
            return Ok(());
        }
        let is_found = |s: &Self, id| s.asked.contains_key(id) && s.answered.contains_key(id);
        while self.next < self.list.len() && !call.is_some_and(|id| is_found(self, id)) {
            let msg = self.message(store, self.next)?;
            let parts = msg["content"].as_array().map_or(&[][..], Vec::as_slice);
            match msg["role"].as_str() {
                Some("user") => {
                    let next_turn = request_of(&msg).is_some_and(|r| r != turn);
                    if next_turn || text_of(&msg["content"]).starts_with(BY_HAND) {
                        break;
                    }
                }
                Some("assistant") => parts.iter().for_each(|part| self.read_reply(part)),
                Some("tool") => {
                    for part in parts {
                        if let Some(id) = part["toolCallId"].as_str() {
                            let details = &msg["providerOptions"]["cursor"];
                            let details = &details["highLevelToolCallResult"];
                            self.answered.insert(
                                id.to_string(),
                                json!({"result": part["result"], "details": details}),
                            );
                        }
                    }
                }
                _ => {}
            }
            self.next += 1;
        }
        Ok(())
    }

    fn read_reply(&mut self, part: &Value) {
        if part["type"] != "tool-call" {
            let is_blank = part["text"].as_str().is_none_or(|t| t.trim().is_empty());
            self.spoken += usize::from(!is_blank);
        } else if let Some(id) = part["toolCallId"].as_str() {
            let asked = Asked {
                name: part["toolName"].as_str().unwrap_or("unknown").to_string(),
                args: part["args"].clone(),
                message: self.next,
                spoken: self.spoken,
            };
            self.asked.insert(id.to_string(), asked);
        }
    }
}

fn request_of(msg: &Value) -> Option<&str> {
    msg["providerOptions"]["cursor"]["requestId"].as_str()
}

fn text_of(content: &Value) -> &str {
    let first = content.as_str().or_else(|| content[0]["text"].as_str());
    first.unwrap_or("")
}

pub(crate) struct Turn {
    pub(crate) id: String,
    pub(crate) owner: Chat,
    pub(crate) began_at: DateTime<Utc>,
    pub(crate) model: Option<String>,
}

impl Turn {
    fn seq(&self, place: usize) -> i64 {
        // why: after /rewind a new turn takes the old one's place, so its time decides the order
        self.began_at
            .timestamp_millis()
            .saturating_mul(1000)
            .saturating_add(i64::try_from(place).unwrap_or(0))
    }
}

pub(crate) struct Writer<'a> {
    namespace: &'a str,
    pub(crate) sessions: BTreeMap<String, SessionUpsert>,
    pub(crate) events: Vec<EventRecord>,
    pub(crate) folders: BTreeMap<String, String>,
    pub(crate) undated: HashSet<String>,
    is_time_told: bool,
    bytes: usize,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(namespace: &'a str) -> Self {
        Self {
            namespace,
            sessions: BTreeMap::new(),
            events: Vec::new(),
            folders: BTreeMap::new(),
            undated: HashSet::new(),
            is_time_told: true,
            bytes: 0,
        }
    }

    pub(crate) fn name_repos(&mut self) {
        for (uid, folder) in &self.folders {
            if let Some(session) = self.sessions.get_mut(uid) {
                let repo = resolve_repo_context(Path::new(folder));
                session.repo_slug = repo.and_then(|r| r.repo_slug);
            }
        }
    }

    pub(crate) fn uid_of(&self, chat: &str) -> String {
        derive_session_uid(self.namespace, HARNESS, chat)
    }

    pub(crate) fn push_call(
        &mut self,
        turn: &Turn,
        place: (&str, usize),
        at: DateTime<Utc>,
        args: &Value,
        record: ToolCallRecord,
    ) -> &mut EventRecord {
        let name = record.tool_name.clone();
        let text = format!("{name}({})", compact_preview(args, 512));
        let raw = json!({"turn": turn.id, "call": record.call_id, "tool": name, "args": args});
        let event = self.push(turn, place, EventKind::ToolCall, at, text, raw);
        extract_file_touches(&name, args, &mut event.files_touched);
        event.tool_call = Some(record);
        event
    }

    pub(crate) fn push_result(
        &mut self,
        turn: &Turn,
        (key, place): (&str, usize),
        at: DateTime<Utc>,
        output: String,
        mut record: ToolCallRecord,
        raw: Value,
    ) {
        let mut kind = EventKind::ToolResult;
        if matches!(record.status, ToolStatus::Error | ToolStatus::Timeout) {
            kind = EventKind::Error;
            let summary = truncate_chars(&output, 400);
            record.error_fingerprint = Some(derive_error_fingerprint(&record.tool_name, &summary));
            record.error_summary = Some(summary);
        }
        let place = (&*format!("{key}:result"), place + 1);
        let event = self.push(turn, place, kind, at, output, raw);
        event.role = Some("tool".into());
        event.tool_call = Some(record);
    }

    pub(crate) fn push_usage(
        &mut self,
        turn: &Turn,
        place: (&str, usize),
        at: DateTime<Utc>,
        tokens: &Tokens,
    ) {
        if tokens.input + tokens.output <= 0 {
            return;
        }
        let raw = json!({
            "turn": turn.id, "input": tokens.input, "output": tokens.output,
            "cache_read": tokens.cache_read, "cache_write": tokens.cache_write,
            "reasoning": tokens.reasoning,
        });
        let event = self.push(turn, place, EventKind::Usage, at, String::new(), raw);
        event.seq_num += 2;
        event.usage = Some(UsageRecord {
            dedup_key: format!("grok:{}:{}", event.session_uid, turn.id),
            // why: Grok counts what came from the cache or went into it as part of the input
            input_tokens: (tokens.input - tokens.cache_read - tokens.cache_write).max(0),
            output_tokens: tokens.output,
            cache_read_tokens: tokens.cache_read,
            cache_write_tokens: tokens.cache_write,
            reasoning_tokens: tokens.reasoning,
        });
    }

    pub(crate) fn push(
        &mut self,
        turn: &Turn,
        (key, place): (&str, usize),
        kind: EventKind,
        at: DateTime<Utc>,
        text: String,
        raw: Value,
    ) -> &mut EventRecord {
        let session_uid = self.add_session(&turn.owner, at, turn.model.as_deref());
        let raw = bounded_json(raw);
        self.bytes += raw.len() + text.len();
        let position = self.events.len();
        let is_prompt = kind == EventKind::UserMsg;
        let event_uid = derive_event_uid(&session_uid, &format!("grok:{}:{key}", turn.id));
        if !self.is_time_told {
            self.undated.insert(event_uid.clone());
        }
        self.events.push(EventRecord {
            event_uid,
            session_uid,
            seq_num: turn.seq(place),
            parent_event_uid: None,
            event_kind: kind,
            role: Some(if is_prompt { "user" } else { "assistant" }.into()),
            model: turn.model.clone().filter(|_| !is_prompt),
            occurred_at: at,
            text_body: text,
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: raw,
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
        &mut self.events[position]
    }

    pub(crate) fn add_session(
        &mut self,
        chat: &Chat,
        at: DateTime<Utc>,
        model: Option<&str>,
    ) -> String {
        let uid = self.uid_of(&chat.id);
        let (parent, link, call) = match &chat.origin {
            Origin::Own => (None, None, None),
            Origin::HelperOf { chat, call } => {
                (Some(chat), Some(SessionLink::SubAgent), call.clone())
            }
            Origin::ForkOf(chat) => (Some(chat), Some(SessionLink::Fork), None),
        };
        let parent = parent.map(|id| self.uid_of(id));
        if !chat.is_start_told {
            self.undated.insert(uid.clone());
        }
        let session = self.sessions.entry(uid.clone()).or_insert_with(|| {
            let folder = chat.folder.as_deref();
            SessionUpsert {
                session_uid: uid.clone(),
                harness: HARNESS,
                external_session_id: chat.id.clone(),
                parent_session_uid: parent,
                parent_link: link,
                parent_call_id: call,
                title: chat.title.clone(),
                repo_slug: None,
                git_branch: None,
                cwd_hash: folder.map(|d| blake3_hex(d.as_bytes())[..16].to_string()),
                primary_model: None,
                visibility: None,
                title_from_tool: false,
                started_at: chat.created_at.unwrap_or(at),
            }
        });
        if let Some(folder) = &chat.folder {
            self.folders.insert(uid.clone(), folder.clone());
        }
        if let Some(model) = model {
            session.primary_model = Some(model.to_string());
        }
        uid
    }
}

pub(crate) fn called(id: &str, name: &str) -> ToolCallRecord {
    ToolCallRecord {
        call_id: Some(id.to_string()).filter(|id| !id.is_empty()),
        tool_name: name.to_string(),
        status: ToolStatus::Unknown,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
        started_session_uid: None,
    }
}

struct Reader<'a> {
    store: &'a Store,
    turns: Vec<String>,
    messages: Messages,
    model: Option<String>,
    family: Family,
    is_quiet: bool,
    state: ReadState,
    out: Writer<'a>,
}

impl<'a> Reader<'a> {
    fn new(
        namespace: &'a str,
        store: &'a Store,
        dir: &Path,
        own: Chat,
        state: ReadState,
    ) -> Result<Self, HarnessError> {
        let manifest = store.item("agentHost:sessionManifest")?;
        let root = store.node(manifest["latestRootBlobIdHex"].as_str().unwrap_or(""))?;
        let root = Node::of(&root);
        let model = store.item("agentHost:turnModel")?;
        let list = Messages::listed_in(store, &root)?;
        let last = |hash: &String| short(hash) == state.last_message;
        let next = list.iter().position(last).map_or(0, |at| at + 1);
        let turn = if next > 0 { &*state.message_turn } else { "" };
        Ok(Self {
            out: Writer::new(namespace),
            store,
            turns: root.hashes(8),
            messages: Messages {
                next,
                turn: turn.to_string(),
                list,
                not_listed: String::new(),
                spoken: 0,
                asked: HashMap::new(),
                answered: HashMap::new(),
            },
            model: model["modelId"].as_str().map(str::to_string),
            family: Family {
                sessions_dir: dir.parent().unwrap_or(dir).to_path_buf(),
                own,
                others: HashMap::new(),
            },
            is_quiet: false,
            state,
        })
    }

    fn is_full(&self) -> bool {
        self.out.bytes >= MAX_SOURCE_BYTES_PER_READ
            || self.out.events.len() as i64 >= SQLITE_MICRO_BATCH_LIMIT
    }

    fn read_turns(&mut self) -> Result<Progress, HarnessError> {
        let turns = std::mem::take(&mut self.turns);
        let mut last_end = self.family.own.created_at.unwrap_or_else(Utc::now);
        let mut by_hand = 0;
        for (i, hash) in turns.iter().enumerate() {
            let raw = self.store.node(hash)?;
            let raw = Node::of(&raw);
            if let Some(command) = raw.at(2) {
                by_hand += PLACES_PER_STEP;
                self.read_command(hash, &command, last_end, by_hand)?;
            } else if let Some(turn) = raw.at(1) {
                by_hand = 0;
                let is_last = i + 1 == turns.len();
                let progress = self.read_turn(hash, &turn, is_last, &mut last_end)?;
                if progress != Progress::Whole {
                    return Ok(progress);
                }
            }
            if self.is_full() && i + 1 < turns.len() {
                return Ok(Progress::Full);
            }
        }
        Ok(Progress::Whole)
    }

    fn read_turn(
        &mut self,
        hash: &str,
        node: &Node<'_>,
        is_last: bool,
        last_end: &mut DateTime<Utc>,
    ) -> Result<Progress, HarnessError> {
        let span = node.at(17);
        let ending = node.at(1000);
        let ended_at = span.as_ref().and_then(|s| s.time(4));
        let is_done = !is_last || ended_at.is_some() || ending.is_some();
        let id = Some(node.text(3))
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| node.text(10));
        let prompt_hash = node.hashes(1).pop().unwrap_or_default();
        let id = if id.is_empty() {
            short(&prompt_hash).to_string()
        } else {
            id
        };
        let version = format!("{}:{is_done}", short(hash));
        let sent = self.state.turns.get(&id).cloned();
        let began_at = || span.as_ref().and_then(|s| s.time(3));
        if sent.as_ref().is_some_and(|s| s.version == version) {
            *last_end = ended_at.or_else(began_at).unwrap_or(*last_end);
            return Ok(Progress::Whole);
        }

        let prompt = self.store.node(&prompt_hash)?;
        let prompt = Node::of(&prompt);
        // why: turns copied from Grok 1 are read from its own log, which has their times and tokens
        let copied = prompt.text(2);
        let first_chat = copied
            .strip_prefix(IMPORTED)
            .and_then(|r| r.split(':').next());
        if let Some(first_chat) = first_chat
            && (sent.is_some() || self.has_log_of(first_chat))
        {
            self.state.turns.insert(id, SentTurn { version, steps: 0 });
            return Ok(Progress::Whole);
        }
        let asked_at = prompt.time(26).or_else(|| prompt.time(25));
        let told = asked_at.or_else(began_at).filter(|_| first_chat.is_none());
        self.out.is_time_told = told.is_some();
        let asked_at = asked_at.or_else(began_at).unwrap_or(*last_end);
        *last_end = ended_at.or_else(began_at).unwrap_or(asked_at);
        let model = ending.as_ref().map(|e| e.text(2));
        let turn = Turn {
            owner: self.family.owner_of(asked_at)?,
            began_at: asked_at,
            model: model
                .filter(|m| !m.is_empty())
                .or_else(|| self.model.clone()),
            id,
        };
        if sent.is_none() {
            let text = prompt.text(1);
            let raw = json!({"turn": turn.id, "prompt": text});
            self.out.push(
                &turn,
                ("prompt", 0),
                EventKind::UserMsg,
                asked_at,
                text,
                raw,
            );
        }

        let steps = node.hashes(2);
        let mut done = sent.map_or(0, |s| s.steps).min(steps.len());
        let can_wait = !is_done && !self.is_quiet;
        let mut progress = Progress::Whole;
        while done < steps.len() && progress == Progress::Whole {
            if self.is_full() {
                progress = Progress::Full;
            } else if self.read_step(&turn, &steps, done, asked_at, can_wait)? {
                done += 1;
            } else {
                progress = Progress::Waiting;
            }
        }
        let is_whole = progress == Progress::Whole;
        if is_whole && is_done {
            let is_end_told = ended_at.or(told).is_some();
            self.read_ending(&turn, &steps, ending.as_ref(), (*last_end, is_end_told))?;
        }
        let version = if is_whole { version } else { String::new() };
        let sent = SentTurn {
            version,
            steps: done,
        };
        self.state.turns.insert(turn.id, sent);
        Ok(progress)
    }

    fn has_log_of(&self, chat: &str) -> bool {
        let grok_dir = self.family.sessions_dir.ancestors().nth(2);
        grok_dir.is_some_and(|dir| has_chat_log(dir, chat))
    }

    fn read_step(
        &mut self,
        turn: &Turn,
        steps: &[String],
        at: usize,
        asked_at: DateTime<Utc>,
        can_wait: bool,
    ) -> Result<bool, HarnessError> {
        let raw = self.store.node(&steps[at])?;
        let step = Node::of(&raw);
        let key = short(&steps[at]);
        let place = (at + 1) * PLACES_PER_STEP;
        for (field, kind, starts, ends) in [
            (1, EventKind::AssistantMsg, 2, 3),
            (3, EventKind::Thinking, 3, 4),
        ] {
            let Some(said) = step.at(field) else {
                continue;
            };
            let text = said.text(1);
            if !text.trim().is_empty() {
                let raw = json!({
                    "turn": turn.id, "text": text,
                    "started_ms": said.number(starts), "ended_ms": said.number(ends),
                });
                let when = said.time(starts);
                self.out.is_time_told = when.is_some();
                let when = when.unwrap_or(asked_at);
                self.out.push(turn, (key, place), kind, when, text, raw);
            }
        }
        let Some(call) = step.at(2) else {
            return Ok(true);
        };
        let id = call.text(57);
        self.messages.read_until(self.store, &turn.id, Some(&id))?;
        if can_wait && !self.messages.answered.contains_key(&id) {
            return Ok(false);
        }
        let asked = self.messages.asked.remove(&id);
        let answer = self.messages.answered.remove(&id);
        self.read_unlisted_calls(turn, steps, at, asked.as_ref().map(|a| a.spoken))?;
        let started = call.time(59);
        let ended = call.time(60);
        self.out.is_time_told = started.is_some();
        let started = started.unwrap_or(asked_at);
        let call = Call {
            id,
            asked,
            answer,
            started,
            ended,
        };
        self.push_call(turn, (key, place), call);
        Ok(true)
    }

    // why: Grok leaves a call to a tool it does not have out of the turn, and only the messages show it
    fn read_unlisted_calls(
        &mut self,
        turn: &Turn,
        steps: &[String],
        before: usize,
        spoken: Option<usize>,
    ) -> Result<(), HarnessError> {
        let spoken = spoken.unwrap_or(self.messages.spoken);
        let answered = &self.messages.answered;
        let asked = self.messages.asked.iter();
        let mut found: Vec<(usize, usize, String)> = asked
            .filter(|(id, asked)| asked.spoken <= spoken && answered.contains_key(*id))
            .map(|(id, asked)| (asked.message, asked.spoken, id.clone()))
            .collect();
        if found.is_empty() {
            return Ok(());
        }
        let mut listed = HashSet::new();
        for hash in steps {
            let raw = self.store.node(hash)?;
            listed.extend(Node::of(&raw).at(2).map(|call| call.text(57)));
        }
        found.retain(|(_, _, id)| !listed.contains(id));
        found.sort();
        for (nth, (_, said_before, id)) in found.into_iter().enumerate() {
            let at = before.saturating_sub(spoken - said_before);
            let after = at.checked_sub(1).map(|i| self.store.node(&steps[i]));
            let after = after.transpose()?.unwrap_or_default();
            let started = end_of_step(&Node::of(&after)).unwrap_or(turn.began_at);
            let call = Call {
                asked: self.messages.asked.remove(&id),
                answer: self.messages.answered.remove(&id),
                id: id.clone(),
                started,
                ended: None,
            };
            let place = at * PLACES_PER_STEP + 4 + 2 * nth.min(5);
            self.out.is_time_told = false;
            self.push_call(turn, (&format!("call:{id}"), place), call);
        }
        Ok(())
    }

    fn read_ending(
        &mut self,
        turn: &Turn,
        steps: &[String],
        ending: Option<&Node<'_>>,
        (ended_at, is_end_told): (DateTime<Utc>, bool),
    ) -> Result<(), HarnessError> {
        self.messages.read_until(self.store, &turn.id, None)?;
        self.read_unlisted_calls(turn, steps, steps.len(), None)?;
        let Some(ending) = ending else {
            return Ok(());
        };
        let last = (steps.len() + 1) * PLACES_PER_STEP;
        let outcome = ending.at(5);
        let shown = outcome.as_ref().map(|o| o.text(3)).unwrap_or_default();
        if !shown.trim().is_empty() {
            let at = outcome.as_ref().and_then(|o| o.time(9));
            self.out.is_time_told = at.is_some() || is_end_told;
            let at = at.unwrap_or(ended_at);
            let raw = json!({"turn": turn.id, "ended_with": shown});
            let is_failure = outcome.is_some_and(|o| o.number(2) != STOPPED_BY_USER);
            let kind = if is_failure {
                EventKind::Error
            } else {
                EventKind::Meta
            };
            let event = self.out.push(turn, ("error", last), kind, at, shown, raw);
            event.role = Some("system".into());
        }
        if let Some(count) = ending.at(3) {
            let [input, output, cache_read, cache_write, reasoning] =
                [1, 2, 3, 4, 5].map(|field| token_count(Some(count.number(field))));
            let tokens = Tokens {
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            };
            let at = count.time(6);
            self.out.is_time_told = at.is_some() || is_end_told;
            let at = at.unwrap_or(ended_at);
            self.out.push_usage(turn, ("usage", last), at, &tokens);
        }
        Ok(())
    }

    fn push_call(&mut self, turn: &Turn, place: (&str, usize), call: Call) {
        let (name, args) = call
            .asked
            .map_or_else(|| ("unknown".into(), Value::Null), |a| (a.name, a.args));
        let mut record = called(&call.id, &name);
        self.out
            .push_call(turn, place, call.started, &args, record.clone());
        let Some(answer) = call.answer else {
            return;
        };

        let output = match &answer["result"] {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let ended = call.ended.unwrap_or(call.started);
        (record.status, record.exit_code) = outcome_of(&answer["details"]);
        record.duration_ms = call.ended.map(|t| (t - call.started).num_milliseconds());
        self.out.is_time_told &= call.ended.is_some();
        let raw = json!({"turn": turn.id, "call": record.call_id, "answer": answer});
        self.out
            .push_result(turn, place, ended, output, record, raw);
    }

    // why: a command typed with ! has neither an id nor a time in the chat
    fn read_command(
        &mut self,
        hash: &str,
        node: &Node<'_>,
        at: DateTime<Utc>,
        place: usize,
    ) -> Result<(), HarnessError> {
        let id = format!("by-hand:{}", short(hash));
        if self.state.turns.contains_key(&id) {
            return Ok(());
        }
        let part = |field| -> Result<Vec<u8>, HarnessError> {
            let hash = node.hashes(field).pop().unwrap_or_default();
            self.store.node(&hash)
        };
        let (asked, answer) = (part(1)?, part(2)?);
        let (asked, answer) = (Node::of(&asked), Node::of(&answer));
        let command = asked.text(1);
        let turn = Turn {
            id: id.clone(),
            owner: self.family.owner_of(at)?,
            began_at: at,
            model: None,
        };
        let code = i32::try_from(answer.number(3)).unwrap_or(-1);
        self.out.is_time_told = false;
        let mut record = called(&id, "Shell");
        let args = json!({"command": command});
        let event = self
            .out
            .push_call(&turn, ("call", place), at, &args, record.clone());
        event.role = Some("user".into());
        record.exit_code = Some(code);
        record.status = if code == 0 {
            ToolStatus::Ok
        } else {
            ToolStatus::Error
        };
        let output = answer.text(1) + &answer.text(2);
        let raw = json!({"stdout": answer.text(1), "stderr": answer.text(2), "exit_code": code});
        self.out
            .push_result(&turn, ("call", place), at, output, record, raw);
        self.state.turns.insert(id, SentTurn::default());
        Ok(())
    }

    // why: a helper's own files have no token counts, Grok adds them to the chat that started it
    fn read_helper_usage(&mut self, file: &Path) -> Result<(), HarnessError> {
        let Some(usage) = read_json(file) else {
            return Ok(());
        };
        for entry in usage["turns"].as_array().into_iter().flatten() {
            let id = entry["turnId"].as_str().unwrap_or("");
            let Some(helper) = id.strip_prefix("usage:").and_then(|r| r.split(':').next()) else {
                continue;
            };
            let key = blake3_hex(id.as_bytes())[..SHORT_HASH].to_string();
            if self.state.helper_usage.contains(&key) {
                continue;
            }
            let at = parse_timestamp(entry.get("endedAt"));
            self.out.is_time_told = at.is_some();
            let at = at.unwrap_or_else(Utc::now);
            let own = &self.family.own;
            let (parent, folder) = (own.id.clone(), own.folder.clone());
            let owner = self.family.other(helper)?.unwrap_or(Chat {
                id: helper.to_string(),
                title: None,
                folder,
                created_at: None,
                is_start_told: false,
                origin: Origin::HelperOf {
                    chat: parent,
                    call: None,
                },
                is_listed: true,
            });
            let turn = Turn {
                id: id.to_string(),
                owner,
                began_at: at,
                model: entry["primaryModelId"].as_str().map(str::to_string),
            };
            let tokens = Tokens::from_json(entry);
            self.out.push_usage(&turn, ("usage", 0), at, &tokens);
            self.state.helper_usage.push(key);
        }
        Ok(())
    }

    fn send_new_title(&mut self) {
        let own = self.family.own.clone();
        if own.title.is_some() && !self.state.turns.is_empty() {
            self.out.add_session(&own, Utc::now(), None);
        }
    }

    fn keep_message_position(&mut self) {
        let messages = &self.messages;
        let waiting = messages.asked.values().map(|a| a.message).min();
        let next = waiting.unwrap_or(messages.next);
        let last = next.checked_sub(1).and_then(|at| messages.list.get(at));
        self.state.last_message = last.map(|h| short(h).to_string()).unwrap_or_default();
        self.state.message_turn.clone_from(&messages.turn);
    }
}

struct Call {
    id: String,
    asked: Option<Asked>,
    answer: Option<Value>,
    started: DateTime<Utc>,
    ended: Option<DateTime<Utc>>,
}

pub(crate) struct Tokens {
    pub(crate) input: i64,
    pub(crate) output: i64,
    pub(crate) cache_read: i64,
    pub(crate) cache_write: i64,
    pub(crate) reasoning: i64,
}

impl Tokens {
    pub(crate) fn from_json(usage: &Value) -> Self {
        let count = |key: &str| token_count(usage[key].as_i64());
        Self {
            input: count("inputTokens"),
            output: count("outputTokens"),
            cache_read: count("cachedReadTokens"),
            cache_write: count("cacheCreationTokens"),
            reasoning: count("reasoningTokens"),
        }
    }

    pub(crate) fn subtract(&mut self, other: &Self) {
        for (own, other) in [
            (&mut self.input, other.input),
            (&mut self.output, other.output),
            (&mut self.cache_read, other.cache_read),
            (&mut self.cache_write, other.cache_write),
            (&mut self.reasoning, other.reasoning),
        ] {
            *own = (*own - other).max(0);
        }
    }
}

fn end_of_step(step: &Node<'_>) -> Option<DateTime<Utc>> {
    [(1, 3), (2, 60), (3, 4)]
        .into_iter()
        .find_map(|(kind, end)| step.at(kind)?.time(end))
}

const OUTCOMES: [&str; 7] = [
    "success",
    "failure",
    "error",
    "spawnError",
    "timeout",
    "rejected",
    "permissionDenied",
];

fn detail_of(details: &Value) -> Option<(&'static str, &Value)> {
    let found = details
        .get("outputDigest")
        .or_else(|| details.get("output"))?;
    OUTCOMES
        .into_iter()
        .find_map(|name| Some((name, found.get(name)?)))
}

fn outcome_of(details: &Value) -> (ToolStatus, Option<i32>) {
    // why: without details Grok did not run the tool, because it does not exist or could not be called
    if details.is_null() {
        return (ToolStatus::Error, None);
    }
    let (name, value) = detail_of(details).unwrap_or(("", &Value::Null));
    let code = value["exitCode"].as_i64();
    let exit_code = code.map(|c| i32::try_from(c).unwrap_or(-1));
    let failed = details["isError"] == true || value["isError"] == true;
    let status = match name {
        "rejected" | "permissionDenied" => ToolStatus::Denied,
        "timeout" => ToolStatus::Timeout,
        "failure" | "error" | "spawnError" => ToolStatus::Error,
        _ if failed || exit_code.is_some_and(|c| c != 0) => ToolStatus::Error,
        _ => ToolStatus::Ok,
    };
    (status, exit_code)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tapekeep_schema::sha256_bytes;
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{DiscoveryConfig, GrokAdapter, HarnessAdapter};

    const START: u64 = 1_797_969_000_000;

    enum Part {
        N(u64),
        B(Vec<u8>),
    }
    use Part::{B, N};

    fn t(text: &str) -> Part {
        B(text.into())
    }

    fn varint(out: &mut Vec<u8>, mut n: u64) {
        while n > 0x7f {
            out.push(n.to_le_bytes()[0] | 0x80);
            n >>= 7;
        }
        out.push(n.to_le_bytes()[0]);
    }

    fn node(parts: Vec<(u64, Part)>) -> Vec<u8> {
        let mut out = Vec::new();
        for (field, part) in parts {
            match part {
                N(n) => {
                    varint(&mut out, field << 3);
                    varint(&mut out, n);
                }
                B(bytes) => {
                    varint(&mut out, field << 3 | 2);
                    varint(&mut out, bytes.len() as u64);
                    out.extend(bytes);
                }
            }
        }
        out
    }

    #[derive(Clone, Default)]
    struct Turn {
        id: String,
        prompt: String,
        at: u64,
        steps: Vec<Vec<u8>>,
        messages: Vec<Value>,
        ending: Option<Vec<u8>>,
        by_hand: Option<(String, String, u64)>,
    }

    impl Turn {
        fn new(id: &str, at: u64) -> Self {
            let prompt = format!("prompt {id}");
            let said = json!({"role": "user", "content": [{"type": "text", "text": prompt}],
                "providerOptions": {"cursor": {"requestId": id}}});
            Self {
                id: id.into(),
                prompt,
                at: START + at,
                messages: vec![said],
                ..Self::default()
            }
        }

        fn now(&self) -> u64 {
            self.at + 100 * (self.steps.len() as u64 + 1)
        }

        fn says(mut self, text: &str) -> Self {
            let now = self.now();
            let said = node(vec![(1, t(text)), (2, N(now)), (3, N(now + 9))]);
            self.steps.push(node(vec![(1, B(said))]));
            self.messages
                .push(json!({"role": "assistant", "content": [{"type": "text", "text": text}]}));
            self
        }

        fn thinks(mut self, text: &str) -> Self {
            let now = self.now();
            let said = node(vec![(1, t(text)), (2, N(9)), (3, N(now)), (4, N(now + 9))]);
            self.steps.push(node(vec![(3, B(said))]));
            self.messages.push(
                json!({"role": "assistant", "content": [{"type": "reasoning", "text": text}]}),
            );
            self
        }

        fn calls_unknown_tool(mut self, id: &str) -> Self {
            self.messages.push(json!({"role": "assistant", "content": [
                {"type": "tool-call", "toolCallId": id, "toolName": "Nope", "args": {}}]}));
            self.messages.push(json!({"role": "tool", "content": [
                {"type": "tool-result", "toolCallId": id, "result": "Tool not found: Nope."}]}));
            self
        }

        fn calls(mut self, id: &str, name: &str, args: &Value, result: &str, how: &Value) -> Self {
            let now = self.now();
            let call = node(vec![(57, t(id)), (59, N(now)), (60, N(now + 50))]);
            self.steps.push(node(vec![(2, B(call))]));
            self.messages.push(json!({"role": "assistant", "content": [
                {"type": "tool-call", "toolCallId": id, "toolName": name, "args": args}]}));
            self.messages.push(json!({"role": "tool", "content": [
                {"type": "tool-result", "toolCallId": id, "toolName": name, "result": result}],
                "providerOptions": {"cursor": {"highLevelToolCallResult": how}}}));
            self
        }

        fn runs(self, id: &str, code: u64) -> Self {
            let how = if code == 0 {
                json!({"outputDigest": {"description": "x", "success": {"stdout": "out"}}, "isError": false})
            } else {
                json!({"outputDigest": {"description": "x", "failure": {"exitCode": code}}, "isError": false})
            };
            let args = json!({"command": "make"});
            self.calls(id, "Shell", &args, &format!("exit: {code}\nout"), &how)
        }

        fn ends(mut self, [input, output, cached, written, thought]: [u64; 5]) -> Self {
            let count = node(vec![
                (1, N(input)),
                (2, N(output)),
                (3, N(cached)),
                (4, N(written)),
                (5, N(thought)),
                (6, N(self.now())),
            ]);
            self.ending = Some(node(vec![(2, t("grok-x")), (3, B(count))]));
            self
        }

        fn stops(mut self, how: u64, text: &str) -> Self {
            let outcome = node(vec![(2, N(how)), (3, t(text)), (9, N(self.now()))]);
            self.ending = Some(node(vec![(2, t("grok-x")), (5, B(outcome))]));
            self
        }

        fn by_hand(command: &str, output: &str, code: u64) -> Self {
            Self {
                by_hand: Some((command.into(), output.into(), code)),
                messages: vec![
                    json!({"role": "user", "content": [
                        {"type": "text", "text": format!("{BY_HAND}{command}")}]}),
                    json!({"role": "assistant", "content": [{"type": "tool-call",
                        "toolCallId": "hand", "toolName": "Shell", "args": {"command": command}}]}),
                    json!({"role": "tool", "content": [{"type": "tool-result",
                        "toolCallId": "hand", "toolName": "Shell", "result": output}]}),
                ],
                ..Self::default()
            }
        }
    }

    struct Home {
        dir: TempDir,
        checkpoints: HashMap<PathBuf, SourceCheckpoint>,
        saved: BTreeMap<String, EventRecord>,
        sessions: BTreeMap<String, SessionUpsert>,
    }

    impl Home {
        fn new() -> Self {
            Self {
                dir: tempdir().unwrap(),
                checkpoints: HashMap::new(),
                saved: BTreeMap::new(),
                sessions: BTreeMap::new(),
            }
        }

        fn host(&self) -> PathBuf {
            self.dir.path().join(".grok/agent-host")
        }

        fn chat(&self, id: &str) -> PathBuf {
            self.host().join("sessions").join(id)
        }

        fn open(path: &Path) -> Connection {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let db = Connection::open(path).unwrap();
            db.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
                 CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
            )
            .unwrap();
            db
        }

        fn list(&self, id: &str, config: &Value) {
            let db = Self::open(&self.host().join("data.sqlite"));
            let key = format!("agentHostDaemon:execConfig:{id}");
            let sql = "INSERT INTO ItemTable VALUES (?1, ?2)";
            db.execute(sql, [key, config.to_string()]).unwrap();
        }

        fn write(&self, id: &str, created: u64, turns: &[Turn], compacted: usize) {
            let dir = self.chat(id);
            let db = Self::open(&dir.join(CHAT_DATABASE));
            let put = |value: Vec<u8>| -> Vec<u8> {
                let hash = sha256_bytes(&value).to_vec();
                let key = format!("agentKv:blob:{}", hex::encode(&hash));
                let sql = "INSERT INTO cursorDiskKV VALUES (?1, ?2)";
                db.execute(sql, rusqlite::params![key, value]).unwrap();
                hash
            };
            let mut root = Vec::new();
            let mut older = Vec::new();
            for (i, turn) in turns.iter().enumerate() {
                for msg in &turn.messages {
                    let hash = put(msg.to_string().into_bytes());
                    let list = if i < compacted { &mut older } else { &mut root };
                    list.push((1, B(hash)));
                }
            }
            if compacted > 0 {
                root.insert(
                    0,
                    (
                        1,
                        B(put(
                            br#"{"role":"user","content":"[Previous conversation summary]: s"}"#
                                .to_vec(),
                        )),
                    ),
                );
                root.push((13, B(put(node(older)))));
            }
            for turn in turns {
                if let Some((command, output, code)) = &turn.by_hand {
                    let asked = put(node(vec![(1, t(command))]));
                    let answer = put(node(vec![(1, t(output)), (3, N(*code))]));
                    let hand = node(vec![(1, B(asked)), (2, B(answer))]);
                    root.push((8, B(put(node(vec![(2, B(hand))])))));
                    continue;
                }
                let prompt = put(node(vec![(1, t(&turn.prompt)), (26, N(turn.at))]));
                let mut parts = vec![(1, B(prompt)), (3, t(&turn.id))];
                parts.extend(turn.steps.iter().map(|s| (2, B(put(s.clone())))));
                if let Some(ending) = &turn.ending {
                    let span = node(vec![(3, N(turn.at)), (4, N(turn.now()))]);
                    parts.push((17, B(span)));
                    parts.push((1000, B(ending.clone())));
                }
                root.push((8, B(put(node(vec![(1, B(node(parts)))])))));
            }
            let newest = hex::encode(put(node(root)));
            let sql = "INSERT INTO ItemTable VALUES ('agentHost:sessionManifest', ?1)";
            let manifest = json!({"latestRootBlobIdHex": newest});
            db.execute(sql, [manifest.to_string()]).unwrap();
            let sql = "INSERT INTO ItemTable VALUES ('agentHost:turnModel', ?1)";
            let model = json!({"modelId": "grok-x"});
            db.execute(sql, [model.to_string()]).unwrap();
            if !self.host().join("data.sqlite").exists() {
                self.list(id, &json!({}));
            }
            let meta = json!({"title": format!("Title {id}"), "createdAtMs": START + created,
                "workspacePaths": [self.dir.path().join("api")]});
            fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
        }

        fn read(&mut self) -> Vec<String> {
            let mut cfg = DiscoveryConfig::from_env();
            cfg.home_dir = self.dir.path().into();
            cfg.extra_harness_dirs.clear();
            let mut new = Vec::new();
            for src in GrokAdapter.discover(&cfg) {
                for _ in 0..1000 {
                    let prev = self.checkpoints.get(&src.path);
                    let out = GrokAdapter.poll_incremental("t", &src, prev).unwrap();
                    self.checkpoints
                        .extend(out.next_checkpoint.map(|cp| (src.path.clone(), cp)));
                    for ses in out.sessions {
                        let known = self.sessions.entry(ses.session_uid.clone());
                        let known = known.or_insert_with(|| ses.clone());
                        known.title = ses.title.or(known.title.take());
                        known.parent_call_id = ses.parent_call_id;
                    }
                    for ev in out.events {
                        if !self.saved.contains_key(&ev.event_uid) {
                            new.push(shown(&ev));
                            self.saved.insert(ev.event_uid.clone(), ev);
                        }
                    }
                    if !out.more {
                        break;
                    }
                }
            }
            new
        }

        fn in_order(&self, id: &str) -> Vec<String> {
            let uid = derive_session_uid("t", HARNESS, id);
            let mut found: Vec<_> = self.saved.values().collect();
            found.retain(|e| e.session_uid == uid);
            found.sort_by_key(|e| (e.seq_num, e.occurred_at));
            found.into_iter().map(shown).collect()
        }

        fn session(&self, id: &str) -> &SessionUpsert {
            &self.sessions[&derive_session_uid("t", HARNESS, id)]
        }
    }

    fn shown(ev: &EventRecord) -> String {
        let kind = ev.event_kind.as_str();
        if let Some(u) = &ev.usage {
            return format!(
                "{kind} {} {} {} {} {}",
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens,
                u.reasoning_tokens
            );
        }
        let status = ev.tool_call.as_ref().map(|c| c.status.as_str());
        let text = ev.text_body.replace('\n', " ");
        format!("{kind} {text} {}", status.unwrap_or(""))
            .trim_end()
            .to_string()
    }

    fn first() -> Turn {
        Turn::new("one", 1000)
            .thinks("hm")
            .says("let me look")
            .runs("c1", 0)
            .runs("c2", 2)
            .says("done")
            .ends([1000, 50, 300, 20, 7])
    }

    const FIRST: [&str; 9] = [
        "user_msg prompt one",
        "thinking hm",
        "assistant_msg let me look",
        r#"tool_call Shell({"command":"make"}) unknown"#,
        "tool_result exit: 0 out ok",
        r#"tool_call Shell({"command":"make"}) unknown"#,
        "error exit: 2 out error",
        "assistant_msg done",
        "usage 680 50 300 20 7",
    ];

    #[test]
    fn a_chat_is_saved_with_its_calls_errors_tokens_and_times() {
        let mut home = Home::new();
        home.write("a", 0, &[first()], 0);
        assert_eq!(home.read(), FIRST);
        assert_eq!(home.in_order("a"), FIRST);
        let ses = home.session("a");
        assert_eq!(ses.title.as_deref(), Some("Title a"));
        assert_eq!(ses.primary_model.as_deref(), Some("grok-x"));
        assert_eq!(ses.started_at.timestamp_millis(), START.cast_signed());
        assert!(ses.cwd_hash.is_some() && ses.parent_session_uid.is_none());
        let failed = home.saved.values().find_map(|e| {
            let call = e.tool_call.as_ref()?;
            (call.status == ToolStatus::Error).then_some((e, call))
        });
        let (event, call) = failed.unwrap();
        assert_eq!((call.exit_code, call.duration_ms), (Some(2), Some(50)));
        assert_eq!(call.call_id.as_deref(), Some("c2"));
        let when = event.occurred_at.timestamp_millis();
        assert_eq!(when, START.cast_signed() + 1450);
        assert_eq!(event.model.as_deref(), Some("grok-x"));
    }

    #[test]
    fn reading_while_a_chat_grows_saves_the_same_as_reading_once() {
        let turns = [
            first(),
            Turn::new("two", 9000)
                .says("a")
                .calls_unknown_tool("n1")
                .thinks("b")
                .runs("c3", 0)
                .calls_unknown_tool("n2")
                .says("c")
                .ends([10, 5, 0, 0, 0]),
        ];
        let mut whole = Home::new();
        whole.write("a", 0, &turns, 0);
        whole.read();

        let mut growing = Home::new();
        for (i, turn) in turns.iter().enumerate() {
            for steps in 0..=turn.steps.len() {
                let mut part = turn.clone();
                part.steps.truncate(steps);
                let calls = part.steps.iter().filter(|s| Node::of(s).at(2).is_some());
                let calls = calls.count();
                let mut seen = 0;
                let end = turn.messages.iter().position(|m| {
                    let is_call = m["content"][0]["type"] == "tool-call";
                    seen += usize::from(is_call && m["content"][0]["toolName"] != "Nope");
                    seen > calls
                });
                part.messages.truncate(end.unwrap_or(turn.messages.len()));
                part.ending = None;
                let mut so_far = turns[..i].to_vec();
                so_far.push(part);
                growing.write("a", 0, &so_far, 0);
                growing.read();
            }
            growing.write("a", 0, &turns[..=i], 0);
            growing.read();
        }
        assert_eq!(growing.in_order("a"), whole.in_order("a"));
        assert_eq!(growing.saved, whole.saved);
        assert_eq!(
            whole.in_order("a")[FIRST.len()..],
            [
                "user_msg prompt two",
                "assistant_msg a",
                "tool_call Nope({}) unknown",
                "error Tool not found: Nope. error",
                "thinking b",
                r#"tool_call Shell({"command":"make"}) unknown"#,
                "tool_result exit: 0 out ok",
                "tool_call Nope({}) unknown",
                "error Tool not found: Nope. error",
                "assistant_msg c",
                "usage 10 5 0 0 0",
            ]
        );
    }

    #[test]
    fn a_call_waits_for_its_message_and_a_chat_for_its_origin() {
        let mut home = Home::new();
        let whole = Turn::new("one", 1000).says("a").runs("c1", 0);
        let mut early = whole.clone();
        early.messages.truncate(2);
        home.write("a", 0, &[early], 0);
        assert_eq!(home.read(), ["user_msg prompt one", "assistant_msg a"]);
        assert!(home.read().is_empty());
        home.write("a", 0, &[whole], 0);
        assert_eq!(home.read()[1], "tool_result exit: 0 out ok");

        home.write("kid", 0, &[first()], 0);
        assert!(home.read().is_empty());
        home.list("kid", &json!({"parent": {"parentSessionId": "a"}}));
        assert_eq!(home.read().len(), FIRST.len());
        assert!(home.session("kid").parent_session_uid.is_some());
    }

    #[test]
    fn a_title_that_grok_changes_later_is_sent_too() {
        let mut home = Home::new();
        home.write("a", 0, &[first()], 0);
        home.read();
        let meta = json!({"title": "A better name", "createdAtMs": START});
        fs::write(home.chat("a").join("meta.json"), meta.to_string()).unwrap();
        assert!(home.read().is_empty());
        assert_eq!(home.session("a").title.as_deref(), Some("A better name"));
    }

    #[test]
    fn a_compacted_chat_keeps_its_older_calls_and_repeats_nothing() {
        let turns = [first(), Turn::new("two", 9000).runs("c3", 0)];
        let mut late = Home::new();
        late.write("a", 0, &turns, 1);
        late.read();
        let mut early = Home::new();
        early.write("a", 0, &turns[..1], 0);
        early.read();
        early.write("a", 0, &turns, 1);
        assert_eq!(early.read().len(), 3);
        assert_eq!(early.saved, late.saved);
        assert_eq!(late.in_order("a")[..FIRST.len()], FIRST);
    }

    #[test]
    fn a_fork_stores_its_copied_turns_once() {
        let mut home = Home::new();
        let copied = [first(), Turn::by_hand("ls /no", "no", 2)];
        let more = Turn::new("fork", 9000).says("on").ends([9, 1, 0, 0, 0]);
        home.write("old", 0, &copied, 0);
        home.write("new", 5000, &[copied.as_slice(), &[more]].concat(), 0);
        home.list("new", &json!({"forkedFromSessionId": "old"}));
        home.read();
        assert_eq!(home.in_order("old")[..FIRST.len()], FIRST);
        assert_eq!(home.in_order("old").len(), FIRST.len() + 2);
        assert_eq!(
            home.in_order("new"),
            [
                "user_msg prompt fork",
                "assistant_msg on",
                "usage 9 1 0 0 0"
            ]
        );
        let older = derive_session_uid("t", HARNESS, "old");
        assert_eq!(home.session("new").parent_session_uid, Some(older));
        assert_eq!(home.session("new").parent_link, Some(SessionLink::Fork));

        fs::remove_dir_all(home.chat("old")).unwrap();
        let mut only_fork = Home::new();
        std::mem::swap(&mut only_fork.dir, &mut home.dir);
        only_fork.read();
        assert_eq!(only_fork.in_order("old"), home.in_order("old"));
        assert_eq!(only_fork.in_order("new"), home.in_order("new"));
    }

    #[test]
    fn token_counts_too_large_to_add_up_count_as_zero() {
        let most = i64::MAX.unsigned_abs();
        let mut home = Home::new();
        let turn = Turn::new("t1", 1000).says("done");
        home.write("a", 0, &[turn.ends([most, 50, most, most, 7])], 0);
        home.read();
        let usage = home.saved.values().find_map(|e| e.usage.as_ref()).unwrap();
        assert_eq!([usage.input_tokens, usage.output_tokens], [0, 50]);
        assert_eq!([usage.cache_read_tokens, usage.cache_write_tokens], [0, 0]);
    }

    #[test]
    fn a_helper_names_its_parent_and_gets_the_tokens_its_parent_holds() {
        let mut home = Home::new();
        let how = json!({"outputDigest": {"success": {"agentId": "kid"}}, "isError": false});
        let args = json!({"description": "Look around", "prompt": "prompt kid"});
        let main = Turn::new("main", 1000)
            .calls("task", "Task", &args, "found", &how)
            .ends([100, 10, 0, 0, 0]);
        home.write("main", 0, &[main], 0);
        home.write("kid", 1100, &[Turn::new("kid", 1200).says("found")], 0);
        let meta = json!({"createdAtMs": START + 1100, "workspacePaths": ["/w"]});
        fs::write(home.chat("kid").join("meta.json"), meta.to_string()).unwrap();
        home.list(
            "kid",
            &json!({"parent": {"parentSessionId": "main", "parentToolCallId": "task"}}),
        );
        let usage = json!({"turns": [
            {"turnId": "usage:kid:34:0:1797969279985", "endedAt": "2026-12-22T19:54:39Z",
                "inputTokens": 40, "outputTokens": 4, "cachedReadTokens": 30, "primaryModelId": "grok-x"},
            {"turnId": "main", "inputTokens": 100, "outputTokens": 10}]});
        fs::write(home.chat("main").join("usage.json"), usage.to_string()).unwrap();
        home.read();
        assert_eq!(
            home.in_order("kid"),
            [
                "user_msg prompt kid",
                "assistant_msg found",
                "usage 10 4 30 0 0"
            ]
        );
        assert_eq!(home.in_order("main").last().unwrap(), "usage 100 10 0 0 0");
        let kid = home.session("kid");
        assert_eq!(kid.title, None);
        let main = derive_session_uid("t", HARNESS, "main");
        assert_eq!(kid.parent_session_uid, Some(main));
        assert_eq!(kid.parent_link, Some(SessionLink::SubAgent));
        assert_eq!(kid.parent_call_id.as_deref(), Some("task"));
        assert!(home.read().is_empty());
    }

    #[test]
    fn going_back_keeps_the_dropped_turn_before_the_new_one() {
        let mut home = Home::new();
        let old = Turn::new("two", 3000).says("old").ends([1, 1, 0, 0, 0]);
        home.write("a", 0, &[first(), old], 0);
        home.read();
        let hand = Turn::by_hand("ls", "files", 0);
        let new = Turn::new("three", 6000).says("new").runs("c4", 0);
        home.write("a", 0, &[first(), hand, new], 0);
        assert_eq!(home.read().len(), 6);
        let all = home.in_order("a");
        let place = |text: &str| all.iter().position(|e| e.contains(text)).unwrap();
        assert!(place("old") < place("prompt three") && place("prompt three") < place("new"));
        assert!(place("done") < place(r#""ls""#) && place(r#""ls""#) < place("new"));
        assert_eq!(all.iter().filter(|e| e.contains("Shell")).count(), 4);
    }

    #[test]
    fn a_failed_prompt_shows_its_error_and_a_stopped_one_is_no_error() {
        let mut home = Home::new();
        let failed = Turn::new("one", 1000).stops(3, "API error (status 400)");
        let stopped = Turn::new("two", 2000).stops(2, "cancelled from grok TUI");
        home.write("a", 0, &[failed, stopped], 0);
        assert_eq!(
            home.read(),
            [
                "user_msg prompt one",
                "error API error (status 400)",
                "user_msg prompt two",
                "meta cancelled from grok TUI",
            ]
        );
    }

    #[test]
    fn every_outcome_of_a_call_has_its_status() {
        let ways = [
            (json!({"outputDigest": {"success": {}}}), ToolStatus::Ok),
            (json!({"output": {"success": {}}}), ToolStatus::Ok),
            (
                json!({"output": {"error": {}}, "isError": true}),
                ToolStatus::Error,
            ),
            (
                json!({"outputDigest": {"success": {"isError": true}}}),
                ToolStatus::Error,
            ),
            (
                json!({"outputDigest": {"spawnError": {}}}),
                ToolStatus::Error,
            ),
            (
                json!({"outputDigest": {"timeout": {}}}),
                ToolStatus::Timeout,
            ),
            (
                json!({"outputDigest": {"rejected": {}}, "isError": true}),
                ToolStatus::Denied,
            ),
            (
                json!({"outputDigest": {"new kind": {}}, "isError": true}),
                ToolStatus::Error,
            ),
            (Value::Null, ToolStatus::Error),
        ];
        for (details, status) in ways {
            assert_eq!(outcome_of(&details).0, status, "{details}");
        }
    }

    #[test]
    fn a_long_chat_is_read_in_parts_and_a_damaged_one_does_not_stop_the_reader() {
        let mut home = Home::new();
        let mut long = Turn::new("long", 1000);
        for i in 0..400 {
            long = long.runs(&format!("c{i}"), i % 2);
        }
        home.write("a", 0, &[long.ends([1, 1, 0, 0, 0])], 0);
        assert_eq!(home.read().len(), 802);

        let db = Home::open(&home.chat("a").join(CHAT_DATABASE));
        db.execute(
            "UPDATE cursorDiskKV SET value = substr(value, 1, length(value) / 2)",
            [],
        )
        .unwrap();
        home.checkpoints.clear();
        home.read();
        db.execute("DELETE FROM cursorDiskKV", []).unwrap();
        home.checkpoints.clear();
        assert!(home.read().is_empty());
    }

    #[test]
    fn what_has_no_time_or_a_plan_is_named() {
        let home = Home::new();
        let plan = json!({"todos": [{"content": "old"}]});
        let turns = [
            Turn::new("a", 0).says("old").ends([1, 1, 0, 0, 0]),
            Turn::new("b", 7_200_000)
                .says("new")
                .calls(
                    "t",
                    "TodoWrite",
                    &plan,
                    "done",
                    &json!({"output": {"success": {}}}),
                )
                .ends([1, 1, 0, 0, 0]),
            Turn::by_hand("make", "out", 0),
        ];
        home.write("c1", 0, &turns, 0);
        let mut cfg = DiscoveryConfig::from_env();
        cfg.home_dir = home.dir.path().into();
        cfg.extra_harness_dirs.clear();
        let source = GrokAdapter.discover(&cfg).remove(0);
        let out = GrokAdapter.poll_incremental("t", &source, None).unwrap();
        let events = out.events.iter();
        let named = events.filter(|e| out.undated.contains(&e.event_uid));
        let mut named: Vec<&str> = named.map(|e| e.text_body.as_str()).collect();
        named.sort_unstable();
        let shown = r#"TodoWrite({"todos":[{"content":"old"}]})"#;
        assert_eq!(
            named,
            [r#"Shell({"command":"make"})"#, shown, "done", "out"]
        );
        assert!(!out.undated.contains(&out.sessions[0].session_uid));
    }
}
