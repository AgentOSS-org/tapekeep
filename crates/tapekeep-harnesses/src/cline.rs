use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tapekeep_schema::{
    EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, SessionLink, SessionUpsert,
    ToolCallRecord, ToolStatus, UsageRecord, blake3_hex, derive_error_fingerprint,
    derive_event_uid, derive_session_uid, token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::parsers::{
    compact_preview, exit_code_in, extract_file_touches, parse_timestamp, truncate_chars,
};
use crate::safe_fs::{
    FileIdentity, MAX_SAFE_FILE_BYTES, normalize_git_remote_url, open_regular_path,
    resolve_repo_context,
};
use crate::{
    AdapterTier, DiscoveredSource, HarnessError, PollOutput, canonical_or_clone, closed,
    collect_files_with_ext,
};

const MESSAGES_SUFFIX: &str = ".messages.json";

pub(crate) fn sessions_dir(home: &Path, dir: impl Fn(&str) -> Option<PathBuf>) -> PathBuf {
    dir("CLINE_SESSION_DATA_DIR").unwrap_or_else(|| {
        dir("CLINE_DATA_DIR")
            .unwrap_or_else(|| {
                dir("CLINE_DIR")
                    .unwrap_or_else(|| home.join(".cline"))
                    .join("data")
            })
            .join("sessions")
    })
}

pub(crate) fn sessions_dir_inside(custom: &Path) -> Option<PathBuf> {
    if custom.file_name().is_some_and(|n| n == "sessions") && closed::is_dir(custom) {
        return Some(custom.to_path_buf());
    }
    ["data/sessions", "sessions"]
        .iter()
        .map(|sub| custom.join(sub))
        .find(|p| closed::is_dir(p))
}

pub(crate) fn is_messages_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(MESSAGES_SUFFIX))
}

pub(crate) fn discover_sessions(
    root: &Path,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<DiscoveredSource>,
) {
    collect_files_with_ext(root, "json", 3, &mut |path, size_bytes| {
        if is_messages_file(&path) && seen.insert(canonical_or_clone(&path)) {
            out.push(DiscoveredSource {
                source_id: format!(
                    "cline-session:{}",
                    blake3_hex(path.to_string_lossy().as_bytes())
                ),
                harness: HarnessKind::Cline,
                tier: AdapterTier::Tier1Verified,
                path,
                size_bytes,
                note: "Cline session messages.json (rewritten in place)".into(),
                repo_slug: None,
            });
        }
    });
}

pub(crate) fn poll_session(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (mut file, ident) = open_regular_path(&source.path, MAX_SAFE_FILE_BYTES)?;
    if prev.is_some_and(|cp| cp.mtime_ns == ident.mtime_ns && cp.size_bytes == ident.size_bytes) {
        return Ok(PollOutput::default());
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    // why: Cline rewrites the file in place, so half a file means "read it again next time"
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return Ok(PollOutput::default());
    };
    let manifest = read_manifest(&source.path);
    let (session, events, undated) = parse_session(namespace, &source.path, &doc, &manifest);
    let out = only_new(source, prev, &ident, &raw, vec![session], events);
    Ok(PollOutput { undated, ..out }.mark_retelling())
}

pub(crate) fn only_new(
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
    ident: &FileIdentity,
    raw: &str,
    mut sessions: Vec<SessionUpsert>,
    events: Vec<EventRecord>,
) -> PollOutput {
    let sent = prev.map_or(0, |cp| usize::try_from(cp.line_num).unwrap_or(0));
    let unchanged_start = prev
        .is_some_and(|cp| sent <= events.len() && cp.header_blake3 == uid_hash(&events[..sent]));
    let next_checkpoint = Some(SourceCheckpoint {
        source_id: source.source_id.clone(),
        harness: source.harness.as_str().into(),
        path: source.path.display().to_string(),
        dev_id: ident.dev_id,
        inode: ident.inode,
        header_blake3: uid_hash(&events),
        byte_offset: ident.size_bytes,
        line_num: events.len() as u64,
        last_rowid: 0,
        last_updated_ts: 0,
        snapshot_hash: blake3_hex(raw.as_bytes()),
        mtime_ns: ident.mtime_ns,
        size_bytes: ident.size_bytes,
    });
    let events: Vec<EventRecord> = events
        .into_iter()
        .skip(if unchanged_start { sent } else { 0 })
        .collect();
    sessions.retain(|s| events.iter().any(|e| e.session_uid == s.session_uid));
    PollOutput {
        sessions,
        events,
        next_checkpoint,
        ..PollOutput::default()
    }
}

