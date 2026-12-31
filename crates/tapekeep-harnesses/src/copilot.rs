use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::{
    EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, SessionLink, SessionUpsert,
    ToolCallRecord, ToolStatus, UsageRecord, blake3_hex, derive_error_fingerprint,
    derive_event_uid, derive_session_uid, token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::parsers::{
    compact_preview, exit_code, exit_code_in, extract_file_touches, parse_timestamp, truncate_chars,
};
use crate::safe_fs::{open_regular_path, resolve_repo_context};
use crate::{
    AdapterTier, CopilotAdapter, DiscoveredSource, DiscoveryConfig, HarnessAdapter, HarnessError,
    PollOutput, canonical_or_clone, closed, collect_files_with_ext, copilot_events, dedup_paths,
    vscode_workspace_folder,
};

pub(crate) const HARNESS: HarnessKind = HarnessKind::Copilot;
const MAX_CHAT_FILE_BYTES: u64 = 512 * 1024 * 1024;
// why: the server refuses a batch over 10 MiB, and a batch holds the text and the raw JSON
const MAX_BYTES_PER_READ: usize = 3 * 1024 * 1024;
const MAX_RAW_EVENT_BYTES: usize = 1024 * 1024;
const MAX_RAW_STRING_BYTES: usize = 64 * 1024;
const MAX_TEXT_CHARS: usize = 256 * 1024;
const EDIT_KINDS: [&str; 3] = ["textEditGroup", "notebookEditGroup", "workspaceEdit"];
// why: VS Code saves an open chat once a minute, so ten quiet minutes means it was closed mid-reply
const ABANDONED_AFTER_NS: i64 = 10 * 60 * 1_000_000_000;

impl HarnessAdapter for CopilotAdapter {
    fn kind(&self) -> HarnessKind {
        HARNESS
    }

    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }

    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut roots: Vec<PathBuf> = cfg.vscode_user_dir.iter().cloned().collect();
        roots.push(cfg.home_dir.join(".copilot"));
        roots.extend(cfg.extra_dirs_for(HARNESS).iter().cloned());

        let mut found = Found::default();
        for root in dedup_paths(roots) {
            for child in ["", "workspaceStorage"] {
                for workspace in subfolders(&root.join(child)) {
                    found.add_chats(&workspace.join("chatSessions"));
                }
            }
            found.add_chats(&root.join("globalStorage/emptyWindowChatSessions"));
            found.add_event_logs(&root.join("session-state"));
            match root.file_name().and_then(|n| n.to_str()) {
                Some("chatSessions" | "emptyWindowChatSessions") => found.add_chats(&root),
                Some("session-state") => found.add_event_logs(&root),
                _ => {}
            }
        }
        found.sources
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        if copilot_events::is_event_log(&source.path) {
            copilot_events::poll_event_log(namespace, source, prev)
        } else {
            poll_chat(namespace, source, prev, Utc::now())
        }
    }
}

fn subfolders(dir: &Path) -> Vec<PathBuf> {
    let mut entries = closed::list(dir);
    entries.retain(|e| closed::look_at(e).is_ok_and(|m| m.is_dir()));
    entries
}

#[derive(Default)]
struct Found {
    seen: HashSet<PathBuf>,
    sources: Vec<DiscoveredSource>,
}

impl Found {
    fn add_chats(&mut self, dir: &Path) {
        let repo = dir
            .parent()
            .and_then(vscode_workspace_folder)
            .and_then(|f| resolve_repo_context(&f))
            .and_then(|r| r.repo_slug);
        for ext in ["jsonl", "json"] {
            collect_files_with_ext(dir, ext, 1, &mut |path, size| {
                self.add(path, size, "VS Code Copilot chat", repo.clone());
            });
        }
    }

    fn add_event_logs(&mut self, dir: &Path) {
        collect_files_with_ext(dir, "jsonl", 2, &mut |path, size| {
            if copilot_events::is_event_log(&path) {
                self.add(path, size, "Copilot agent event log", None);
            }
        });
    }

    fn add(&mut self, path: PathBuf, size_bytes: u64, note: &str, repo_slug: Option<String>) {
        if !self.seen.insert(canonical_or_clone(&path)) {
            return;
        }
        self.sources.push(DiscoveredSource {
            source_id: format!("copilot:{}", blake3_hex(path.to_string_lossy().as_bytes())),
            harness: HARNESS,
            tier: AdapterTier::Tier1Verified,
            path,
            size_bytes,
            note: note.into(),
            repo_slug,
        });
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Next {
    #[default]
    WhenChanged,
    WhenAbandoned,
    Now,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ReadState {
    next: Next,
    done: HashSet<String>,
    sent: HashSet<String>,
}

fn short_hash(id: &str) -> String {
    blake3_hex(id.as_bytes())[..12].to_string()
}

fn poll_chat(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
    now: DateTime<Utc>,
) -> Result<PollOutput, HarnessError> {
    let (mut file, ident) = open_regular_path(&source.path, MAX_CHAT_FILE_BYTES)?;
    let mut state: ReadState = prev
        .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
        .unwrap_or_default();
    let now_ns = now.timestamp_nanos_opt().unwrap_or(i64::MAX);
    let is_abandoned = now_ns.saturating_sub(ident.mtime_ns) >= ABANDONED_AFTER_NS;
    let is_unchanged =
        prev.is_some_and(|cp| cp.mtime_ns == ident.mtime_ns && cp.size_bytes == ident.size_bytes);
    let is_waiting = match state.next {
        Next::WhenChanged => true,
        Next::WhenAbandoned => !is_abandoned,
        Next::Now => false,
    };
    if is_unchanged && is_waiting {
        return Ok(PollOutput::default());
    }

    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let raw = String::from_utf8_lossy(&bytes);
    let is_log = source.path.extension().is_some_and(|e| e == "jsonl");
    let chat = if is_log {
        replay_log(&raw)
    } else {
        serde_json::from_str(&raw).ok()
    };
    let Some(chat) = chat else {
        return Ok(PollOutput::default());
    };
    let session = chat_session(namespace, source, &chat);
    let requests = chat["requests"].as_array().map_or(&[][..], Vec::as_slice);

    let mut events = Vec::new();
    let mut sessions = vec![session.clone()];
    let mut undated = HashSet::new();
    if session.parent_link == Some(SessionLink::Fork) || !tells_start(&chat) {
        undated.insert(session.session_uid.clone());
    }
    let mut size = 0;
    let mut transcript = None;
    state.next = Next::WhenChanged;
    'requests: for (index, request) in requests.iter().enumerate() {
        let id = request["requestId"]
            .as_str()
            .map_or_else(|| format!("request:{index}"), str::to_string);
        if state.done.contains(&short_hash(&id)) {
            continue;
        }
        let is_over = index + 1 < requests.len() || is_finished(request, is_log);
        let is_readable = is_over || is_abandoned;
        let mut found = RequestEvents::new(&session, index, &id, request);
        let is_from_older_chat = is_from_another_chat(request, &session.external_session_id);
        found.add_prompt();
        let mut found_events = Vec::new();
        if is_readable {
            found.add_reply(is_over);
            for helper in helper_sessions(namespace, &session, request) {
                let said = transcript.get_or_insert_with(|| Transcript::beside(&source.path));
                let mut inside = RequestEvents::new(&helper.session, 0, &id, request);
                inside.is_dated = helper.call["startedAt"].is_number();
                if !inside.is_dated || is_from_older_chat {
                    undated.insert(helper.session.session_uid.clone());
                }
                inside.add_helper(&helper, said);
                found_events.append(&mut inside.events);
                undated.extend(inside.undated);
                sessions.push(helper.session);
            }
        }
        found_events.splice(0..0, found.events);
        undated.extend(found.undated);
        if is_from_older_chat {
            undated.extend(found_events.iter().map(|e| e.event_uid.clone()));
        }
        for ev in found_events {
            let key = short_hash(&ev.event_uid);
            if state.sent.contains(&key) {
                continue;
            }
            if size >= MAX_BYTES_PER_READ {
                state.next = Next::Now;
                break 'requests;
            }
            size += ev.raw_verbatim_json.len() + ev.text_body.len();
            state.sent.insert(key);
            events.push(ev);
        }
        if is_over {
            state.done.insert(short_hash(&id));
            state.sent.clear();
        } else if !is_abandoned {
            state.next = Next::WhenAbandoned;
        }
    }

    let more = matches!(state.next, Next::Now);
    let is_used = |uid: &str| events.iter().any(|e| e.session_uid == uid);
    sessions.retain(|s| is_used(&s.session_uid));
    Ok(PollOutput {
        sessions,
        events,
        next_checkpoint: Some(SourceCheckpoint {
            source_id: source.source_id.clone(),
            harness: HARNESS.as_str().into(),
            path: source.path.display().to_string(),
            dev_id: ident.dev_id,
            inode: ident.inode,
            header_blake3: String::new(),
            byte_offset: ident.size_bytes,
            line_num: requests.len() as u64,
            last_rowid: 0,
            last_updated_ts: 0,
            snapshot_hash: serde_json::to_string(&state).unwrap_or_default(),
            mtime_ns: ident.mtime_ns,
            size_bytes: ident.size_bytes,
        }),
        more,
        undated,
        ..PollOutput::default()
    }
    .mark_retelling())
}

fn tells_start(chat: &Value) -> bool {
    let first = &chat["requests"][0];
    [&chat["creationDate"], &first["timestamp"]]
        .into_iter()
        .any(|time| parse_timestamp(Some(time)).is_some())
}

// why: in a fork new answers name the older chat too, so its name only counts when the end is unknown
fn is_from_another_chat(request: &Value, id: &str) -> bool {
    if let Some(ended) = request["modelState"]["completedAt"].as_f64() {
        return request["timestamp"]
            .as_f64()
            .is_some_and(|began| ended <= began);
    }
    let written_in = request["result"]["metadata"]["sessionId"].as_str();
    written_in.is_some_and(|from| !from.is_empty() && from != id)
}

fn replay_log(raw: &str) -> Option<Value> {
    let mut chat = None;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(Value::Object(entry)) = serde_json::from_str(line) else {
            break;
        };
        let mut entry = Value::Object(entry);
        let value = entry["v"].take();
        if entry["kind"] == 0 {
            chat = Some(value);
            continue;
        }
        let path = entry["k"].as_array().map_or(&[][..], Vec::as_slice);
        let Some(place) = chat.as_mut().and_then(|c| walk_to(c, path)) else {
            break;
        };
        match entry["kind"].as_i64() {
            Some(1) => *place = value,
            Some(2) => {
                if !place.is_array() {
                    *place = json!([]);
                }
                if let (Some(list), Value::Array(added)) = (place.as_array_mut(), value) {
                    if let Some(keep) = entry["i"].as_u64() {
                        list.truncate(usize::try_from(keep).unwrap_or(usize::MAX));
                    }
                    list.extend(added);
                }
            }
            Some(3) => *place = Value::Null,
            _ => {}
        }
    }
    chat
}

fn walk_to<'a>(root: &'a mut Value, path: &[Value]) -> Option<&'a mut Value> {
    path.iter().try_fold(root, |at, step| match (at, step) {
        (Value::Object(fields), Value::String(key)) => {
            Some(fields.entry(key.clone()).or_insert(Value::Null))
        }
        (Value::Array(items), Value::Number(n)) => {
            let index = usize::try_from(n.as_u64()?).ok()?;
            if index == items.len() {
                items.push(Value::Null);
            }
            items.get_mut(index)
        }
        _ => None,
    })
}

