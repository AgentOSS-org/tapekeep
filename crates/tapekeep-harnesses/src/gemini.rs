use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::{
    EventKind, EventRecord, HarnessKind, SessionLink, SessionUpsert, ToolCallRecord, ToolStatus,
    UsageRecord, blake3_hex, derive_error_fingerprint, derive_event_uid, derive_session_uid,
    token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::opencode::{MAX_SOURCE_BYTES_PER_READ, bounded_json};
use crate::parsers::{
    compact_preview, exit_code_in, extract_file_touches, parse_timestamp, truncate_chars,
};
use crate::safe_fs::{MAX_SAFE_FILE_BYTES, open_regular_path, resolve_repo_context};
use crate::undated::is_well_before;
use crate::{DiscoveredSource, HarnessError, PollOutput};

const HARNESS: HarnessKind = HarnessKind::GeminiCli;
const SETTLES_AFTER_NS: i64 = 60 * 1_000_000_000;
const COPY_PAUSES_MS: i64 = 250;
const RESULT_ELSEWHERE_AFTER_NS: i64 = 24 * 3600 * 1_000_000_000;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct ReadState {
    sent: HashSet<String>,
}

#[derive(Default)]
struct Conversation {
    meta: serde_json::Map<String, Value>,
    messages: Vec<Value>,
    by_id: HashMap<String, usize>,
    by_call: HashMap<(usize, String), usize>,
}

pub(crate) fn is_session_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_jsonl = path.extension().is_some_and(|e| e == "jsonl");
    name.starts_with("session-") || (is_jsonl && parent_session(path).is_some())
}

fn parent_session(path: &Path) -> Option<&str> {
    let folder = path.parent()?;
    (folder.parent()?.file_name()? == "chats")
        .then(|| folder.file_name()?.to_str())
        .flatten()
}

pub(crate) fn poll_gemini_file(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (mut file, ident) = open_regular_path(&source.path, MAX_SAFE_FILE_BYTES)?;
    if let Some(cp) = prev
        && cp.mtime_ns == ident.mtime_ns
        && cp.size_bytes == ident.size_bytes
    {
        return Ok(PollOutput::default());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let raw = String::from_utf8_lossy(&bytes);
    let mut chat = if source.path.extension().is_some_and(|e| e == "jsonl") {
        Conversation::from_jsonl(&raw)
    } else {
        Conversation::from_json(&raw)
    };
    let mut state: ReadState = prev
        .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
        .unwrap_or_default();

    let now_ns = Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    let is_quiet = now_ns.saturating_sub(ident.mtime_ns) >= SETTLES_AFTER_NS;
    let session = chat.session(namespace, &source.path);
    let first_file = FirstFile::beside(&source.path, &chat, namespace, &session);
    if let Some(first) = &first_file {
        first.leave_out_known(&mut chat);
    }
    let copied = chat.copied_messages();
    let mut undated = HashSet::new();
    let is_older = chat.begins_with_a_copy(&copied) || chat.has_older_messages();
    if first_file.is_some() || is_older || !chat.tells_start() {
        undated.insert(session.session_uid.clone());
    }
    let has_long_been_quiet = now_ns.saturating_sub(ident.mtime_ns) >= RESULT_ELSEWHERE_AFTER_NS;
    let mut events = Vec::new();
    let mut size = 0;
    let mut is_complete = true;
    let mut has_more = false;
    let mut waiting = 0;
    for index in 0..chat.messages.len() {
        // why: the first file gets the result of this call, however long the command runs
        let waits_for_result =
            first_file.is_some() && !has_long_been_quiet && has_open_call(&chat.messages[index]);
        let is_settled = (is_quiet || index + 1 < chat.messages.len()) && !waits_for_result;
        let (mut found, is_final) = message_events(
            namespace,
            &session,
            index,
            &chat.messages[index],
            is_settled,
        );
        let has_time = |v: &Value| parse_timestamp(v.get("timestamp")).is_some();
        let msg = &chat.messages[index];
        if copied.contains(&index) || !has_time(msg) {
            let dated_calls: HashSet<&str> = tool_calls(msg)
                .filter(|c| !copied.contains(&index) && has_time(c))
                .filter_map(|c| c["id"].as_str())
                .collect();
            let is_dated = |e: &&EventRecord| {
                let call = e.tool_call.as_ref().and_then(|c| c.call_id.as_deref());
                call.is_some_and(|id| dated_calls.contains(id))
            };
            let made_up = found.iter().filter(|e| !is_dated(e));
            undated.extend(made_up.map(|e| e.event_uid.clone()));
        }
        is_complete &= is_final;
        waiting += usize::from(!is_final);
        if let Some(first) = &first_file {
            first.put_in_order(&mut found);
        }
        for ev in found {
            let key = ev.event_uid.trim_start_matches("evt_")[..12].to_string();
            // why: tokens can come after their message was sent, and then it is sent again with them
            let with_usage = ev.usage.is_some().then(|| format!("{key}+"));
            let is_new = !state.sent.contains(&key)
                || with_usage.as_ref().is_some_and(|k| !state.sent.contains(k));
            if !is_new {
                continue;
            }
            if size >= MAX_SOURCE_BYTES_PER_READ {
                is_complete = false;
                has_more = true;
                break;
            }
            size += ev.raw_verbatim_json.len() + ev.text_body.len();
            state.sent.insert(key);
            state.sent.extend(with_usage);
            events.push(ev);
        }
    }

    Ok(PollOutput {
        sessions: if events.is_empty() {
            vec![]
        } else {
            vec![session]
        },
        events,
        next_checkpoint: Some(SourceCheckpoint {
            source_id: source.source_id.clone(),
            harness: HARNESS.as_str().into(),
            path: source.path.display().to_string(),
            dev_id: ident.dev_id,
            inode: ident.inode,
            header_blake3: String::new(),
            byte_offset: ident.size_bytes,
            line_num: chat.messages.len() as u64,
            last_rowid: 0,
            last_updated_ts: 0,
            snapshot_hash: serde_json::to_string(&state).unwrap_or_default(),
            // why: an unchanged file is skipped, so an unfinished read must not look finished
            mtime_ns: if is_complete { ident.mtime_ns } else { 0 },
            size_bytes: ident.size_bytes,
        }),
        more: has_more,
        waiting,
        undated,
        ..PollOutput::default()
    }
    .mark_retelling())
}

// why: `gemini --resume <id> -i` starts a second file, but the chat goes on in the first
struct FirstFile {
    messages: HashSet<String>,
    calls: HashSet<String>,
    // why: sorted by time, each with the highest number up to then
    places: Vec<(DateTime<Utc>, i64)>,
}

impl FirstFile {
    fn beside(
        path: &Path,
        chat: &Conversation,
        namespace: &str,
        session: &SessionUpsert,
    ) -> Option<Self> {
        let started = |c: &Conversation| parse_timestamp(c.meta.get("startTime"));
        let id = chat.meta.get("sessionId")?;
        let start = started(chat)?;
        let ending = path.file_name()?.to_str()?.rsplit_once('-')?.1;
        let first = std::fs::read_dir(path.parent()?)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                p != path && is_session_file(p) && name.ends_with(ending)
            })
            .filter_map(|p| {
                let (mut file, _) = open_regular_path(&p, MAX_SAFE_FILE_BYTES).ok()?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).ok()?;
                Some(Conversation::from_jsonl(&String::from_utf8_lossy(&bytes)))
            })
            .filter(|c| c.meta.get("sessionId") == Some(id))
            .filter(|c| started(c).is_some_and(|t| t < start))
            .min_by_key(started)?;
        let calls = first.messages.iter().flat_map(tool_calls);
        let mut places: Vec<(DateTime<Utc>, i64)> = first
            .messages
            .iter()
            .enumerate()
            .flat_map(|(i, msg)| message_events(namespace, session, i, msg, true).0)
            .map(|ev| (ev.occurred_at, ev.seq_num))
            .collect();
        places.sort_unstable();
        let mut highest = i64::MIN;
        for (_, seq) in &mut places {
            highest = highest.max(*seq);
            *seq = highest;
        }
        Some(Self {
            calls: calls
                .filter_map(|c| c["id"].as_str().map(str::to_string))
                .collect(),
            places,
            messages: first.by_id.into_keys().collect(),
        })
    }

    fn leave_out_known(&self, chat: &mut Conversation) {
        let is_in =
            |ids: &HashSet<String>, v: &Value| v["id"].as_str().is_some_and(|i| ids.contains(i));
        for msg in &mut chat.messages {
            if is_in(&self.messages, msg) {
                *msg = json!({"id": msg["id"], "type": "info"});
            } else if let Some(calls) = msg.get_mut("toolCalls").and_then(Value::as_array_mut) {
                calls.retain(|c| outcome(c).is_some() || !is_in(&self.calls, c));
            }
        }
    }

    // why: the archive keeps the lower number of two copies, so numbers only go up here and nothing it has moves
    fn put_in_order(&self, events: &mut [EventRecord]) {
        for (n, ev) in (0..).zip(events) {
            let before = self.places.partition_point(|(at, _)| *at <= ev.occurred_at);
            if let Some((_, place)) = before.checked_sub(1).map(|last| self.places[last])
                && place > ev.seq_num
            {
                ev.seq_num = place;
                ev.occurred_at += chrono::Duration::microseconds(n);
            }
        }
    }
}