fn uid_hash(events: &[EventRecord]) -> String {
    let uids: Vec<&str> = events.iter().map(|e| e.event_uid.as_str()).collect();
    blake3_hex(uids.join("\n").as_bytes())
}

fn read_manifest(messages_path: &Path) -> Value {
    let Some(folder) = messages_path.parent() else {
        return Value::Null;
    };
    let name = |s: Option<&std::ffi::OsStr>| s.map(|n| n.to_string_lossy().into_owned());
    let own = name(messages_path.file_name())
        .and_then(|n| n.strip_suffix(MESSAGES_SUFFIX).map(str::to_string));
    let lead = name(folder.file_name());
    [own, lead]
        .into_iter()
        .flatten()
        .find_map(|stem| read_json_beside(messages_path, &format!("{stem}.json")))
        .unwrap_or(Value::Null)
}

pub(crate) fn read_json_beside(path: &Path, name: &str) -> Option<Value> {
    for _ in 0..3 {
        let (mut file, _) =
            open_regular_path(&path.with_file_name(name), MAX_SAFE_FILE_BYTES).ok()?;
        let mut raw = String::new();
        if file.read_to_string(&mut raw).is_ok()
            && let Ok(doc) = serde_json::from_str(&raw)
        {
            return Some(doc);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    None
}

pub(crate) fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn parse_session(
    namespace: &str,
    path: &Path,
    doc: &Value,
    manifest: &Value,
) -> (SessionUpsert, Vec<EventRecord>, HashSet<String>) {
    let no_messages = Vec::new();
    let messages = doc
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&no_messages);
    let file_stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(MESSAGES_SUFFIX))
        .unwrap_or("cline-session");
    let session_id = text_at(doc, "/sessionId").unwrap_or(file_stem);
    let session_uid = derive_session_uid(namespace, HarnessKind::Cline, session_id);
    let cwd = text_at(manifest, "/cwd").or_else(|| text_at(manifest, "/workspace_root"));
    let own_manifest = text_at(manifest, "/session_id") == Some(session_id);
    let first_ts = messages.iter().find_map(|m| parse_timestamp(m.get("ts")));
    let told_start = parse_timestamp(manifest.get("started_at"))
        .filter(|_| own_manifest)
        // why: a chat whose first messages have no time began before the first time in it
        .or_else(|| parse_timestamp(messages.first()?.get("ts")));
    let started_at = told_start
        .or(first_ts)
        .or_else(|| parse_timestamp(doc.get("updated_at")))
        .unwrap_or_else(Utc::now);

    let mut reader = MessageReader {
        session_uid: &session_uid,
        session_id,
        tool_names: HashMap::new(),
        events: Vec::new(),
        undated: HashSet::new(),
    };
    let mut last_ts = started_at;
    for (idx, msg) in messages.iter().enumerate() {
        let own_ts = parse_timestamp(msg.get("ts"));
        last_ts = own_ts.unwrap_or(last_ts);
        reader.message(idx, msg, last_ts, own_ts.is_some());
    }
    let mut undated = reader.undated;
    if told_start.is_none() {
        undated.insert(session_uid.clone());
    }
    let mut events = reader.events;
    if own_manifest {
        let own_since = own_since(manifest, session_id, started_at);
        events.retain(|e| e.event_kind != EventKind::Usage || e.occurred_at >= own_since);
        if events.iter().any(|e| e.occurred_at < own_since) {
            undated.insert(session_uid.clone());
        }
        let copied = events.iter_mut().filter(|e| e.occurred_at < own_since);
        copied.for_each(|e| e.usage = None);
    }

    let title = text_at(manifest, "/metadata/title")
        .or_else(|| text_at(manifest, "/prompt"))
        .filter(|_| own_manifest)
        .map(typed_text)
        .or_else(|| {
            events
                .iter()
                .find(|e| e.event_kind == EventKind::UserMsg)
                .map(|e| e.text_body.clone())
        })
        .and_then(|t| t.lines().next().map(|l| truncate_chars(l.trim(), 120)))
        .filter(|t| !t.is_empty());
    let started_by = text_at(doc, "/origin/parentThreadId").map(|p| (p, SessionLink::SubAgent));
    let parent = started_by.or_else(|| {
        let from = text_at(manifest, "/metadata/fork/forkedFromSessionId")?;
        (own_manifest && from != session_id).then_some((from, SessionLink::Fork))
    });
    let session = SessionUpsert {
        harness: HarnessKind::Cline,
        external_session_id: session_id.to_string(),
        parent_session_uid: parent
            .map(|(id, _)| derive_session_uid(namespace, HarnessKind::Cline, id)),
        parent_link: parent.map(|(_, link)| link),
        parent_call_id: None,
        title,
        repo_slug: cwd
            .and_then(|c| resolve_repo_context(Path::new(c)))
            .and_then(|r| r.repo_slug)
            .or_else(|| text_at(manifest, "/metadata/git/url").and_then(normalize_git_remote_url)),
        git_branch: text_at(manifest, "/metadata/git/branch").map(str::to_string),
        cwd_hash: cwd.map(|c| blake3_hex(c.as_bytes())[..16].to_string()),
        primary_model: messages
            .iter()
            .rev()
            .find_map(|m| text_at(m, "/modelInfo/id"))
            .or_else(|| text_at(manifest, "/model"))
            .map(str::to_string),
        visibility: None,
        title_from_tool: false,
        started_at,
        session_uid,
    };
    (session, events, undated)
}