fn chat_session(namespace: &str, source: &DiscoveredSource, chat: &Value) -> SessionUpsert {
    let file_name = source.path.file_stem().and_then(|s| s.to_str());
    let id = chat["sessionId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(file_name)
        .unwrap_or("copilot-session");
    let requests = chat["requests"].as_array().map_or(&[][..], Vec::as_slice);
    // why: in a fork every answer still names the chat it was copied from
    let forked_from = requests
        .iter()
        .rev()
        .find_map(|r| r["result"]["metadata"]["sessionId"].as_str())
        .filter(|from| !from.is_empty() && *from != id);
    let folder = source
        .path
        .ancestors()
        .nth(2)
        .and_then(vscode_workspace_folder)
        .or_else(|| crate::decode_file_uri_to_path(chat["workingDirectory"].as_str()?));
    let title = [&chat["customTitle"], &chat["computedTitle"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|t| !t.trim().is_empty());
    SessionUpsert {
        session_uid: derive_session_uid(namespace, HARNESS, id),
        harness: HARNESS,
        external_session_id: id.to_string(),
        parent_session_uid: forked_from.map(|from| derive_session_uid(namespace, HARNESS, from)),
        parent_link: forked_from.map(|_| SessionLink::Fork),
        parent_call_id: None,
        title: title.map(str::to_string),
        repo_slug: source.repo_slug.clone().or_else(|| {
            folder
                .as_deref()
                .and_then(resolve_repo_context)
                .and_then(|r| r.repo_slug)
        }),
        git_branch: None,
        cwd_hash: folder.map(|f| blake3_hex(f.to_string_lossy().as_bytes())[..16].to_string()),
        primary_model: requests.iter().rev().find_map(request_model),
        visibility: None,
        title_from_tool: false,
        started_at: parse_timestamp(chat.get("creationDate"))
            .or_else(|| parse_timestamp(requests.first()?.get("timestamp")))
            .unwrap_or_else(Utc::now),
    }
}

struct HelperRun<'a> {
    session: SessionUpsert,
    call_id: &'a str,
    call: &'a Value,
    parts: Vec<&'a Value>,
}

struct Said {
    text: String,
    at: Option<DateTime<Utc>>,
    calls: Vec<String>,
}

#[derive(Default)]
struct Transcript {
    said: Vec<Said>,
}

impl Transcript {
    // why: the chat file leaves out what a helper says before a tool call; VS Code keeps that only here
    fn beside(chat: &Path) -> Self {
        let workspace = chat.parent().and_then(Path::parent);
        let Some((workspace, name)) = workspace.zip(chat.file_stem()) else {
            return Self::default();
        };
        let path = workspace
            .join("GitHub.copilot-chat/transcripts")
            .join(name)
            .with_extension("jsonl");
        let mut bytes = Vec::new();
        let is_read = open_regular_path(&path, MAX_CHAT_FILE_BYTES)
            .is_ok_and(|(mut file, _)| file.read_to_end(&mut bytes).is_ok());
        if !is_read {
            return Self::default();
        }
        let raw = String::from_utf8_lossy(&bytes);
        let lines = raw.lines().filter(|l| l.contains("\"assistant.message\""));
        let said = lines
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["type"] == "assistant.message")
            .filter_map(|entry| {
                let text = entry["data"]["content"].as_str()?;
                let requests = entry["data"]["toolRequests"].as_array()?;
                let ids = requests.iter().filter_map(|r| r["toolCallId"].as_str());
                (!text.trim().is_empty()).then(|| Said {
                    text: text.to_string(),
                    at: parse_timestamp(entry.get("timestamp")),
                    calls: ids.map(|id| plain_call_id(id).to_string()).collect(),
                })
            })
            .collect();
        Self { said }
    }

    fn before(&self, call: &str) -> Option<&Said> {
        let mut found = self
            .said
            .iter()
            .filter(|s| s.calls.iter().any(|c| c == call));
        found.next().filter(|_| found.next().is_none())
    }
}

fn response_parts(request: &Value) -> &[Value] {
    match &request["response"] {
        Value::Array(parts) => parts,
        Value::Null => &[],
        one => std::slice::from_ref(one),
    }
}

// why: VS Code names the helper on its tool calls, but not on the file edit that follows such a call
fn part_helpers(parts: &[Value]) -> Vec<Option<&str>> {
    let mut last = None;
    parts
        .iter()
        .map(|part| {
            let named = part["subAgentInvocationId"].as_str().map(plain_call_id);
            if !EDIT_KINDS.contains(&part["kind"].as_str().unwrap_or("")) {
                last = named;
            }
            named.or(last)
        })
        .collect()
}

fn helper_sessions<'a>(
    namespace: &str,
    main: &SessionUpsert,
    request: &'a Value,
) -> Vec<HelperRun<'a>> {
    let parts = response_parts(request);
    let owners = part_helpers(parts);
    let uid_of = |call: &str| {
        let id = format!("{}:{call}", main.external_session_id);
        (derive_session_uid(namespace, HARNESS, &id), id)
    };
    let is_start = |part: &Value| part["toolSpecificData"]["kind"] == "subagent";
    let starts = parts.iter().zip(&owners).filter(|(p, _)| is_start(p));
    starts
        .filter_map(|(call, owner)| {
            let call_id = shown_call_id(call).filter(|id| !id.is_empty())?;
            let details = &call["toolSpecificData"];
            let title = [&details["description"], &details["agentName"]]
                .into_iter()
                .filter_map(Value::as_str)
                .find(|t| !t.trim().is_empty());
            let model = details["modelId"]
                .as_str()
                .or_else(|| details["modelName"].as_str());
            let (session_uid, external_session_id) = uid_of(call_id);
            let session = SessionUpsert {
                session_uid,
                external_session_id,
                parent_session_uid: Some(
                    owner
                        .filter(|by| *by != call_id)
                        .map_or_else(|| main.session_uid.clone(), |by| uid_of(by).0),
                ),
                parent_link: Some(SessionLink::SubAgent),
                parent_call_id: Some(call_id.to_string()),
                title: title.map(str::to_string),
                primary_model: model
                    .map(short_model_name)
                    .or_else(|| main.primary_model.clone()),
                started_at: parse_timestamp(call.get("startedAt")).unwrap_or(main.started_at),
                ..main.clone()
            };
            let own = parts.iter().zip(&owners);
            Some(HelperRun {
                session,
                call_id,
                call,
                parts: own
                    .filter(|(_, o)| **o == Some(call_id))
                    .map(|(p, _)| p)
                    .collect(),
            })
        })
        .collect()
}

fn is_finished(request: &Value, is_log: bool) -> bool {
    match request["modelState"]["value"].as_i64() {
        Some(state) => matches!(state, 1..=3),
        None => !is_log || !request["result"].is_null() || request["isCanceled"] == true,
    }
}

// why: a fork copies the old requests, already counted there, and gives them one time for start and end
fn is_copied(request: &Value) -> bool {
    let ended = &request["modelState"]["completedAt"];
    ended.is_number() && *ended == request["timestamp"]
}

fn request_model(request: &Value) -> Option<String> {
    let served = request["result"]["metadata"]["resolvedModel"].as_str();
    served
        .or_else(|| request["modelId"].as_str())
        .map(short_model_name)
}