fn tool_calls(msg: &Value) -> impl Iterator<Item = &Value> {
    msg["toolCalls"].as_array().into_iter().flatten()
}

fn has_open_call(msg: &Value) -> bool {
    tool_calls(msg).any(|c| outcome(c).is_none())
}

impl Conversation {
    fn from_json(raw: &str) -> Self {
        let mut chat = Self::default();
        if let Ok(Value::Object(record)) = serde_json::from_str(raw) {
            chat.add_metadata(record);
        }
        chat
    }

    fn from_jsonl(raw: &str) -> Self {
        let mut chat = Self::default();
        // why: a last line that is still being written is not valid JSON yet, so it is skipped
        for line in raw.lines() {
            let Ok(Value::Object(mut record)) = serde_json::from_str(line) else {
                continue;
            };
            if let Some(Value::Object(changes)) = record.remove("$set") {
                chat.add_metadata(changes);
            // why: `$patch` and `$rewindTo` only change what the model sees next, so they are skipped
            } else if record.contains_key("id") {
                chat.add_message(Value::Object(record));
            } else if record.contains_key("sessionId") {
                chat.add_metadata(record);
            }
        }
        chat
    }

    fn add_metadata(&mut self, mut record: serde_json::Map<String, Value>) {
        if let Some(Value::Array(messages)) = record.remove("messages") {
            messages.into_iter().for_each(|m| self.add_message(m));
        }
        self.meta
            .extend(record.into_iter().filter(|(_, v)| !v.is_null()));
    }

    fn add_message(&mut self, new: Value) {
        let id = new["id"].as_str().map(str::to_string);
        let Some(&at) = id.as_ref().and_then(|id| self.by_id.get(id)) else {
            if let Some(id) = id {
                let at = self.messages.len();
                for (n, call) in tool_calls(&new).enumerate() {
                    let key = (at, call["id"].to_string());
                    self.by_call.entry(key).or_insert(n);
                }
                self.by_id.insert(id, at);
            }
            self.messages.push(new);
            return;
        };
        let mut old = std::mem::replace(&mut self.messages[at], new);
        let merged = &mut self.messages[at];
        for field in ["content", "thoughts", "tokens"] {
            if !is_blank(&old[field]) {
                merged[field] = old[field].take();
            }
        }
        // why: later copies of a finished call may hold a shortened result
        let mut calls = match old["toolCalls"].take() {
            Value::Array(calls) => calls,
            _ => Vec::new(),
        };
        for call in tool_calls(merged) {
            match self.by_call.entry((at, call["id"].to_string())) {
                Entry::Occupied(known) => {
                    let known = &mut calls[*known.get()];
                    if outcome(known).is_none() {
                        *known = call.clone();
                    }
                }
                Entry::Vacant(place) => {
                    place.insert(calls.len());
                    calls.push(call.clone());
                }
            }
        }
        if !calls.is_empty() {
            merged["toolCalls"] = Value::Array(calls);
        }
    }

    fn message_times(&self) -> impl Iterator<Item = Option<DateTime<Utc>>> {
        let times = self.messages.iter().map(|m| m.get("timestamp"));
        times.map(parse_timestamp)
    }