// why: a fork, an undo or an import starts with another chat's messages, and their tokens count there
fn own_since(manifest: &Value, session_id: &str, started_at: DateTime<Utc>) -> DateTime<Utc> {
    // why: the id holds the time of the first start, which stays right if started_at ever moves
    let started_at = session_id
        .split_once('_')
        .and_then(|(ms, _)| DateTime::from_timestamp_millis(ms.parse().ok()?))
        .map_or(started_at, |first| first.min(started_at));
    let being_imported = text_at(manifest, "/metadata/sessionHistoryOrigin/mode") == Some("import");
    parse_timestamp(manifest.pointer("/metadata/importedFrom/importedAt"))
        .or(being_imported.then_some(DateTime::<Utc>::MAX_UTC))
        .map_or(started_at, |imported_at| imported_at.max(started_at))
}

fn typed_text(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    while let Some(start) = text.find("<mode_notice>")
        && let Some(len) = text[start..].find("</mode_notice>")
    {
        text.replace_range(start..start + len + "</mode_notice>".len(), "");
    }
    for tag in ["user_input", "user_command"] {
        let trimmed = text.trim();
        let close = format!("</{tag}>");
        if let Some(rest) = trimmed.strip_prefix(&format!("<{tag} "))
            && let Some((attrs, rest)) = rest.split_once('>')
            && let Some(end) = rest.rfind(&close)
        {
            let slash = attrs
                .strip_prefix("slash=\"")
                .and_then(|a| a.split('"').next())
                .map(|name| format!("/{name} "))
                .unwrap_or_default();
            text = format!("{slash}{}{}", &rest[..end], &rest[end + close.len()..]);
        }
    }
    text.trim().to_string()
}

pub(crate) struct MessageReader<'a> {
    pub session_uid: &'a str,
    pub session_id: &'a str,
    pub tool_names: HashMap<String, String>,
    pub events: Vec<EventRecord>,
    pub undated: HashSet<String>,
}

pub(crate) struct Message<'a> {
    pub key: String,
    pub role: &'a str,
    pub model: Option<&'a str>,
    pub ts: DateTime<Utc>,
    pub usage: Option<UsageRecord>,
    pub is_notice: bool,
    pub is_dated: bool,
}

pub(crate) struct Body {
    pub kind: EventKind,
    pub text: String,
    pub tool_call: Option<ToolCallRecord>,
    pub files: Vec<FileTouchRecord>,
}

impl Body {
    pub(crate) fn text(kind: EventKind, text: String) -> Self {
        Self {
            kind,
            text,
            tool_call: None,
            files: Vec::new(),
        }
    }
}