pub(crate) fn short_model_name(id: &str) -> String {
    id.rsplit('/').next().unwrap_or(id).to_string()
}

struct RequestEvents<'a> {
    session: &'a SessionUpsert,
    request: &'a Value,
    id: &'a str,
    first_seq: i64,
    part: usize,
    model: Option<String>,
    clock: DateTime<Utc>,
    is_dated: bool,
    undated: HashSet<String>,
    text: String,
    texts_sent: usize,
    thoughts: String,
    thoughts_sent: usize,
    events: Vec<EventRecord>,
}

impl<'a> RequestEvents<'a> {
    fn new(session: &'a SessionUpsert, index: usize, id: &'a str, request: &'a Value) -> Self {
        let own_time = parse_timestamp(request.get("timestamp"));
        Self {
            session,
            request,
            id,
            first_seq: index as i64 * 1000,
            part: 0,
            model: request_model(request),
            clock: own_time.unwrap_or(session.started_at),
            is_dated: own_time.is_some(),
            undated: HashSet::new(),
            text: String::new(),
            texts_sent: 0,
            thoughts: String::new(),
            thoughts_sent: 0,
            events: Vec::new(),
        }
    }

    fn push(
        &mut self,
        key: &str,
        kind: EventKind,
        role: &str,
        text: &str,
        raw: Value,
    ) -> &mut EventRecord {
        let position = self.events.len();
        let event_uid = derive_event_uid(
            &self.session.session_uid,
            &format!("copilot:{}:{key}", self.id),
        );
        if !self.is_dated {
            self.undated.insert(event_uid.clone());
        }
        self.events.push(EventRecord {
            event_uid,
            session_uid: self.session.session_uid.clone(),
            seq_num: self.first_seq + position.min(999) as i64,
            parent_event_uid: None,
            event_kind: kind,
            role: Some(role.into()),
            model: (role != "user").then(|| self.model.clone()).flatten(),
            occurred_at: self.clock,
            text_body: truncate_chars(text, MAX_TEXT_CHARS),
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

    fn add_prompt(&mut self) {
        let message = &self.request["message"];
        let text = message.as_str().or_else(|| message["text"].as_str());
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            return;
        };
        let (kind, role) = if self.request["isSystemInitiated"] == true {
            (EventKind::Meta, "system")
        } else {
            (EventKind::UserMsg, "user")
        };
        // why: the other fields change while the reply is written
        let kept = ["timestamp", "message", "variableData", "modeInfo"];
        let kept = kept.map(|k| (k.to_string(), self.request[k].clone()));
        let mut raw: serde_json::Map<String, Value> = kept.into_iter().collect();
        raw.insert("request".into(), json!(self.id));
        self.push("prompt", kind, role, text, Value::Object(raw));
    }

    fn add_helper(&mut self, helper: &HelperRun<'_>, transcript: &Transcript) {
        let details = &helper.call["toolSpecificData"];
        self.model = helper.session.primary_model.clone();
        self.clock = helper.session.started_at;
        let raw = |field: &str| json!({"helper": helper.call_id, field: details[field]});
        let text = |field: &str| details[field].as_str().filter(|t| !t.trim().is_empty());
        if let Some(prompt) = text("prompt") {
            let key = format!("helper:{}:prompt", helper.call_id);
            self.push(&key, EventKind::UserMsg, "user", prompt, raw("prompt"));
        }
        let shown: String = helper.parts.iter().filter_map(|p| part_text(p)).collect();
        let mut sent: Vec<&Said> = Vec::new();
        for (n, part) in helper.parts.iter().enumerate() {
            self.part = n;
            if let Some(call) = shown_call_id(part) {
                self.flush();
                let said = transcript.before(call).filter(|s| {
                    call != helper.call_id
                        && !shown.contains(s.text.trim())
                        && !sent.iter().any(|old| std::ptr::eq(*old, *s))
                });
                if let Some(said) = said {
                    sent.push(said);
                    self.clock = self.clock.max(said.at.unwrap_or(self.clock));
                    let key = format!("helper:{}:before:{call}", helper.call_id);
                    let raw = json!({"helper": helper.call_id, "before": call, "text": said.text});
                    self.push(&key, EventKind::AssistantMsg, "assistant", &said.text, raw);
                }
                self.add_tool(part, None);
            } else {
                self.add_part(part);
            }
        }
        self.flush();
        let ended = parse_timestamp(helper.call.get("completedAt"));
        self.clock = self.clock.max(ended.unwrap_or(self.clock));
        self.is_dated |= ended.is_some();
        if let Some(answer) = text("result") {
            let key = format!("helper:{}:answer", helper.call_id);
            let kind = EventKind::AssistantMsg;
            self.push(&key, kind, "assistant", answer, raw("result"));
        }
    }

    fn add_reply(&mut self, is_over: bool) {
        let request = self.request;
        let result = &request["result"];
        let calls = requested_calls(&result["metadata"]);
        let all_parts = response_parts(request);
        let parts: Vec<&Value> = all_parts
            .iter()
            .zip(part_helpers(all_parts))
            .filter_map(|(part, helper)| helper.is_none().then_some(part))
            .collect();
        let shown_at: HashMap<&str, usize> = parts
            .iter()
            .enumerate()
            .filter_map(|(n, p)| Some((shown_call_id(p)?, n)))
            .collect();
        let last_text = parts.iter().rposition(|p| part_text(p).is_some());
        let mut hidden: BTreeMap<usize, Vec<&Call<'_>>> = BTreeMap::new();
        for call in calls.iter().filter(|c| !shown_at.contains_key(c.id)) {
            let neighbour = calls
                .iter()
                .take_while(|c| c.id != call.id)
                .filter(|c| c.round == call.round)
                .filter_map(|c| shown_at.get(c.id))
                .last();
            let place = neighbour.map(|n| n + 1).or(last_text);
            hidden
                .entry(place.unwrap_or(parts.len()))
                .or_default()
                .push(call);
        }

        for n in 0..=parts.len() {
            self.part = n;
            for call in hidden.get(&n).into_iter().flatten() {
                self.flush();
                self.add_tool(&Value::Null, Some(call));
            }
            let Some(part) = parts.get(n) else {
                break;
            };
            if let Some(id) = shown_call_id(part) {
                self.flush();
                self.add_tool(part, calls.iter().find(|c| c.id == id));
            } else {
                self.add_part(part);
            }
        }

        if let Some(end) = parse_timestamp(request["modelState"].get("completedAt")) {
            self.clock = self.clock.max(end);
            self.is_dated = true;
        }
        self.flush();
        if let Some(message) = result["errorDetails"]["message"].as_str() {
            let raw = json!({"request": self.id, "errorDetails": result["errorDetails"]});
            self.push("error", EventKind::Error, "system", message, raw);
        }
        if is_over && !is_copied(request) {
            self.add_usage();
        }
    }

    fn add_part(&mut self, part: &Value) {
        match part["kind"].as_str() {
            Some("thinking") => {
                let thought = match &part["value"] {
                    Value::Array(lines) => lines.iter().filter_map(Value::as_str).collect(),
                    one => one.as_str().unwrap_or("").to_string(),
                };
                if !thought.is_empty() {
                    self.flush_text();
                    self.thoughts.push_str(&thought);
                }
            }
            Some("textEditGroup" | "notebookEditGroup") => self.add_edit(&part["uri"]),
            Some("workspaceEdit") => {
                for edit in part["edits"].as_array().into_iter().flatten() {
                    let new = &edit["newResource"];
                    self.add_edit(if new.is_null() {
                        &edit["oldResource"]
                    } else {
                        new
                    });
                }
            }
            Some(kind @ ("warning" | "info")) => {
                self.flush();
                let text = markdown(&part["content"]).unwrap_or("").to_string();
                let key = format!("{kind}:{}", self.part);
                self.push(&key, EventKind::Meta, "system", &text, part.clone());
            }
            _ => {
                if let Some(text) = part_text(part) {
                    self.flush_thoughts();
                    self.text.push_str(&text);
                }
            }
        }
    }

    fn add_edit(&mut self, uri: &Value) {
        let path = uri["fsPath"].as_str().or_else(|| uri["path"].as_str());
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            return;
        };
        let is_known = self
            .events
            .iter()
            .flat_map(|e| &e.files_touched)
            .any(|f| f.path_rel == path && f.op != FileOp::Read);
        if is_known {
            return;
        }
        if !self
            .events
            .iter()
            .any(|e| e.event_kind != EventKind::UserMsg)
        {
            self.flush();
        }
        let touched = FileTouchRecord {
            path_rel: path.to_string(),
            op: FileOp::Edit,
        };
        let editor = self
            .events
            .iter_mut()
            .rfind(|e| matches!(e.event_kind, EventKind::ToolCall | EventKind::AssistantMsg));
        if let Some(ev) = editor {
            ev.files_touched.push(touched);
        } else {
            let raw = json!({"request": self.id, "edited": uri});
            let key = format!("edit:{path}");
            let text = format!("Edited {path}");
            self.push(&key, EventKind::AssistantMsg, "assistant", &text, raw)
                .files_touched
                .push(touched);
        }
    }

    fn flush(&mut self) {
        self.flush_thoughts();
        self.flush_text();
    }

    fn flush_thoughts(&mut self) {
        let text = std::mem::take(&mut self.thoughts);
        if !text.trim().is_empty() {
            let key = format!("thinking:{}", self.thoughts_sent);
            self.thoughts_sent += 1;
            let raw = json!({"request": self.id, "thinking": text});
            self.push(&key, EventKind::Thinking, "assistant", &text, raw);
        }
    }

    fn flush_text(&mut self) {
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            let key = format!("text:{}", self.texts_sent);
            self.texts_sent += 1;
            let raw = json!({"request": self.id, "text": text});
            self.push(&key, EventKind::AssistantMsg, "assistant", &text, raw);
        }
    }