    fn tells_start(&self) -> bool {
        parse_timestamp(self.meta.get("startTime")).is_some()
            || self.message_times().next().flatten().is_some()
    }

    fn has_older_messages(&self) -> bool {
        let start = parse_timestamp(self.meta.get("startTime"));
        let first = self.message_times().flatten().min();
        start
            .zip(first)
            .is_some_and(|(start, first)| is_well_before(first, start))
    }

    // why: going on from a saved point writes the old messages in one go with today's time, and replies without a model
    fn copied_messages(&self) -> HashSet<usize> {
        let times: Vec<_> = self.message_times().collect();
        let is_close = |a: usize, b: usize| {
            let gap = times[a].zip(times[b]).map(|(a, b)| b - a);
            gap.is_some_and(|gap| gap.num_milliseconds().abs() < COPY_PAUSES_MS)
        };
        let mut copied = HashSet::new();
        let is_copy = |msg: &Value| {
            msg["type"] == "gemini" && msg["model"].is_null() && msg["content"].is_array()
        };
        let mut first = 0;
        while first < times.len() {
            let end = (first + 1..times.len()).find(|i| !is_close(i - 1, *i));
            let end = end.unwrap_or(times.len());
            if self.messages[first..end].iter().any(is_copy) {
                copied.extend(first..end);
            }
            first = end;
        }
        copied
    }

    fn begins_with_a_copy(&self, copied: &HashSet<usize>) -> bool {
        let own_reply = self.messages.iter().position(|m| m["model"].is_string());
        copied
            .iter()
            .min()
            .is_some_and(|first| own_reply.is_none_or(|own| *first < own))
    }

    fn workspace_folder(&self) -> Option<String> {
        let opening = content_text(&self.messages.first()?["content"]);
        let (_, folders) = opening
            .starts_with("<session_context>")
            .then(|| opening.split_once("- **Workspace Directories:**\n"))??;
        let folder = folders.lines().next()?.trim().strip_prefix("- ")?;
        Some(folder.to_string())
    }

    fn session(&self, namespace: &str, path: &Path) -> SessionUpsert {
        let text = |key: &str| self.meta.get(key).and_then(Value::as_str);
        let file_name = path.file_stem().and_then(|s| s.to_str());
        let id = text("sessionId").or(file_name).unwrap_or("gemini-session");
        let parent = self
            .meta
            .get("subagentMetadata")
            .and_then(|m| m["parentSessionId"].as_str())
            .or_else(|| parent_session(path));
        let root = project_root(path).or_else(|| self.workspace_folder());
        SessionUpsert {
            session_uid: derive_session_uid(namespace, HARNESS, id),
            harness: HARNESS,
            external_session_id: id.to_string(),
            parent_session_uid: parent.map(|p| derive_session_uid(namespace, HARNESS, p)),
            parent_link: parent.map(|_| SessionLink::SubAgent),
            parent_call_id: None,
            // why: Gemini adds a summary only later, and the first title stays; so the prompt is used
            title: None,
            repo_slug: root
                .as_deref()
                .and_then(|r| resolve_repo_context(Path::new(r)))
                .and_then(|r| r.repo_slug),
            git_branch: None,
            cwd_hash: root.map(|r| blake3_hex(r.as_bytes())[..16].to_string()),
            primary_model: self
                .messages
                .iter()
                .rev()
                .find_map(|m| m["model"].as_str())
                .or_else(|| text("model"))
                .map(str::to_string),
            visibility: None,
            title_from_tool: false,
            started_at: parse_timestamp(self.meta.get("startTime"))
                .or_else(|| {
                    self.messages
                        .iter()
                        .find_map(|m| parse_timestamp(m.get("timestamp")))
                })
                .unwrap_or_else(Utc::now),
        }
    }
}

fn project_root(path: &Path) -> Option<String> {
    let chats = path
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "chats"))?;
    let (mut file, _) = open_regular_path(&chats.with_file_name(".project_root"), 4096).ok()?;
    let mut root = String::new();
    file.read_to_string(&mut root).ok()?;
    Some(root.trim().to_string()).filter(|r| !r.is_empty())
}

fn is_blank(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

fn is_context(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("<session_context>") || text.starts_with("<hook_context>")
}

// why: a resumed chat has Gemini's own notice and the person's prompt in one message
fn notice_and_prompt(msg: &Value, is_user: bool) -> Vec<Value> {
    let content = &msg["content"];
    let Some(parts) = content.as_array().filter(|_| is_user) else {
        return vec![content.clone()];
    };
    let has_notice = |part: &Value| is_context(&content_text(part));
    let starts_with_notice = parts.first().is_some_and(has_notice);
    let (first, second): (Vec<Value>, Vec<Value>) = parts
        .iter()
        .cloned()
        .partition(|part| has_notice(part) == starts_with_notice);
    vec![Value::Array(first), Value::Array(second)]
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(content_text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        part => {
            if let Some(text) = part["text"].as_str() {
                return text.to_string();
            }
            for file in ["inlineData", "fileData"] {
                if let Some(mime) = part[file]["mimeType"].as_str() {
                    return format!("[attached: {mime}]");
                }
            }
            String::new()
        }
    }
}

fn result_text(call: &Value) -> String {
    let result = &call["result"];
    let parts = result
        .as_array()
        .map_or(std::slice::from_ref(result), Vec::as_slice);
    let mut out: Vec<String> = Vec::new();
    for part in parts {
        let response = &part["functionResponse"]["response"];
        let text = match (&response["output"], &response["error"]) {
            (Value::String(s), _) | (_, Value::String(s)) => s.clone(),
            _ if !response.is_null() => response.to_string(),
            _ => content_text(part),
        };
        if !text.is_empty() {
            out.push(text);
        }
    }
    if out.is_empty()
        && let Some(shown) = call["resultDisplay"].as_str()
    {
        return shown.to_string();
    }
    out.join("\n")
}

fn handed_in(args: &Value) -> Option<String> {
    let mut answer = args.get("result").unwrap_or(args);
    while let Value::Object(fields) = answer
        && fields.len() == 1
    {
        answer = fields.values().next()?;
    }
    let text = match answer {
        Value::String(text) => text.clone(),
        Value::Null => return None,
        Value::Object(fields) if fields.is_empty() => return None,
        other => serde_json::to_string_pretty(other).ok()?,
    };
    Some(text).filter(|t| !t.trim().is_empty())
}

fn outcome(call: &Value) -> Option<ToolStatus> {
    match call["status"].as_str()? {
        "success" => Some(ToolStatus::Ok),
        "error" => Some(ToolStatus::Error),
        "cancelled" => Some(ToolStatus::Denied),
        _ => None,
    }
}

fn shell_exit(tool: &str, output: &str) -> (Option<i32>, bool) {
    let mut was_killed = false;
    if tool != "run_shell_command" {
        return (None, was_killed);
    }
    // why: these lines follow the command's own output, which may hold similar text
    for line in output.lines().rev().map(str::trim) {
        if let Some(code) = line.strip_prefix("Exit Code: ") {
            return (exit_code_in(code), was_killed);
        }
        was_killed |= line.starts_with("Signal: ");
        let is_footer = ["Signal: ", "Background PIDs: ", "Process Group PGID: "]
            .iter()
            .any(|p| line.starts_with(p));
        if !is_footer && !line.is_empty() && line != "</untrusted_context>" {
            break;
        }
    }
    (None, was_killed)
}

struct MessageEvents<'a> {
    namespace: &'a str,
    session_uid: &'a str,
    key: String,
    first_seq: i64,
    model: Option<String>,
    events: Vec<EventRecord>,
}