impl MessageReader<'_> {
    fn message(&mut self, idx: usize, raw: &Value, ts: DateTime<Utc>, has_time: bool) {
        let key = text_at(raw, "/id").map_or_else(
            || format!("{idx}:{}", ts.timestamp_millis()),
            str::to_string,
        );
        let mut msg = Message {
            role: text_at(raw, "/role").unwrap_or("assistant"),
            model: text_at(raw, "/modelInfo/id"),
            ts,
            usage: read_usage(
                raw.get("metrics"),
                format!("cline:{}:{key}", self.session_id),
            ),
            is_notice: raw.pointer("/metadata/userRunSpan").and_then(Value::as_i64) == Some(0),
            is_dated: has_time
                && raw.pointer("/metadata/kind").and_then(Value::as_str)
                    != Some("compaction_summary"),
            key,
        };
        let provider_tools = raw
            .pointer("/metadata/modelToolActivities")
            .and_then(Value::as_array);
        for (n, activity) in provider_tools.into_iter().flatten().enumerate() {
            let id = &activity["toolCallId"];
            let name = &activity["toolName"];
            let call =
                json!({"type": "tool_use", "id": id, "name": name, "input": activity["input"]});
            self.block(&mut msg, &format!("provider{n}:call"), &call, &call);
            if activity.get("output").is_some() || activity.get("isError").is_some() {
                let result = json!({"type": "tool_result", "tool_use_id": id, "name": name,
                    "content": activity["output"], "is_error": activity["isError"]});
                self.block(&mut msg, &format!("provider{n}:result"), &result, &result);
            }
        }
        match raw.get("content") {
            Some(Value::String(text)) => {
                self.block(&mut msg, "0", &json!({"type": "text", "text": text}), raw);
            }
            Some(Value::Array(blocks)) => {
                for (n, block) in blocks.iter().enumerate() {
                    self.block(&mut msg, &n.to_string(), block, block);
                }
            }
            _ => {}
        }
        if msg.usage.is_some() {
            self.push(
                &mut msg,
                "usage",
                Body::text(EventKind::Usage, String::new()),
                raw,
            );
        }
    }

    pub(crate) fn block(&mut self, msg: &mut Message<'_>, part: &str, block: &Value, raw: &Value) {
        let body = match text_at(block, "/type").unwrap_or("text") {
            "tool_use" => self.tool_call(block),
            "tool_result" => self.tool_result(block),
            "thinking" => Body::text(
                EventKind::Thinking,
                text_at(block, "/thinking").unwrap_or("").to_string(),
            ),
            "text" => {
                let text = text_at(block, "/text").unwrap_or("");
                match (msg.role, msg.is_notice) {
                    ("user", true) => Body::text(EventKind::Meta, text.to_string()),
                    ("user", false) => Body::text(EventKind::UserMsg, typed_text(text)),
                    _ => Body::text(EventKind::AssistantMsg, text.to_string()),
                }
            }
            other => {
                let label = text_at(block, "/path")
                    .map_or_else(|| format!("[{other}]"), |path| format!("[{other}: {path}]"));
                let kind = match (other, msg.role) {
                    ("redacted_thinking", _) => EventKind::Thinking,
                    (_, "user") => EventKind::UserMsg,
                    _ => EventKind::AssistantMsg,
                };
                Body::text(kind, label)
            }
        };
        if !body.text.is_empty() {
            self.push(msg, part, body, raw);
        }
    }

    pub(crate) fn tool_call(&mut self, block: &Value) -> Body {
        let tool_name = text_at(block, "/name").unwrap_or("unknown").to_string();
        let call_id = text_at(block, "/id").map(str::to_string);
        if let Some(id) = &call_id {
            self.tool_names.insert(id.clone(), tool_name.clone());
        }
        let input = block.get("input").unwrap_or(&Value::Null);
        Body {
            kind: EventKind::ToolCall,
            text: format!("{tool_name}({})", compact_preview(input, 1024)),
            files: touched_files(&tool_name, input),
            tool_call: Some(ToolCallRecord {
                started_session_uid: None,
                call_id,
                tool_name,
                status: ToolStatus::Unknown,
                exit_code: None,
                duration_ms: None,
                error_fingerprint: None,
                error_summary: None,
            }),
        }
    }

    pub(crate) fn tool_result(&self, block: &Value) -> Body {
        let call_id = text_at(block, "/tool_use_id");
        let tool_name = text_at(block, "/name")
            .or_else(|| call_id.and_then(|id| self.tool_names.get(id).map(String::as_str)))
            .unwrap_or("unknown")
            .to_string();
        let content = block.get("content").unwrap_or(&Value::Null);
        let parsed = content
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let content = parsed.as_ref().filter(|v| v.is_object()).unwrap_or(content);
        let parts = content
            .as_array()
            .map_or(std::slice::from_ref(content), Vec::as_slice);
        let failed = block.get("is_error").and_then(Value::as_bool) == Some(true)
            || parts
                .iter()
                .any(|p| p.get("success").and_then(Value::as_bool) == Some(false));
        let texts: Vec<&str> = parts
            .iter()
            .filter_map(|p| {
                ["result", "text", "error"]
                    .iter()
                    .find_map(|k| p.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()))
            })
            .collect();
        let mut text = if texts.len() == parts.len() {
            truncate_chars(&texts.join("\n"), 2048)
        } else {
            compact_preview(content, 2048)
        };
        if text.is_empty() {
            text = "(no output)".into();
        }
        let error = |max| failed.then(|| truncate_chars(&text, max));
        Body {
            kind: if failed {
                EventKind::Error
            } else {
                EventKind::ToolResult
            },
            files: Vec::new(),
            tool_call: Some(ToolCallRecord {
                started_session_uid: None,
                call_id: call_id.map(str::to_string),
                status: if failed {
                    ToolStatus::Error
                } else {
                    ToolStatus::Ok
                },
                exit_code: exit_code(parts),
                duration_ms: None,
                error_fingerprint: failed.then(|| derive_error_fingerprint(&tool_name, &text)),
                error_summary: error(512),
                tool_name,
            }),
            text,
        }
    }

    pub(crate) fn push(&mut self, msg: &mut Message<'_>, part: &str, body: Body, raw: &Value) {
        let role = match body.kind {
            EventKind::ToolResult | EventKind::Error => "tool",
            EventKind::Meta => "system",
            _ => msg.role,
        };
        let event_uid = derive_event_uid(self.session_uid, &format!("cline:{}:{part}", msg.key));
        if !msg.is_dated {
            self.undated.insert(event_uid.clone());
        }
        self.events.push(EventRecord {
            event_uid,
            session_uid: self.session_uid.to_string(),
            seq_num: self.events.len() as i64 + 1,
            parent_event_uid: None,
            event_kind: body.kind,
            role: Some(role.to_string()),
            model: msg.model.map(str::to_string),
            occurred_at: msg.ts,
            text_body: body.text,
            tool_call: body.tool_call,
            usage: msg.usage.take(),
            files_touched: body.files,
            redaction_count: 0,
            raw_verbatim_json: raw.to_string(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
    }
}

fn exit_code(results: &[Value]) -> Option<i32> {
    let error = results.iter().find_map(|r| text_at(r, "/error"))?;
    exit_code_in(error.strip_prefix("Command exited with code ")?)
}

fn read_usage(metrics: Option<&Value>, dedup_key: String) -> Option<UsageRecord> {
    let count = |name: &str| token_count(metrics.and_then(|m| m.get(name)?.as_i64()));
    let (read, written) = (count("cacheReadTokens"), count("cacheWriteTokens"));
    let usage = UsageRecord {
        dedup_key,
        // why: Cline reports the size of the whole request here, cached part included
        input_tokens: (count("inputTokens") - read - written).max(0),
        output_tokens: count("outputTokens"),
        cache_read_tokens: read,
        cache_write_tokens: written,
        reasoning_tokens: count("reasoningTokens"),
    };
    let any = usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        + usage.reasoning_tokens
        > 0;
    any.then_some(usage)
}

fn touched_files(tool_name: &str, input: &Value) -> Vec<FileTouchRecord> {
    let touch = |path: &str, op| FileTouchRecord {
        path_rel: path.to_string(),
        op,
    };
    let one = |op| {
        text_at(input, "/path")
            .map(|p| touch(p, op))
            .into_iter()
            .collect()
    };
    match tool_name {
        "read_files" | "read_file" if input["files"].is_array() => input["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| text_at(f, "/path").or_else(|| f.as_str()))
            .map(|p| touch(p, FileOp::Read))
            .collect(),
        "write_to_file" => one(FileOp::Write),
        "replace_in_file" | "apply_diff" | "insert_content" | "search_and_replace" => {
            one(FileOp::Edit)
        }
        "editor" => {
            let edits = ["old_text", "insert_line"]
                .iter()
                .any(|k| input.get(k).is_some_and(|v| !v.is_null()));
            one(if edits { FileOp::Edit } else { FileOp::Write })
        }
        _ => {
            let mut files = Vec::new();
            extract_file_touches(tool_name, input, &mut files);
            files
        }
    }
}