    fn add_tool(&mut self, part: &Value, call: Option<&Call<'_>>) {
        let id = call
            .map(|c| c.id)
            .or_else(|| part["toolCallId"].as_str())
            .unwrap_or("");
        let shown_name = shown_tool_name(part["toolId"].as_str().unwrap_or("unknown"));
        let name = call.map_or(shown_name.as_str(), |c| c.name);
        let details = &part["toolSpecificData"];
        let args = call.map_or_else(
            || match &details["rawInput"] {
                Value::Null => details["commandLine"]["original"].clone(),
                raw => raw.clone(),
            },
            |c| c.args.clone(),
        );
        let shown = markdown(&part["invocationMessage"]).unwrap_or("");
        let text = if args.is_null() {
            format!("{name}({shown})")
        } else {
            format!("{name}({})", compact_preview(&args, 512))
        };

        let started = parse_timestamp(part.get("startedAt"));
        let ended = parse_timestamp(part.get("completedAt"));
        self.clock = self.clock.max(started.unwrap_or(self.clock));
        self.is_dated |= started.is_some();
        let outcome = tool_outcome(part, call.map(|c| c.output.as_str()));
        let mut record = ToolCallRecord {
            started_session_uid: None,
            call_id: Some(id.to_string()).filter(|s| !s.is_empty()),
            tool_name: name.to_string(),
            status: outcome
                .as_ref()
                .map_or(ToolStatus::Unknown, |_| ToolStatus::Ok),
            exit_code: None,
            duration_ms: None,
            error_fingerprint: None,
            error_summary: None,
        };
        let key = if id.is_empty() {
            format!("tool:{}", self.part)
        } else {
            format!("tool:{id}")
        };
        let raw = json!({"request": self.id, "call": call.map(|c| c.raw), "shown": part});
        let event = self.push(&key, EventKind::ToolCall, "assistant", &text, raw);
        touch_files(name, &args, &mut event.files_touched);
        event.tool_call = Some(record.clone());

        let Some(outcome) = outcome else {
            return;
        };
        self.clock = self.clock.max(ended.unwrap_or(self.clock));
        self.is_dated |= ended.is_some();
        record.status = outcome.status;
        record.exit_code = outcome.exit_code;
        record.duration_ms = started
            .zip(ended)
            .map(|(from, to)| (to - from).num_milliseconds().max(0));
        let raw = json!({"request": self.id, "result_of": id, "output": outcome.text});
        self.push_result(&format!("{key}:result"), record, &outcome.text, raw);
    }

    fn push_result(&mut self, key: &str, mut record: ToolCallRecord, output: &str, raw: Value) {
        let kind = describe_failure(&mut record, output);
        self.push(key, kind, "tool", output, raw).tool_call = Some(record);
    }

    fn add_usage(&mut self) {
        let request = self.request;
        let metadata = &request["result"]["metadata"];
        let count = |own: &str, older: &str| {
            token_count(request[own].as_i64().or_else(|| metadata[older].as_i64()))
        };
        let usage = UsageRecord {
            dedup_key: format!("copilot:{}:{}", self.session.external_session_id, self.id),
            input_tokens: count("promptTokens", "promptTokens"),
            output_tokens: count("completionTokens", "outputTokens"),
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        };
        if usage.input_tokens + usage.output_tokens == 0 {
            return;
        }
        let raw = json!({
            "request": self.id,
            "promptTokens": usage.input_tokens,
            "completionTokens": usage.output_tokens,
        });
        self.push("usage", EventKind::Usage, "assistant", "", raw)
            .usage = Some(usage);
    }
}

pub(crate) fn describe_failure(record: &mut ToolCallRecord, output: &str) -> EventKind {
    if record.status != ToolStatus::Error {
        return EventKind::ToolResult;
    }
    let summary = truncate_chars(output, 400);
    record.error_fingerprint = Some(derive_error_fingerprint(&record.tool_name, &summary));
    record.error_summary = Some(summary);
    EventKind::Error
}

struct Call<'a> {
    round: usize,
    id: &'a str,
    name: &'a str,
    args: Value,
    output: String,
    raw: &'a Value,
}

// why: a call that fails before it starts is missing from the visible reply and only listed here
fn requested_calls(metadata: &Value) -> Vec<Call<'_>> {
    let outputs: HashMap<&str, &Value> = metadata["toolCallResults"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, output)| (plain_call_id(id), output))
        .collect();
    let mut calls = Vec::new();
    let rounds = metadata["toolCallRounds"].as_array();
    for (round, entry) in rounds.into_iter().flatten().enumerate() {
        for raw in entry["toolCalls"].as_array().into_iter().flatten() {
            let id = plain_call_id(raw["id"].as_str().unwrap_or(""));
            let args = match raw["arguments"].as_str() {
                Some(text) => serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
                None => raw["arguments"].clone(),
            };
            calls.push(Call {
                round,
                id,
                name: raw["name"].as_str().unwrap_or("unknown"),
                args,
                output: outputs.get(id).map(|o| output_text(o)).unwrap_or_default(),
                raw,
            });
        }
    }
    calls
}

fn plain_call_id(id: &str) -> &str {
    id.split_once("__vscode-").map_or(id, |(plain, _)| plain)
}

// why: the visible reply says `copilot_readFile` for the tool that the model calls `read_file`
fn shown_tool_name(id: &str) -> String {
    let Some(name) = id.strip_prefix("copilot_") else {
        return id.to_string();
    };
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

fn shown_call_id(part: &Value) -> Option<&str> {
    (part["kind"] == "toolInvocationSerialized")
        .then(|| plain_call_id(part["toolCallId"].as_str().unwrap_or("")))
}

fn output_text(output: &Value) -> String {
    let mut out = String::new();
    for item in output["content"].as_array().into_iter().flatten() {
        match &item["value"] {
            Value::String(text) => out.push_str(text),
            Value::Object(tree) => collect_prompt_text(&tree["node"], &mut out),
            _ => {}
        }
    }
    out
}

fn collect_prompt_text(node: &Value, out: &mut String) {
    if let Some(text) = node["text"].as_str() {
        if node["lineBreakBefore"] == true && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(text);
    }
    for child in node["children"].as_array().into_iter().flatten() {
        collect_prompt_text(child, out);
    }
}

struct Outcome {
    status: ToolStatus,
    exit_code: Option<i32>,
    text: String,
}

fn tool_outcome(part: &Value, output: Option<&str>) -> Option<Outcome> {
    let details = &part["resultDetails"];
    let mut text = output.unwrap_or("").to_string();
    if text.is_empty() {
        let shown: Vec<&str> = details["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["value"].as_str())
            .collect();
        text = shown.join("\n");
    }
    if text.is_empty() {
        let shown = part["toolSpecificData"]["terminalCommandOutput"]["text"].as_str();
        text = shown.map(without_terminal_codes).unwrap_or_default();
    }
    if text.is_empty() {
        let done = markdown(&part["pastTenseMessage"]);
        text = done.unwrap_or("").to_string();
    }
    if part["isComplete"] == false || (part.is_null() && text.is_empty()) {
        return None;
    }
    let confirmed = &part["isConfirmed"];
    let is_denied = *confirmed == false || matches!(confirmed["type"].as_i64(), Some(0 | 5));
    let exit_code = exit_code(&part["toolSpecificData"]["terminalCommandState"]["exitCode"])
        .or_else(|| {
            let is_terminal = part["toolSpecificData"]["kind"] == "terminal";
            let (_, code) = is_terminal.then(|| text.rsplit_once("exited with code "))??;
            exit_code_in(code.split_whitespace().next()?)
        });
    let is_error = details["isError"] == true
        || part["resultError"].as_str().is_some_and(|e| !e.is_empty())
        || part["resultError"] == true
        || exit_code.is_some_and(|c| c != 0)
        || text.starts_with("ERROR while calling tool");
    Some(Outcome {
        status: match (is_denied, is_error) {
            (true, _) => ToolStatus::Denied,
            (false, true) => ToolStatus::Error,
            (false, false) => ToolStatus::Ok,
        },
        exit_code,
        text,
    })
}

pub fn without_terminal_codes(shown: &str) -> String {
    let mut out = String::new();
    let mut chars = shown.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\u{1b}', Some('[')) => {
                chars.next();
                chars.by_ref().find(|c| ('@'..='~').contains(c));
            }
            ('\u{1b}', Some(']')) => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            ('\u{1b}', _) => {
                chars.next();
            }
            ('\r', Some('\n')) => {}
            _ => out.push(c),
        }
    }
    out
}

fn markdown(v: &Value) -> Option<&str> {
    v.as_str().or_else(|| v["value"].as_str())
}