impl MessageEvents<'_> {
    fn push(
        &mut self,
        suffix: &str,
        kind: EventKind,
        role: &str,
        at: DateTime<Utc>,
        text: String,
        raw: Value,
    ) -> &mut EventRecord {
        let position = self.events.len();
        self.events.push(EventRecord {
            event_uid: derive_event_uid(self.session_uid, &format!("{}{suffix}", self.key)),
            session_uid: self.session_uid.to_string(),
            seq_num: self.first_seq + position.min(999) as i64,
            parent_event_uid: None,
            event_kind: kind,
            role: Some(role.into()),
            model: self.model.clone(),
            occurred_at: at,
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

    fn push_tool(&mut self, n: usize, call: &Value, at: DateTime<Utc>) {
        let name = call["name"].as_str().unwrap_or("unknown");
        let call_id = call["id"].as_str().map(str::to_string);
        let key = format!(":tool:{}", call_id.clone().unwrap_or_else(|| n.to_string()));
        let status = outcome(call);
        // why: only the finished call names the helper's own session
        let started = call["agentId"]
            .as_str()
            .map(|id| derive_session_uid(self.namespace, HARNESS, id));
        let record = |status| ToolCallRecord {
            started_session_uid: started.clone(),
            call_id: call_id.clone(),
            tool_name: name.to_string(),
            status,
            exit_code: None,
            duration_ms: None,
            error_fingerprint: None,
            error_summary: None,
        };
        let at = parse_timestamp(call.get("timestamp")).unwrap_or(at);
        let text = format!("{name}({})", compact_preview(&call["args"], 512));
        let raw = json!({"message_id": self.key, "toolCall": call});
        let event = self.push(&key, EventKind::ToolCall, "assistant", at, text, raw);
        extract_file_touches(name, &call["args"], &mut event.files_touched);
        event.tool_call = Some(record(
            status.map_or(ToolStatus::Unknown, |_| ToolStatus::Ok),
        ));

        let Some(mut status) = status else {
            return;
        };
        let output = result_text(call);
        let (exit_code, was_killed) = shell_exit(name, &output);
        // why: Gemini calls a command that ran and failed a "success"
        if status == ToolStatus::Ok && (exit_code.is_some_and(|c| c != 0) || was_killed) {
            status = ToolStatus::Error;
        }
        let mut result = record(status);
        result.exit_code = exit_code;
        let mut kind = EventKind::ToolResult;
        if status == ToolStatus::Error {
            kind = EventKind::Error;
            let summary = truncate_chars(&output, 400);
            result.error_fingerprint = Some(derive_error_fingerprint(name, &summary));
            result.error_summary = Some(summary);
        }
        let raw = json!({"message_id": self.key, "result_of": call_id});
        self.push(&format!("{key}:result"), kind, "tool", at, output, raw)
            .tool_call = Some(result);

        // why: a helper hands in its answer with this tool and never writes it as a reply
        if name == "complete_task"
            && status == ToolStatus::Ok
            && let Some(answer) = handed_in(&call["args"])
        {
            let raw = json!({"message_id": self.key, "answer_of": call_id});
            let kind = EventKind::AssistantMsg;
            self.push(&format!("{key}:said"), kind, "assistant", at, answer, raw);
        }
    }
}

// why: the archive keeps the first copy of an event, so late tokens and results are waited for
fn message_events(
    namespace: &str,
    session: &SessionUpsert,
    index: usize,
    msg: &Value,
    is_settled: bool,
) -> (Vec<EventRecord>, bool) {
    let kind = msg["type"].as_str().or_else(|| msg["role"].as_str());
    let is_reply = matches!(kind, Some("gemini" | "model" | "assistant") | None);
    let has_tokens = !msg["tokens"].is_null();
    if is_reply && !has_tokens && !is_settled {
        return (Vec::new(), false);
    }
    let mut out = MessageEvents {
        namespace,
        session_uid: &session.session_uid,
        key: msg["id"].as_str().map_or_else(
            || {
                format!(
                    "idx:{index}:{}",
                    &blake3_hex(msg.to_string().as_bytes())[..12]
                )
            },
            str::to_string,
        ),
        first_seq: index as i64 * 1000,
        model: msg["model"].as_str().map(str::to_string),
        events: Vec::new(),
    };
    let at = parse_timestamp(msg.get("timestamp")).unwrap_or(session.started_at);
    let mut is_final = true;

    let thoughts: Vec<String> = msg["thoughts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let line = |k: &str| t[k].as_str().unwrap_or("").to_string();
            format!("{}\n{}", line("subject"), line("description"))
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    if !thoughts.is_empty() {
        let raw = json!({"message_id": out.key, "thoughts": msg["thoughts"]});
        let text = thoughts.join("\n\n");
        out.push(":thoughts", EventKind::Thinking, "assistant", at, text, raw);
    }

    let is_user = kind == Some("user");
    for (suffix, content) in ["", ":more"].iter().zip(notice_and_prompt(msg, is_user)) {
        let text = content_text(&content);
        if text.trim().is_empty() {
            continue;
        }
        let (event_kind, role) = match kind {
            Some("user") if is_context(&text) => (EventKind::Meta, "system"),
            Some("user") => (EventKind::UserMsg, "user"),
            Some("error") => (EventKind::Error, "system"),
            Some("info" | "warning") => (EventKind::Meta, "system"),
            _ => (EventKind::AssistantMsg, "assistant"),
        };
        let mut raw = msg.clone();
        if let Some(fields) = raw.as_object_mut() {
            fields.remove("toolCalls");
            fields.remove("thoughts");
            fields.insert("content".into(), content);
        }
        out.push(suffix, event_kind, role, at, text, raw);
    }

    for (n, call) in msg["toolCalls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if outcome(call).is_some() || is_settled {
            out.push_tool(n, call, at);
        } else {
            is_final = false;
        }
    }

    // why: Gemini writes the tokens of a reply without text just before its tool calls
    if has_tokens && out.events.is_empty() && !is_settled {
        return (Vec::new(), false);
    }
    if has_tokens {
        let count = |k: &str| token_count(msg["tokens"][k].as_i64());
        if out.events.is_empty() {
            let raw = json!({"message_id": out.key, "tokens": msg["tokens"]});
            out.push(
                ":usage",
                EventKind::Usage,
                "assistant",
                at,
                String::new(),
                raw,
            );
        }
        out.events[0].usage = Some(UsageRecord {
            dedup_key: format!("gemini-cli:{}:{}", session.external_session_id, out.key),
            // why: Gemini's "input" already includes the cached tokens, but not those of tool results
            input_tokens: (count("input") - count("cached")).max(0) + count("tool"),
            output_tokens: count("output"),
            cache_read_tokens: count("cached"),
            cache_write_tokens: 0,
            reasoning_tokens: count("thoughts"),
        });
    }
    (out.events, is_final)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{DiscoveryConfig, GeminiCliAdapter, HarnessAdapter};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    // why: these records must match Gemini CLI's packages/core/src/services/chatRecordingTypes.ts
    pub(crate) fn parse_anything(raw: &str) {
        for chat in [
            Conversation::from_json(raw),
            Conversation::from_jsonl(&format!("{raw}\n")),
        ] {
            let session = chat.session("fuzz", Path::new("session-fuzz.json"));
            for (i, msg) in chat.messages.iter().enumerate() {
                let _ = message_events("t", &session, i, msg, true);
            }
        }
    }

    struct Home {
        dir: tempfile::TempDir,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("work");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::write(
                repo.join(".git/config"),
                "[remote \"origin\"]\n\turl = git@github.com:acme/alpha.git\n",
            )
            .unwrap();
            let project = dir.path().join(".gemini/tmp/alpha");
            std::fs::create_dir_all(project.join("chats/ses-1")).unwrap();
            std::fs::write(project.join(".project_root"), repo.display().to_string()).unwrap();
            Self { dir }
        }

        fn write(&self, name: &str, records: &[Value], is_old: bool) {
            let path = self.dir.path().join(".gemini/tmp/alpha/chats").join(name);
            let text: String = records.iter().map(|r| format!("{r}\n")).collect();
            std::fs::write(&path, text).unwrap();
            if is_old {
                let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(hour_ago).unwrap();
            }
        }

        fn sources(&self) -> Vec<DiscoveredSource> {
            let none = PathBuf::from("/nonexistent");
            GeminiCliAdapter.discover(&DiscoveryConfig {
                home_dir: none,
                claude_config_dir: None,
                codex_home: None,
                cursor_user_dir: None,
                vscode_user_dir: None,
                opencode_data_dir: None,
                kilo_data_dir: None,
                cline_sessions_dir: None,
                gemini_dir: Some(self.dir.path().join(".gemini")),
                pi_agent_dir: None,
                amp_data_dir: None,
                goose_data_dir: None,
                windsurf_dir: None,
                workspace_roots: vec![],
                extra_harness_dirs: BTreeMap::new(),
            })
        }

        fn poll(&self, prev: &mut Option<SourceCheckpoint>) -> PollOutput {
            let mut out = GeminiCliAdapter
                .poll_incremental("team", &self.sources()[0], prev.as_ref())
                .unwrap();
            assert!(!out.more || out.next_checkpoint.as_ref() != prev.as_ref());
            if let Some(cp) = out.next_checkpoint.take() {
                *prev = Some(cp);
            }
            out
        }
    }

    fn meta() -> Value {
        json!({"sessionId": "ses-1", "projectHash": "alpha", "startTime": "2026-12-20T10:00:00.000Z", "lastUpdated": "2026-12-20T10:00:00.000Z"})
    }

    fn prompt() -> Value {
        json!({"id": "g1", "timestamp": "2026-12-20T10:00:01.000Z", "type": "user", "content": [{"text": "Fix src/parser.rs"}]})
    }

    fn reply(tokens: &Value, status: &str) -> Value {
        json!({"id": "g2", "timestamp": "2026-12-20T10:00:02.000Z", "type": "gemini", "content": "On it", "model": "gemini-m",
            "thoughts": [{"subject": "Plan", "description": "Read the file", "timestamp": "2026-12-20T10:00:02.000Z"}],
            "tokens": tokens,
            "toolCalls": [{"id": "t1", "name": "replace", "args": {"file_path": "src/parser.rs"}, "status": status, "timestamp": "2026-12-20T10:00:03.000Z",
                "result": [{"functionResponse": {"id": "t1", "name": "replace", "response": {"output": "edited ok"}}}]}]})
    }

    fn tokens() -> Value {
        json!({"input": 100, "output": 20, "cached": 10, "thoughts": 5, "tool": 0, "total": 125})
    }

    fn texts(out: &PollOutput) -> Vec<&str> {
        out.events.iter().map(|e| e.text_body.as_str()).collect()
    }

    const CALL: &str = "replace({\"file_path\":\"src/parser.rs\"})";

    // why: comparing every message with every other one takes hours for a large file
    #[test]
    fn long_chats_are_read_in_reasonable_time() {
        const MANY: usize = 5_000;
        let began = std::time::Instant::now();
        let message = |i: usize, id: &str, hour: usize| {
            json!({"id": id, "type": "gemini", "timestamp": format!("2025-12-21T0{hour}:00:01Z"),
                "content": [{"text": "x"}],
                "toolCalls": [{"id": format!("{hour}t{i}"), "name": "a", "status": "success"}]})
        };
        let start = |hour: usize| json!({"sessionId": "s1", "startTime": format!("2025-12-21T0{hour}:00:00Z")});
        let chat = |hour: usize| {
            let messages = (0..MANY).map(|i| message(i, &format!("{hour}m{i}"), hour));
            [start(hour)]
                .into_iter()
                .chain(messages)
                .collect::<Vec<_>>()
        };
        let home = Home::new();
        home.write("session-0-abcd1234.jsonl", &chat(6), true);
        home.write("session-1-abcd1234.jsonl", &chat(8), true);
        let sources = home.sources();
        let second = sources
            .iter()
            .find(|s| s.path.ends_with("session-1-abcd1234.jsonl"));
        let read = poll_gemini_file("team", second.unwrap(), None).unwrap();
        assert!(read.events.len() > MANY);

        let repeated: String = (0..MANY)
            .map(|i| format!("{}\n", message(i, "m", 6)))
            .collect();
        let chat = Conversation::from_jsonl(&repeated);
        assert_eq!(
            chat.messages[0]["toolCalls"].as_array().unwrap().len(),
            MANY
        );
        assert!(began.elapsed().as_secs() < 20, "{:?}", began.elapsed());
    }

    #[test]
    fn current_jsonl_sessions_are_read_with_tools_tokens_and_repo() {
        let home = Home::new();
        let lines = [
            meta(),
            prompt(),
            reply(&tokens(), "success"),
            json!({"$set": {"summary": "Fix the parser"}}),
        ];
        home.write("session-2026-12-20T10-00-ses1.jsonl", &lines, true);
        let mut cp = None;
        let out = home.poll(&mut cp);
        assert_eq!(
            texts(&out),
            [
                "Fix src/parser.rs",
                "Plan\nRead the file",
                "On it",
                CALL,
                "edited ok"
            ]
        );
        assert_eq!(out.events[3].files_touched[0].path_rel, "src/parser.rs");
        assert_eq!(out.events[4].event_kind, EventKind::ToolResult);
        assert_eq!(
            out.events[4].tool_call.as_ref().unwrap().call_id.as_deref(),
            Some("t1")
        );
        let usage: Vec<_> = out.events.iter().filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!(usage.len(), 1);
        assert_eq!((usage[0].input_tokens, usage[0].output_tokens), (90, 20));
        let ses = &out.sessions[0];
        assert_eq!(ses.external_session_id, "ses-1");
        assert_eq!(ses.repo_slug.as_deref(), Some("github.com/acme/alpha"));
        assert_eq!(ses.title, None);
        assert_eq!(ses.primary_model.as_deref(), Some("gemini-m"));
        assert_eq!(ses.started_at.to_rfc3339(), "2026-12-20T10:00:00+00:00");
        assert!(home.poll(&mut cp).events.is_empty());
    }

    #[test]
    fn a_message_written_again_as_it_grows_is_saved_once_and_complete() {
        let home = Home::new();
        let name = "session-2026-12-20T10-00-ses1.jsonl";
        let mut lines = vec![meta(), prompt(), reply(&Value::Null, "executing")];
        let mut cp = None;
        home.write(name, &lines, false);
        assert_eq!(texts(&home.poll(&mut cp)), ["Fix src/parser.rs"]);
        lines.push(reply(&tokens(), "executing"));
        home.write(name, &lines, false);
        let out = home.poll(&mut cp);
        assert_eq!(texts(&out), ["Plan\nRead the file", "On it"]);
        assert_eq!(out.events[0].usage.as_ref().unwrap().output_tokens, 20);
        lines.push(reply(&tokens(), "success"));
        // why: Gemini CLI later shortens old results, and a rewind only affects the next prompt
        lines.push(json!({"$patch": {"updates": [{"id": "g2", "toolCalls": [{"id": "t1", "result": "masked"}]}]}}));
        lines.push(json!({"$rewindTo": "g1"}));
        home.write(name, &lines, false);
        assert_eq!(texts(&home.poll(&mut cp)), [CALL, "edited ok"]);
        assert!(home.poll(&mut cp).events.is_empty());
    }

    #[test]
    fn old_json_sessions_keep_their_tool_calls_and_match_the_converted_file() {
        let home = Home::new();
        let mut record = meta();
        record["messages"] = json!([prompt(), reply(&tokens(), "error")]);
        home.write("session-old.json", &[record], true);
        let old = home.poll(&mut None);
        assert_eq!(old.events.len(), 5);
        assert_eq!(old.events[4].event_kind, EventKind::Error);

        let converted = Home::new();
        let lines = [meta(), prompt(), reply(&tokens(), "error")];
        converted.write("session-old.jsonl", &lines, true);
        let new = converted.poll(&mut None);
        let uids = |o: &PollOutput| {
            o.events
                .iter()
                .map(|e| e.event_uid.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(uids(&old), uids(&new));
    }

    fn read_all(home: &Home, cps: &mut HashMap<PathBuf, SourceCheckpoint>) -> Vec<EventRecord> {
        let mut events = Vec::new();
        for source in home.sources() {
            let prev = cps.get(&source.path);
            let out = GeminiCliAdapter.poll_incremental("team", &source, prev);
            let out = out.unwrap();
            cps.extend(out.next_checkpoint.map(|cp| (source.path, cp)));
            events.extend(out.events);
        }
        events
    }

    fn sorted_texts(mut events: Vec<EventRecord>) -> Vec<String> {
        events.sort_by_key(|e| (e.seq_num, e.occurred_at));
        events.into_iter().map(|e| e.text_body).collect()
    }

    #[test]
    fn a_chat_in_two_files_is_in_order_and_has_each_call_once() {
        let at = |mut v: Value, id: &str, sec: u32| {
            v["id"] = json!(id);
            v["timestamp"] = json!(format!("2026-12-20T10:00:{sec:02}.000Z"));
            v
        };
        let say = |id: &str, sec, text: &str| {
            let mut v = prompt();
            v["content"] = json!([{"text": text}]);
            at(v, id, sec)
        };
        let answer = |id: &str, sec, text: &str| {
            at(
                json!({"type": "gemini", "content": text, "tokens": tokens()}),
                id,
                sec,
            )
        };
        let call = |status: &str, sec| {
            let mut c = reply(&tokens(), status)["toolCalls"][0].take();
            c["timestamp"] = json!(format!("2026-12-20T10:00:{sec}.000Z"));
            json!([c])
        };
        let first_part = vec![
            meta(),
            say("n", 0, "<session_context>x</session_context>"),
            say("p1", 1, "one"),
            answer("a1", 2, "first answer"),
        ];
        let mut second = vec![meta(), first_part[1].clone(), say("p2", 31, "two")];
        second[0]["startTime"] = json!("2026-12-20T10:00:30.000Z");
        let mut open = answer("a2", 32, "let me look");
        open["thoughts"] = json!([{"subject": "Plan", "description": "Look"}]);
        open["toolCalls"] = call("scheduled", 32);
        second.push(open);
        let mut first = first_part.clone();
        let mut with_result = first_part[3].clone();
        with_result["toolCalls"] = call("success", 40);
        first.extend([
            with_result,
            answer("a3", 41, "done"),
            say("p3", 50, "three"),
        ]);
        let want = [
            "<session_context>x</session_context>",
            "one",
            "first answer",
            "two",
            "Plan\nLook",
            "let me look",
            CALL,
            "edited ok",
            "done",
            "three",
        ];

        let home = Home::new();
        let (one, two) = ("session-t-abc.jsonl", "session-t-1-abc.jsonl");
        home.write(one, &first, true);
        home.write(two, &second, true);
        assert_eq!(sorted_texts(read_all(&home, &mut HashMap::new())), want);

        let home = Home::new();
        let mut cps = HashMap::new();
        home.write(one, &first_part, true);
        let mut events = read_all(&home, &mut cps);
        for n in 1..=second.len() {
            home.write(two, &second[..n], n == second.len());
            events.extend(read_all(&home, &mut cps));
        }
        assert!(!events.iter().any(|e| e.text_body == CALL));
        home.write(one, &first, true);
        events.extend(read_all(&home, &mut cps));
        assert_eq!(sorted_texts(events), want);
        assert!(read_all(&home, &mut cps).is_empty());

        std::fs::remove_file(
            home.sources()
                .iter()
                .find(|s| s.path.ends_with(one))
                .unwrap()
                .path
                .clone(),
        )
        .unwrap();
        let alone = sorted_texts(read_all(&home, &mut HashMap::new()));
        assert_eq!(alone.last().unwrap(), CALL);
    }

    #[test]
    fn subagent_files_are_found_and_linked_to_their_parent() {
        let home = Home::new();
        let mut first = meta();
        first["sessionId"] = json!("sub-1");
        first["kind"] = json!("subagent");
        home.write("ses-1/sub-1.jsonl", &[first, prompt()], true);
        home.write("notes.jsonl", &[prompt()], true);
        assert_eq!(home.sources().len(), 1);
        let out = home.poll(&mut None);
        assert_eq!(
            out.sessions[0].parent_session_uid,
            Some(derive_session_uid("team", HARNESS, "ses-1"))
        );
        assert_eq!(out.sessions[0].parent_link, Some(SessionLink::SubAgent));
        assert_eq!(
            out.sessions[0].repo_slug.as_deref(),
            Some("github.com/acme/alpha")
        );
    }

    #[test]
    fn a_long_session_is_split_over_several_reads() {
        let home = Home::new();
        let mut lines = vec![meta()];
        for i in 0..8 {
            let mut msg = prompt();
            msg["id"] = json!(format!("m{i}"));
            msg["content"] = json!("x".repeat(500_000));
            lines.push(msg);
        }
        home.write("session-long.jsonl", &lines, true);
        let mut cp = None;
        let reads: Vec<_> = (0..4).map(|_| home.poll(&mut cp)).collect();
        let counts: Vec<_> = reads.iter().map(|o| o.events.len()).collect();
        assert_eq!(counts.iter().sum::<usize>(), 8);
        assert!(counts[0] < 8 && counts[3] == 0, "{counts:?}");
        assert!(reads[0].more && !reads[3].more);
    }

    #[test]
    fn a_genuine_session_file_is_read_correctly() {
        let home = Home::new();
        std::fs::remove_file(home.dir.path().join(".gemini/tmp/alpha/.project_root")).unwrap();
        let lines: Vec<Value> = include_str!("../tests/fixtures/gemini-cli-session.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        home.write("session-2026-12-22T07-42-08cf8c09.jsonl", &lines, true);
        let out = home.poll(&mut None);
        let kinds: Vec<_> = out.events.iter().map(|e| e.event_kind).collect();
        assert_eq!(
            kinds,
            [EventKind::Meta, EventKind::UserMsg, EventKind::AssistantMsg]
        );
        assert_eq!(
            texts(&out)[1..],
            [
                "Probe question: platypus-turnstile",
                "Canned reply: wombat-semaphore."
            ]
        );
        let usage = out.events[2].usage.as_ref().unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (10, 8));
        assert_eq!(
            out.sessions[0].cwd_hash.as_deref(),
            Some(&blake3_hex(b"/home/tester/probe/proj")[..16])
        );
    }

    #[test]
    fn a_prompt_in_one_message_with_a_notice_is_still_a_prompt() {
        let notice = "<session_context>\nToday is Tuesday\n</session_context>";
        let hook = "<hook_context>Use tabs</hook_context>";
        let asked = "Fix src/parser.rs";
        let (meta_kind, user) = (EventKind::Meta, EventKind::UserMsg);
        for (parts, want) in [
            (
                vec![notice, asked],
                vec![(meta_kind, notice), (user, asked)],
            ),
            (vec![asked, hook], vec![(user, asked), (meta_kind, hook)]),
            (vec![notice], vec![(meta_kind, notice)]),
            (vec![asked, "now"], vec![(user, "Fix src/parser.rs\nnow")]),
        ] {
            let home = Home::new();
            let mut message = prompt();
            message["content"] = parts.iter().map(|t| json!({"text": t})).collect();
            home.write("session-resumed.jsonl", &[meta(), message], true);
            let out = home.poll(&mut None);
            let got: Vec<_> = out
                .events
                .iter()
                .map(|e| (e.event_kind, e.text_body.as_str()))
                .collect();
            assert_eq!(got, want);
            let raw = &out.events[0].raw_verbatim_json;
            assert_eq!(raw.contains(asked), want[0].1.contains(asked));
        }
    }

    #[test]
    fn reading_after_every_line_gives_the_same_as_reading_once() {
        let home = Home::new();
        let name = "session-pieces.jsonl";
        let mut lines = vec![meta(), prompt()];
        for step in [
            reply(&Value::Null, "executing"),
            reply(&tokens(), "executing"),
            reply(&tokens(), "success"),
        ] {
            lines.push(step);
        }
        let mut next = prompt();
        next["id"] = json!("g3");
        lines.push(next);
        let show = |o: &PollOutput| {
            o.events
                .iter()
                .map(|e| format!("{e:?}"))
                .collect::<Vec<_>>()
        };
        let mut cp = None;
        let mut pieces = Vec::new();
        for n in 1..=lines.len() {
            home.write(name, &lines[..n], false);
            let whole = std::fs::read_to_string(&home.sources()[0].path).unwrap();
            let line_len = lines[n - 1].to_string().len();
            for missing in [line_len / 2, 1, 0] {
                let path = &home.sources()[0].path;
                std::fs::write(path, &whole[..whole.len() - missing]).unwrap();
                pieces.extend(show(&home.poll(&mut cp)));
            }
        }
        home.write(name, &lines, true);
        let path = &home.sources()[0].path;
        let whole = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, whole.trim_end()).unwrap();
        assert!(show(&home.poll(&mut None)).iter().any(|e| e.contains("g3")));
        home.write(name, &lines, true);
        pieces.extend(show(&home.poll(&mut cp)));
        assert_eq!(pieces, show(&home.poll(&mut None)));
        assert_eq!(pieces.len(), 6);
    }

    #[test]
    fn a_genuine_helper_keeps_its_answer_and_reads_the_same_in_pieces() {
        let home = Home::new();
        let name = "ses-1/helper.jsonl";
        let lines: Vec<Value> = include_str!("../tests/fixtures/gemini-cli-0.74.1-helper.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let mut cp = None;
        let mut events = Vec::new();
        let mut sessions = Vec::new();
        for n in 1..=lines.len() {
            home.write(name, &lines[..n], false);
            let out = home.poll(&mut cp);
            events.extend(out.events);
            sessions.extend(out.sessions);
        }
        home.write(name, &lines, true);
        events.extend(home.poll(&mut cp).events);
        let once = home.poll(&mut None);
        assert_eq!(events, once.events);
        assert!(sessions.iter().chain(&once.sessions).all(|s| {
            s.title.is_none()
                && s.parent_session_uid == Some(derive_session_uid("team", HARNESS, "ses-1"))
        }));
        let last = once.events.last().unwrap();
        assert_eq!(last.event_kind, EventKind::AssistantMsg);
        assert!(last.text_body.starts_with("Answer to prompt kid: "));
        assert!(last.text_body.len() > 5_000);
        let replies = once.events.iter();
        let replies = replies.filter(|e| e.event_kind == EventKind::AssistantMsg);
        assert_eq!(replies.count(), 2);
    }

    #[test]
    fn only_an_accepted_answer_of_a_helper_becomes_a_reply() {
        let report = json!({"files": ["a.rs"], "summary": "ok"});
        let pretty = serde_json::to_string_pretty(&report).unwrap();
        for (args, status, want) in [
            (json!({"result": "done"}), "success", Some("done")),
            (
                json!({"result": {"response": "done"}}),
                "success",
                Some("done"),
            ),
            (json!({"report": report}), "success", Some(pretty.as_str())),
            (json!({"result": "done"}), "error", None),
            (json!({"result": {}}), "success", None),
            (json!({}), "success", None),
        ] {
            let home = Home::new();
            let mut msg = reply(&tokens(), status);
            msg["toolCalls"][0]["name"] = json!("complete_task");
            msg["toolCalls"][0]["args"] = args.clone();
            home.write("session-a.jsonl", &[meta(), prompt(), msg], true);
            let out = home.poll(&mut None);
            let said = out.events.last().unwrap();
            let said = (said.event_kind == EventKind::AssistantMsg).then_some(&*said.text_body);
            assert_eq!(said, want, "{args} {status}");
        }
    }

    #[test]
    fn tokens_that_come_late_are_sent_with_their_message() {
        let home = Home::new();
        let name = "session-late.jsonl";
        let mut lines = vec![meta(), prompt(), reply(&Value::Null, "success")];
        let mut cp = None;
        home.write(name, &lines, true);
        let first = home.poll(&mut cp);
        assert_eq!(first.events.len(), 5);
        assert!(first.events.iter().all(|e| e.usage.is_none()));
        lines.push(reply(&tokens(), "success"));
        home.write(name, &lines, true);
        let late = home.poll(&mut cp);
        assert_eq!(late.events.len(), 1);
        assert_eq!(late.events[0].event_uid, first.events[1].event_uid);
        assert_eq!(late.events[0].text_body, first.events[1].text_body);
        assert_eq!(late.events[0].usage.as_ref().unwrap().output_tokens, 20);
        lines.push(json!({"$set": {"lastUpdated": "2026-12-20T11:00:00.000Z"}}));
        home.write(name, &lines, true);
        assert!(home.poll(&mut cp).events.is_empty());
    }

    #[test]
    fn a_finished_call_names_the_helper_it_started() {
        let home = Home::new();
        let [scheduled, mut done] = ["scheduled", "success"].map(|s| reply(&tokens(), s));
        done["toolCalls"][0]["agentId"] = json!("sub-1");
        home.write(
            "session-a.jsonl",
            &[meta(), prompt(), scheduled, done],
            true,
        );
        let out = home.poll(&mut None);
        let calls = out.events.iter().filter_map(|e| e.tool_call.as_ref());
        let started: Vec<_> = calls.map(|c| c.started_session_uid.clone()).collect();
        let helper = Some(derive_session_uid("team", HARNESS, "sub-1"));
        assert_eq!(started, [helper.clone(), helper]);
    }
}