fn part_text(part: &Value) -> Option<String> {
    match part["kind"].as_str() {
        None => markdown(part).map(str::to_string),
        Some("markdownContent" | "markdownVuln") => markdown(&part["content"]).map(str::to_string),
        Some("inlineReference") => {
            let target = &part["inlineReference"];
            let uri = [&target["uri"], &target["location"]["uri"], target]
                .into_iter()
                .find_map(|u| u["path"].as_str());
            let name = part["name"].as_str().or_else(|| target["name"].as_str());
            Some(format!("`{}`", name.or(uri)?))
        }
        _ => None,
    }
}

pub(crate) fn touch_files(tool: &str, args: &Value, out: &mut Vec<FileTouchRecord>) {
    extract_file_touches(tool, args, out);
    if !out.is_empty() {
        return;
    }
    let mut touch = |path: &str, op| {
        if !path.is_empty() && !out.iter().any(|f| f.path_rel == path) {
            out.push(FileTouchRecord {
                path_rel: path.to_string(),
                op,
            });
        }
    };
    let own = ["path", "filePath"].iter().find_map(|k| args[k].as_str());
    match (tool, own) {
        ("create", Some(path)) => touch(path, FileOp::Write),
        ("insert" | "insert_edit_into_file" | "edit_notebook_file", Some(path)) => {
            touch(path, FileOp::Edit);
        }
        ("multi_replace_string_in_file", _) => {
            for edit in args["replacements"].as_array().into_iter().flatten() {
                touch(edit["filePath"].as_str().unwrap_or(""), FileOp::Edit);
            }
        }
        ("apply_patch", _) => {
            let patch = args.as_str().or_else(|| args["input"].as_str());
            for line in patch.unwrap_or("").lines() {
                for (header, op) in [
                    ("*** Add File: ", FileOp::Write),
                    ("*** Update File: ", FileOp::Edit),
                    ("*** Delete File: ", FileOp::Delete),
                ] {
                    if let Some(path) = line.strip_prefix(header) {
                        touch(path.trim(), op);
                    }
                }
            }
        }
        _ => {}
    }
}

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
    use tempfile::{TempDir, tempdir};

    const CHAT: &str = include_str!("../tests/fixtures/copilot-chat.jsonl");
    const CHAT_LOG: &str = include_str!("../tests/fixtures/copilot-chat-log.jsonl");
    const EVENTS: &str = include_str!("../tests/fixtures/copilot-events.jsonl");
    const CHAT_HELPERS: &str = include_str!("../tests/fixtures/copilot-chat-helpers.jsonl");
    const TRANSCRIPT: &str =
        include_str!("../tests/fixtures/copilot-chat-helpers-transcript.jsonl");
    const EVENTS_HELPERS: &str = include_str!("../tests/fixtures/copilot-events-helpers.jsonl");
    const CHAT_FORK: &str = include_str!("../tests/fixtures/copilot-chat-fork.jsonl");
    const EVENTS_FORK: &str = include_str!("../tests/fixtures/copilot-events-fork.jsonl");

    const TRANSCRIPT_PATH: &str = "ws/GitHub.copilot-chat/transcripts/c.jsonl";

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempdir().unwrap())
        }

        fn write(&self, path: &str, content: &str) -> DiscoveredSource {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            DiscoveredSource {
                source_id: "copilot:test".into(),
                harness: HARNESS,
                tier: AdapterTier::Tier1Verified,
                path,
                size_bytes: content.len() as u64,
                note: String::new(),
                repo_slug: None,
            }
        }

        fn found(&self) -> Vec<String> {
            let mut cfg = crate::tests::empty_cfg(self.0.path());
            cfg.vscode_user_dir = Some(self.0.path().join("Code/User"));
            let found = CopilotAdapter.discover(&cfg);
            let mut names: Vec<String> = found
                .iter()
                .map(|s| s.path.strip_prefix(self.0.path()).unwrap())
                .map(crate::tests::forward)
                .collect();
            names.sort();
            names
        }
    }

    fn poll(src: &DiscoveredSource, prev: Option<&SourceCheckpoint>) -> PollOutput {
        CopilotAdapter.poll_incremental("t", src, prev).unwrap()
    }

    fn outline(events: &[EventRecord]) -> Vec<String> {
        events
            .iter()
            .map(|e| {
                let text: String = e.text_body.chars().take(48).collect();
                let status = e.tool_call.as_ref().map(|t| format!("{:?} ", t.status));
                let status = status.unwrap_or_default();
                format!("{:?} {status}{}", e.event_kind, text.replace('\n', "|"))
            })
            .collect()
    }

    fn saved(events: &[EventRecord]) -> BTreeMap<String, String> {
        let row = |e: &EventRecord| (e.event_uid.clone(), serde_json::to_string(e).unwrap());
        let rows: BTreeMap<_, _> = events.iter().map(row).collect();
        assert_eq!(rows.len(), events.len(), "an event was sent twice");
        rows
    }

    fn read_as_it_grows(name: &str, content: &str, cuts: &[usize]) -> Vec<EventRecord> {
        let home = Home::new();
        let mut events = Vec::new();
        let mut checkpoint = None;
        for cut in cuts.iter().copied().chain([content.len()]) {
            let piece = String::from_utf8_lossy(&content.as_bytes()[..cut]);
            let src = home.write(name, &piece);
            let out = poll(&src, checkpoint.as_ref());
            events.extend(out.events);
            checkpoint = out.next_checkpoint.or(checkpoint);
        }
        events
    }

    #[test]
    fn a_line_that_is_no_object_ends_the_log_like_a_damaged_one() {
        for line in ["\"x\"", "[1]", "7", "true"] {
            let log = format!("{{\"kind\":0,\"v\":{{\"a\":1}}}}\n{line}\n");
            assert_eq!(replay_log(&log), Some(json!({"a": 1})));
        }
    }

    #[test]
    fn a_real_vs_code_chat_keeps_every_prompt_reply_and_tool_outcome() {
        let src = Home::new();
        let src = src.write("ws/chatSessions/c.jsonl", CHAT);
        let out = poll(&src, None);
        assert_eq!(
            outline(&out.events),
            [
                "UserMsg Probe question: platypus-turnstile THINK",
                "Thinking Pondering the wombat.",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
                "UserMsg Please TOOLREAD notes.txt",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok read_file({\"endLine\":5,\"filePath\":\"/work/rig-dem",
                "ToolResult Ok line one|line two|",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
                "UserMsg Now TOOLTWO please",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok read_file({\"endLine\":5,\"filePath\":\"/work/rig-dem",
                "ToolResult Ok line one|line two|",
                "ToolCall Ok read_file({\"endLine\":5,\"filePath\":\"/work/rig-dem",
                "Error Error ERROR while calling tool: cannot open file:///wo",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
                "UserMsg Then TOOLMAKE a file",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok create_file({\"content\":\"made by the rig\\n\",\"file",
                "ToolResult Ok The following files were successfully edited:|/w",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
                "UserMsg Finally TOOLRUN the command",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok run_in_terminal({\"command\":\"echo rig-terminal; e",
                "Error Error rig-terminal|exit||Command exited with code 3",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
                "UserMsg CANCEL this TOOLRUN",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok run_in_terminal({\"command\":\"echo rig-terminal; e",
                "ToolResult Denied The user cancelled the tool call.",
                "Usage ",
            ]
        );
        let session = &out.sessions[0];
        assert_eq!(
            session.external_session_id,
            "51d59e4b-8ed5-43b6-a3b8-d72444509aa1"
        );
        assert_eq!(session.primary_model.as_deref(), Some("mock"));
        assert_eq!(session.started_at.timestamp_millis(), 1_797_953_219_656);
        let made = &out.events[20].files_touched;
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].path_rel, "/work/rig-demo/made.txt");
        assert_eq!(made[0].op, FileOp::Write);
        let failed = out.events[27].tool_call.as_ref().unwrap();
        assert_eq!(failed.exit_code, Some(3));
        assert_eq!(failed.duration_ms, Some(1210));
        let tokens: Vec<_> = out.events.iter().filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!((tokens[1].input_tokens, tokens[1].output_tokens), (107, 16));
        assert!(
            out.events
                .windows(2)
                .all(|w| w[0].occurred_at <= w[1].occurred_at && w[0].seq_num < w[1].seq_num)
        );
        assert!(poll(&src, out.next_checkpoint.as_ref()).events.is_empty());
    }

    fn outline_of(out: &PollOutput, id: &str) -> Vec<String> {
        let session = out.sessions.iter().find(|s| s.external_session_id == id);
        let uid = &session.expect(id).session_uid;
        let own = |e: &&EventRecord| e.session_uid == *uid && e.event_kind != EventKind::Meta;
        outline(&out.events.iter().filter(own).cloned().collect::<Vec<_>>())
    }

    fn started_by(out: &PollOutput) -> BTreeMap<&str, String> {
        let calls = out.events.iter().filter_map(|e| {
            let id = e.tool_call.as_ref()?.call_id.clone()?;
            Some((e.session_uid.clone(), id))
        });
        let calls: HashSet<_> = calls.collect();
        out.sessions
            .iter()
            .filter_map(|s| {
                let call = s.parent_call_id.clone()?;
                assert_eq!(s.parent_link, Some(SessionLink::SubAgent));
                assert!(calls.contains(&(s.parent_session_uid.clone()?, call.clone())));
                Some((s.external_session_id.as_str(), call))
            })
            .collect()
    }

    fn family(out: &PollOutput) -> BTreeMap<&str, (Option<&str>, Option<&str>)> {
        let name_of = |uid: &str| {
            let parent = out.sessions.iter().find(|s| s.session_uid == uid);
            parent.map(|s| s.external_session_id.as_str())
        };
        out.sessions
            .iter()
            .map(|s| {
                let parent = s.parent_session_uid.as_deref().and_then(name_of);
                (s.external_session_id.as_str(), (parent, s.title.as_deref()))
            })
            .collect()
    }

    #[test]
    fn helpers_of_a_real_vs_code_chat_are_sessions_of_their_own() {
        let home = Home::new();
        home.write(TRANSCRIPT_PATH, TRANSCRIPT);
        let src = home.write("ws/chatSessions/c.jsonl", CHAT_HELPERS);
        let out = poll(&src, None);
        let main = "2db00512-eeda-42b9-9d07-3ccdf35afc2e";
        let [maker, runner] = ["call_3_0_1", "call_3_1_2"].map(|call| format!("{main}:{call}"));
        assert_eq!(
            family(&out),
            BTreeMap::from([
                (main, (None, None)),
                (maker.as_str(), (Some(main), Some("Maker helper"))),
                (runner.as_str(), (Some(main), Some("Runner helper"))),
            ])
        );
        assert_eq!(
            started_by(&out),
            BTreeMap::from([
                (maker.as_str(), maker[main.len() + 1..].to_string()),
                (runner.as_str(), runner[main.len() + 1..].to_string()),
            ])
        );
        assert_eq!(
            outline_of(&out, main),
            [
                "UserMsg TOOLSUB please start two helpers",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok runSubagent({\"description\":\"Maker helper\",\"promp",
                "ToolResult Ok Canned reply: wombat-semaphore.",
                "ToolCall Ok runSubagent({\"description\":\"Runner helper\",\"prom",
                "ToolResult Ok Canned reply: wombat-semaphore.",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
                "UserMsg Plain question at the end",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "Usage ",
            ]
        );
        assert_eq!(
            outline_of(&out, &maker),
            [
                "UserMsg Helper one: TOOLMAKE please",
                "AssistantMsg Let me look, helper one.  ",
                "ToolCall Ok create_file(Creating [](file:///home/tester/proj",
                "ToolResult Ok Created [](file:///home/tester/proj/made.txt)",
                "AssistantMsg Canned reply: wombat-semaphore.",
            ]
        );
        assert_eq!(
            outline_of(&out, &runner),
            [
                "UserMsg Helper two: TOOLRUN please",
                "AssistantMsg Let me look, helper two.  ",
                "ToolCall Ok run_in_terminal(echo rig-terminal; exit 3)",
                "Error Error rig-terminal|exit||Command exited with code 3",
                "AssistantMsg Canned reply: wombat-semaphore.",
            ]
        );
        let edited: Vec<_> = out
            .events
            .iter()
            .flat_map(|e| {
                e.files_touched
                    .iter()
                    .map(|f| (&e.session_uid, &f.path_rel))
            })
            .collect();
        let maker_uid = derive_session_uid("t", HARNESS, &maker);
        assert_eq!(
            edited,
            [(&maker_uid, &"/home/tester/proj/made.txt".to_string())]
        );
        assert!(poll(&src, out.next_checkpoint.as_ref()).events.is_empty());
    }

    #[test]
    fn a_real_fork_keeps_the_copied_part_but_counts_only_its_own_tokens() {
        for (name, log, prompts, tokens) in [
            (
                "ws/chatSessions/c.jsonl",
                CHAT_FORK,
                ["Plain question one", "Plain question two"],
                (105, 8),
            ),
            (
                "session-state/s/events.jsonl",
                EVENTS_FORK,
                ["Probe one: which files are here?", "Probe two: and now?"],
                (3105, 75),
            ),
        ] {
            let events = poll(&Home::new().write(name, log), None).events;
            let asked = events.iter().filter(|e| e.event_kind == EventKind::UserMsg);
            let asked: Vec<_> = asked.map(|e| e.text_body.as_str()).collect();
            assert_eq!(asked, prompts, "{name}");
            let used: Vec<_> = events.iter().filter_map(|e| e.usage.as_ref()).collect();
            let sum = |field: fn(&UsageRecord) -> i64| used.iter().map(|u| field(u)).sum::<i64>();
            assert_eq!(
                (sum(|u| u.input_tokens), sum(|u| u.output_tokens)),
                tokens,
                "{name}"
            );
        }
    }

    #[test]
    fn a_helpers_command_keeps_the_output_that_vs_code_shows() {
        let run = |id: &str, exit: i32, shown: &str| {
            json!({"kind": "toolInvocationSerialized", "toolCallId": id, "isComplete": true,
                "toolId": "run_in_terminal", "subAgentInvocationId": "h",
                "toolSpecificData": {"kind": "terminal", "commandLine": {"original": id},
                    "terminalCommandState": {"exitCode": exit},
                    "terminalCommandOutput": {"text": shown, "lineCount": 1}}})
        };
        let chat = json!({"kind": 0, "v": {"sessionId": "s", "requests": [{
            "requestId": "r", "message": {"text": "start"}, "modelState": {"value": 1},
            "response": [
                {"kind": "toolInvocationSerialized", "toolCallId": "h", "toolId": "runSubagent",
                    "isComplete": true, "toolSpecificData": {"kind": "subagent", "prompt": "go"}},
                run("echo platypus", 0, "platypus\u{1b}[?2004h"),
                run("ls heron", 2, "\u{1b}]0;title\u{7}\u{1b}[31mNo such\r\nfile\u{1b}[0m"),
            ],
        }]}});
        let home = Home::new();
        let src = home.write("ws/chatSessions/c.jsonl", &chat.to_string());
        assert_eq!(
            outline_of(&poll(&src, None), "s:h"),
            [
                "UserMsg go",
                "ToolCall Ok run_in_terminal(echo platypus)",
                "ToolResult Ok platypus",
                "ToolCall Ok run_in_terminal(ls heron)",
                "Error Error No such|file",
            ]
        );
    }

    #[test]
    fn a_helper_without_a_transcript_keeps_all_that_the_chat_file_has() {
        let home = Home::new();
        let src = home.write("ws/chatSessions/c.jsonl", CHAT_HELPERS);
        let without = poll(&src, None).events;
        home.write(TRANSCRIPT_PATH, TRANSCRIPT);
        let with = poll(&src, None).events;
        let is_shared = |e: &&EventRecord| !e.text_body.starts_with("Let me look, helper");
        let shared: Vec<_> = with.iter().filter(is_shared).cloned().collect();
        assert_eq!(outline(&without), outline(&shared));
        assert_eq!(with.len(), without.len() + 2);
        let uids = |events: &[EventRecord]| -> Vec<String> {
            events.iter().map(|e| e.event_uid.clone()).collect()
        };
        assert_eq!(uids(&without), uids(&shared));
    }

    #[test]
    fn what_a_helper_says_is_saved_once_and_only_when_it_is_clear_whose_it_is() {
        let call = |id: &str, by: Option<&str>, data: Value| {
            json!({"kind": "toolInvocationSerialized", "toolCallId": id, "toolId": "t",
                "isComplete": true, "subAgentInvocationId": by, "toolSpecificData": data})
        };
        let by = Some("h");
        let helper =
            json!({"kind": "subagent", "description": "H", "prompt": "go", "result": "done"});
        let chat = json!({"kind": 0, "v": {"sessionId": "s", "requests": [{
            "requestId": "r", "message": {"text": "start"}, "modelState": {"value": 1},
            "response": [
                call("h", None, helper),
                call("a", by, Value::Null),
                call("b", by, Value::Null),
                {"kind": "markdownContent", "content": {"value": "Shown."}, "subAgentInvocationId": "h"},
                call("c", by, Value::Null),
                call("d", by, Value::Null),
                call("e", by, Value::Null),
            ],
        }]}});
        let said = |text: &str, calls: &[&str]| {
            let calls: Vec<_> = calls.iter().map(|c| json!({"toolCallId": c})).collect();
            let data = json!({"content": text, "toolRequests": calls});
            json!({"type": "assistant.message", "data": data}).to_string()
        };
        let transcript = [
            said("The main chat starts a helper.", &["h"]),
            said("Two at once.", &["a", "b__vscode-1"]),
            said("Shown. ", &["c"]),
            said("One of two.", &["d"]),
            said("The other of two.", &["d"]),
            said("Last.", &["e"]),
            said("done", &[]),
            r#"{"type":"assistant.message","data":{"content":"cut o"#.to_string(),
        ];
        let home = Home::new();
        home.write(TRANSCRIPT_PATH, &transcript.join("\n"));
        let src = home.write("ws/chatSessions/c.jsonl", &chat.to_string());
        let out = poll(&src, None);
        let texts: Vec<_> = outline_of(&out, "s:h")
            .into_iter()
            .filter(|line| line.starts_with("AssistantMsg"))
            .collect();
        assert_eq!(
            texts,
            [
                "AssistantMsg Two at once.",
                "AssistantMsg Shown.",
                "AssistantMsg Last.",
                "AssistantMsg done",
            ]
        );
        assert!(!outline_of(&out, "s").join("").contains("starts a helper"));
    }

    #[test]
    fn helpers_in_a_real_agent_log_are_sessions_of_their_own() {
        let out = poll(
            &Home::new().write("session-state/s/events.jsonl", EVENTS_HELPERS),
            None,
        );
        let main = "a127685f-17ff-4a86-a792-7819a70fa61f";
        let maker = "9a1e9c90-ffa1-4ef8-aa8e-eb45499711d8";
        let runner = "3c5418a2-e22e-4fd3-83a2-ce2cbb3ee6cb";
        assert_eq!(
            family(&out),
            BTreeMap::from([
                (main, (None, None)),
                (maker, (Some(main), Some("Maker helper"))),
                (runner, (Some(main), Some("Runner helper"))),
            ])
        );
        assert_eq!(started_by(&out).len(), 2);
        assert_eq!(
            outline_of(&out, main)[6..],
            [
                "UserMsg TOOLSUB please start two helpers",
                "Usage ",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok task({\"agent_type\":\"general-purpose\",\"descriptio",
                "ToolCall Ok task({\"agent_type\":\"general-purpose\",\"descriptio",
                "ToolResult Ok Canned reply: wombat-semaphore.",
            ]
        );
        assert_eq!(
            outline_of(&out, maker),
            [
                "UserMsg Helper one: TOOLMAKE please",
                "Usage ",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok create({\"file_text\":\"made by the rig\\n\",\"path\":\"",
                "ToolResult Ok Created file /home/tester/proj/made.txt with 16 ",
                "Usage ",
                "AssistantMsg Canned reply: wombat-semaphore.",
            ]
        );
        assert_eq!(
            outline_of(&out, runner),
            [
                "UserMsg Helper two: TOOLRUN please",
                "Usage ",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok bash({\"command\":\"echo rig-terminal; exit 3\",\"des",
            ]
        );
    }

    #[test]
    fn a_helper_started_by_a_helper_has_that_one_as_its_parent() {
        let shown = |id: &str, by: Option<&str>, data: Value| {
            json!({"kind": "toolInvocationSerialized", "toolCallId": id, "toolId": "runSubagent",
                "isComplete": true, "subAgentInvocationId": by, "toolSpecificData": data})
        };
        let helper = |title: &str| json!({"kind": "subagent", "description": title, "prompt": "go", "result": "done"});
        let chat = json!({"kind": 0, "v": {"sessionId": "s", "requests": [{
            "requestId": "r", "message": {"text": "start"}, "modelState": {"value": 1},
            "response": [
                shown("outer", None, helper("Outer")),
                shown("inner", Some("outer"), helper("Inner")),
                shown("deep", Some("inner"), Value::Null),
            ],
        }]}});
        let out = poll(
            &Home::new().write("chatSessions/c.jsonl", &chat.to_string()),
            None,
        );
        assert_eq!(
            family(&out),
            BTreeMap::from([
                ("s", (None, None)),
                ("s:outer", (Some("s"), Some("Outer"))),
                ("s:inner", (Some("s:outer"), Some("Inner"))),
            ])
        );
        let calls = BTreeMap::from([("s:outer", "outer".into()), ("s:inner", "inner".into())]);
        assert_eq!(started_by(&out), calls);
        assert_eq!(outline_of(&out, "s:inner").len(), 4);

        let line = |agent: Option<&str>, kind: &str, data: Value| {
            let id = blake3_hex(format!("{agent:?}{kind}{data}").as_bytes());
            json!({"type": kind, "id": id, "agentId": agent, "data": data}).to_string()
        };
        let start = |agent, call: &str| {
            let data = json!({"toolCallId": call, "toolName": "task", "arguments": {}});
            line(agent, "tool.execution_start", data)
        };
        let begin = |agent, call: &str, title: &str| {
            let data = json!({"toolCallId": call, "agentDescription": title});
            line(Some(agent), "subagent.started", data)
        };
        let log = [
            line(None, "session.start", json!({"sessionId": "s"})),
            start(None, "c1"),
            begin("outer", "c1", "Outer"),
            start(Some("outer"), "c2"),
            begin("inner", "c2", "Inner"),
        ];
        let out = poll(
            &Home::new().write("session-state/s/events.jsonl", &(log.join("\n") + "\n")),
            None,
        );
        assert_eq!(
            family(&out),
            BTreeMap::from([
                ("s", (None, None)),
                ("outer", (Some("s"), Some("Outer"))),
                ("inner", (Some("outer"), Some("Inner"))),
            ])
        );
    }

    #[test]
    fn a_growing_chat_is_saved_the_same_in_pieces_as_at_once() {
        let whole = saved(&read_as_it_grows("chatSessions/c.jsonl", CHAT_LOG, &[]));
        assert!(whole.len() > 20);
        let lines: Vec<usize> = CHAT_LOG.match_indices('\n').map(|(at, _)| at + 1).collect();
        for cuts in [
            lines.clone(),
            lines.iter().map(|at| at - 2).collect(),
            (1..40).map(|n| n * CHAT_LOG.len() / 40).collect(),
        ] {
            let pieces = saved(&read_as_it_grows("chatSessions/c.jsonl", CHAT_LOG, &cuts));
            assert_eq!(pieces, whole);
        }
    }

    #[test]
    fn an_agent_log_is_saved_the_same_in_pieces_as_at_once() {
        let name = "session-state/s/events.jsonl";
        for log in [EVENTS, EVENTS_HELPERS] {
            let whole = saved(&read_as_it_grows(name, log, &[]));
            let cuts: Vec<usize> = log.match_indices('\n').map(|(at, _)| at + 1).collect();
            assert_eq!(saved(&read_as_it_grows(name, log, &cuts)), whole);
            let cuts: Vec<usize> = (1..90).map(|n| n * log.len() / 90).collect();
            assert_eq!(saved(&read_as_it_grows(name, log, &cuts)), whole);
        }
    }

    fn chat_waiting_for_approval(is_answered: bool) -> String {
        let call = json!({
            "kind": "toolInvocationSerialized", "toolCallId": "c1", "toolId": "run_in_terminal",
            "invocationMessage": "Running `make`", "isComplete": is_answered,
            "isConfirmed": if is_answered { json!({"type": 4}) } else { Value::Null },
            "pastTenseMessage": "Ran `make`",
        });
        let mut parts = vec![json!({"value": "Building."}), call];
        if is_answered {
            parts.push(json!({"value": "Done."}));
        }
        json!({"kind": 0, "v": {"sessionId": "s", "requests": [{
            "requestId": "r1", "message": {"text": "build it"}, "response": parts,
            "modelState": {"value": if is_answered { 1 } else { 4 }},
        }]}})
        .to_string()
    }

    #[test]
    fn an_unfinished_reply_waits_until_it_ends_or_the_chat_is_abandoned() {
        let home = Home::new();
        let src = home.write("chatSessions/s.jsonl", &chat_waiting_for_approval(false));
        let read = |prev: Option<&SourceCheckpoint>, minutes| {
            let now = Utc::now() + chrono::Duration::minutes(minutes);
            poll_chat("t", &src, prev, now).unwrap()
        };
        let first = read(None, 0);
        assert_eq!(outline(&first.events), ["UserMsg build it"]);
        let later = read(first.next_checkpoint.as_ref(), 1);
        assert!(later.events.is_empty() && later.next_checkpoint.is_none());
        let abandoned = read(first.next_checkpoint.as_ref(), 11);
        assert_eq!(
            outline(&abandoned.events),
            [
                "AssistantMsg Building.",
                "ToolCall Unknown run_in_terminal(Running `make`)"
            ]
        );
        home.write("chatSessions/s.jsonl", &chat_waiting_for_approval(true));
        let answered = read(abandoned.next_checkpoint.as_ref(), 30);
        assert_eq!(
            outline(&answered.events),
            ["ToolResult Ok Ran `make`", "AssistantMsg Done."]
        );
        assert!(
            read(answered.next_checkpoint.as_ref(), 60)
                .events
                .is_empty()
        );
    }

    #[test]
    fn a_large_chat_is_split_over_several_reads_without_loss() {
        let requests: Vec<Value> = (0..12)
            .map(|n| {
                json!({"requestId": format!("r{n}"), "message": format!("ask {n}"),
                    "response": [{"value": "x".repeat(400_000)}], "modelState": {"value": 1}})
            })
            .collect();
        let chat = json!({"sessionId": "big", "requests": requests}).to_string();
        let src = Home::new();
        let src = src.write("chatSessions/big.json", &chat);
        let mut checkpoint = None;
        let mut events = Vec::new();
        for _ in 0..5 {
            let out = poll(&src, checkpoint.as_ref());
            events.extend(out.events);
            checkpoint = out.next_checkpoint.or(checkpoint);
        }
        assert_eq!(saved(&events).len(), 24);
        assert!(poll(&src, checkpoint.as_ref()).next_checkpoint.is_none());
    }

    #[test]
    fn old_json_chats_and_edits_without_tool_calls_are_read() {
        let chat = json!({
            "version": 2, "sessionId": "old", "computedTitle": "Add an index",
            "creationDate": 1_766_311_200_000_i64,
            "requests": [{
                "requestId": "r1", "modelId": "copilot/gpt-4.1", "message": "Add an index",
                "response": [
                    {"value": "See "},
                    {"kind": "inlineReference", "inlineReference": {"path": "/a/db.sql"}},
                    {"value": " for it."},
                    {"kind": "textEditGroup", "uri": {"path": "/a/db.sql"}, "edits": []},
                ],
                "result": {"errorDetails": {"message": "The response was filtered."}},
            }],
        });
        let src = Home::new();
        let src = src.write("chatSessions/old.json", &chat.to_string());
        let out = poll(&src, None);
        assert_eq!(
            outline(&out.events),
            [
                "UserMsg Add an index",
                "AssistantMsg See `/a/db.sql` for it.",
                "Error The response was filtered."
            ]
        );
        assert_eq!(out.events[1].files_touched[0].path_rel, "/a/db.sql");
        assert_eq!(out.sessions[0].title.as_deref(), Some("Add an index"));
        assert_eq!(out.sessions[0].primary_model.as_deref(), Some("gpt-4.1"));
    }

    #[test]
    fn a_real_agent_log_keeps_replies_tools_tokens_and_title() {
        let home = Home::new();
        let src = home.write("session-state/s1/events.jsonl", EVENTS);
        home.write(
            "session-state/s1/workspace.yaml",
            "id: s1\ncwd: /work/rig-demo\nname: \"Read: notes\"\nuser_named: false\n",
        );
        let out = poll(&src, None);
        let shown: Vec<String> = outline(&out.events)
            .into_iter()
            .filter(|l| !l.starts_with("Usage") && !l.starts_with("Meta"))
            .collect();
        assert_eq!(
            shown[..12],
            [
                "UserMsg Please TOOLREAD notes.txt",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "UserMsg Now TOOLBAD please",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok view({\"path\":\"/work/rig-demo/missing.txt\"})",
                "Error Error Path /work/rig-demo/missing.txt does not exist. ",
                "AssistantMsg Canned reply: wombat-semaphore.",
                "UserMsg Then TOOLMAKE a file",
                "AssistantMsg Let me look.  ",
                "ToolCall Ok create({\"file_text\":\"made by the rig\\n\",\"path\":\"",
                "ToolResult Ok Created file /work/rig-demo/made.txt with 16 cha",
                "AssistantMsg Canned reply: wombat-semaphore.",
            ]
        );
        let calls = |name: &str| {
            let is_result = |e: &&EventRecord| e.role.as_deref() == Some("tool");
            let results = out.events.iter().filter(is_result);
            let records = results.filter_map(|e| e.tool_call.clone());
            records.filter(|t| t.tool_name == name).collect::<Vec<_>>()
        };
        assert_eq!(calls("view").len(), 3);
        assert_eq!(calls("bash")[0].exit_code, Some(3));
        assert_eq!(calls("bash")[0].status, ToolStatus::Error);
        assert_eq!(calls("bash")[0].duration_ms, Some(71));
        let used: Vec<_> = out.events.iter().filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!(used.len(), 9);
        let sum = |f: fn(&UsageRecord) -> i64| used.iter().map(|u| f(u)).sum::<i64>();
        assert_eq!(sum(|u| u.input_tokens), 1009 - 360);
        assert_eq!(sum(|u| u.cache_read_tokens), 360);
        assert_eq!(sum(|u| u.output_tokens), 72);
        let session = &out.sessions[0];
        assert_eq!(
            session.external_session_id,
            "ddfeb12d-bd21-42d8-b77f-944f674c2ab0"
        );
        assert_eq!(session.title.as_deref(), Some("Read: notes"));
        assert_eq!(session.git_branch.as_deref(), Some("master"));
        assert!(session.cwd_hash.is_some());
    }

    #[test]
    fn versions_without_token_records_use_the_totals_from_each_shutdown() {
        let shutdown = |id: &str, input: i64, output: i64| {
            let usage =
                json!({"inputTokens": input, "outputTokens": output, "cacheReadTokens": 10});
            json!({"type": "session.shutdown", "id": id, "timestamp": "2026-01-02T10:00:00Z",
                "data": {"modelMetrics": {"gpt-5": {"usage": usage}}}})
            .to_string()
        };
        let log = [shutdown("a", 100, 20), shutdown("b", 150, 25)].join("\n") + "\n";
        let first = log.find('\n').unwrap() + 1;
        let events = read_as_it_grows("session-state/old.jsonl", &log, &[first]);
        let used: Vec<_> = events
            .iter()
            .filter_map(|e| e.usage.as_ref())
            .map(|u| (u.input_tokens, u.cache_read_tokens, u.output_tokens))
            .collect();
        assert_eq!(used, [(90, 10, 20), (50, 0, 5)]);
    }

    #[test]
    fn chats_and_agent_logs_are_found_once_and_hidden_copies_are_not() {
        let home = Home::new();
        for path in [
            "Code/User/workspaceStorage/w1/chatSessions/a.jsonl",
            "Code/User/workspaceStorage/w1/chatSessions/b.json",
            "Code/User/workspaceStorage/w1/GitHub.copilot-chat/transcripts/a.jsonl",
            "Code/User/globalStorage/emptyWindowChatSessions/c.jsonl",
            ".copilot/session-state/s1/events.jsonl",
            ".copilot/session-state/s1/files/data.jsonl",
            ".copilot/session-state/old.jsonl",
        ] {
            home.write(path, "{}\n");
        }
        assert_eq!(
            home.found(),
            [
                ".copilot/session-state/old.jsonl",
                ".copilot/session-state/s1/events.jsonl",
                "Code/User/globalStorage/emptyWindowChatSessions/c.jsonl",
                "Code/User/workspaceStorage/w1/chatSessions/a.jsonl",
                "Code/User/workspaceStorage/w1/chatSessions/b.json",
            ]
        );
    }

    #[test]
    fn a_chat_in_an_ignored_repo_is_held_back() {
        let home = Home::new();
        let repo = home.0.path().join("nda");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".traceignore"), "*\n").unwrap();
        let folder = json!({"folder": crate::tests::file_uri(&repo)});
        home.write("ws/workspace.json", &folder.to_string());
        let src = home.write("ws/chatSessions/c.jsonl", CHAT);
        let mut chat = poll(&src, None);
        chat.hold_back(&src, None);
        assert!(chat.events.is_empty());
        let log = EVENTS.replace("/work/rig-demo", &crate::tests::forward(&repo));
        let src = home.write("session-state/s/events.jsonl", &log);
        let mut log = poll(&src, None);
        log.hold_back(&src, None);
        assert!(log.events.is_empty());
    }

    #[test]
    fn a_fork_names_the_chat_it_was_copied_from() {
        let link_of = |out: &PollOutput, id: &str| {
            let ses = out.sessions.iter().find(|s| s.external_session_id == id);
            let ses = ses.unwrap().clone();
            (ses.parent_session_uid, ses.parent_link, ses.parent_call_id)
        };
        let old = "918d5157-e12d-4d8e-8884-8799582f4fa0";
        let forked = (
            Some(derive_session_uid("t", HARNESS, old)),
            Some(SessionLink::Fork),
            None,
        );
        let chat = |id: &str| {
            let request = |n: i64| {
                json!({"requestId": format!("r{n}"), "message": {"text": "hi"},
                    "modelState": {"value": 1}, "response": [], "result": {"metadata": {"sessionId": old}}})
            };
            let chat =
                json!({"kind": 0, "v": {"sessionId": id, "requests": [request(1), request(2)]}});
            let home = Home::new();
            link_of(
                &poll(&home.write("chatSessions/c.jsonl", &chat.to_string()), None),
                id,
            )
        };
        assert_eq!(chat("new"), forked);
        assert_eq!(chat(old), (None, None, None));

        let line = |time: &str, agent: Option<&str>, kind: &str, data: Value| {
            let time = format!("2026-12-22T19:20:{time}Z");
            json!({"type": kind, "id": format!("{time}{kind}"), "timestamp": time, "agentId": agent, "data": data})
                .to_string()
        };
        let start = |time: &str, id: &str| {
            let started = format!("2026-12-22T19:20:{time}Z");
            line(
                time,
                None,
                "session.start",
                json!({"sessionId": id, "startTime": started}),
            )
        };
        let says = |message: &str| {
            line(
                "51.060",
                None,
                "session.info",
                json!({"infoType": "fork", "message": message}),
            )
        };
        let new = "2af3f161-82e5-4a34-888c-c5f4f1c32c27";
        let copied = [
            line(
                "45.100",
                None,
                "tool.execution_start",
                json!({"toolCallId": "c1", "toolName": "task"}),
            ),
            line(
                "45.200",
                Some("scout"),
                "subagent.started",
                json!({"toolCallId": "c1"}),
            ),
            line(
                "45.300",
                Some("scout"),
                "user.message",
                json!({"content": "look"}),
            ),
        ];
        let read = |first: String, last: String| {
            let mut log = vec![first];
            log.extend(copied.clone());
            log.push(last);
            let home = Home::new();
            poll(
                &home.write("session-state/s/events.jsonl", &(log.join("\n") + "\n")),
                None,
            )
        };
        let fork = read(
            start("51.058", new),
            says(&format!(
                "Forked from \"a (b) as c\" ({old}) as \"a (fork)\" ({new})."
            )),
        );
        assert_eq!(link_of(&fork, new), forked);
        assert_eq!(link_of(&fork, "scout").0, None);
        let first = read(
            start("44.214", old),
            says(&format!("Forked this session into \"a (fork)\" ({new}).")),
        );
        assert_eq!(link_of(&first, old), (None, None, None));
        assert_eq!(link_of(&first, "scout").0, forked.0);
    }
}
