use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;
use tapekeep_schema::{
    EventKind, EventRecord, HarnessKind, SessionUpsert, ToolCallRecord, ToolStatus, UsageRecord,
    blake3_hex, derive_error_fingerprint, derive_event_uid, derive_session_uid, token_count,
};

use crate::otlp;
pub use crate::otlp::{OtlpMemory, Recall, Remembered, Unreadable};
use crate::otlp_border::Told;
use crate::parsers::{
    compact_preview, exit_code, extract_file_touches, extract_generic_usage, truncate_chars,
};
use crate::safe_fs::normalize_git_remote_url;

// why: raw text and text body can triple a line, and the server takes 10 MiB per upload
pub const MAX_LINE_BYTES: usize = 3 * 1024 * 1024;

static UNTOLD_LINES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLine {
    pub line: usize,
    pub reason: &'static str,
}

pub type HasLog = Box<dyn FnMut(HarnessKind, &str) -> bool + Send>;

pub struct JsonLines {
    namespace: String,
    allowed: Option<Vec<String>>,
    import_time: DateTime<Utc>,
    sessions: BTreeMap<String, OpenSession>,
    events: Vec<EventRecord>,
    line: usize,
    has_log: HasLog,
    from_log: HashMap<String, bool>,
    telemetry_uids: HashSet<String>,
    pub otlp: OtlpMemory,
    pub in_logs: usize,
    pub repeated: usize,
    pub not_messages: usize,
    pub notes: BTreeSet<&'static str>,
    pub skipped: Vec<SkippedLine>,
    pub held_back: usize,
    pub untimed: usize,
    border: Option<DateTime<Utc>>,
    pub older: usize,
    pub older_chats: HashSet<String>,
}

#[derive(Debug)]
struct OpenSession {
    upsert: SessionUpsert,
    last_time: Option<DateTime<Utc>>,
    seq: i64,
    has_begun: bool,
    repeats: HashMap<String, usize>,
    tool_names: HashMap<String, String>,
    left_allowed_repos: bool,
}

#[derive(Default)]
struct Part {
    kind: Option<EventKind>,
    text: String,
    tool_call: Option<ToolCallRecord>,
    files: Vec<tapekeep_schema::FileTouchRecord>,
    raw: Option<String>,
}

impl std::fmt::Debug for JsonLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonLines").finish_non_exhaustive()
    }
}

impl JsonLines {
    pub fn new(namespace: &str, allowed: Option<&[String]>) -> Self {
        Self {
            namespace: namespace.to_string(),
            allowed: allowed.map(<[String]>::to_vec),
            import_time: Utc::now(),
            sessions: BTreeMap::new(),
            events: Vec::new(),
            line: 0,
            has_log: Box::new(|_, _| false),
            from_log: HashMap::new(),
            telemetry_uids: HashSet::new(),
            otlp: OtlpMemory::default(),
            in_logs: 0,
            repeated: 0,
            not_messages: 0,
            notes: BTreeSet::new(),
            skipped: Vec::new(),
            held_back: 0,
            untimed: 0,
            border: None,
            older: 0,
            older_chats: HashSet::new(),
        }
    }

    pub fn written_since(mut self, border: Option<DateTime<Utc>>) -> Self {
        self.border = border;
        self
    }

    pub fn unless_logged(mut self, has_log: HasLog) -> Self {
        self.has_log = has_log;
        self
    }

    pub fn remembering(mut self, recall: Recall) -> Self {
        let nanos = self.border.and_then(|t| t.timestamp_nanos_opt());
        self.otlp.border = nanos.and_then(|n| u64::try_from(n).ok());
        self.otlp.start(recall);
        self
    }

    pub fn add_line(&mut self, line: &[u8]) {
        self.line += 1;
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        if line.len() > MAX_LINE_BYTES {
            return self.skip("longer than 3 MiB");
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return self.skip("not UTF-8 text");
        };
        match serde_json::from_str::<Value>(text) {
            Ok(val) => self.add_value(&val, text.trim()),
            Err(_) => self.skip("not complete JSON"),
        }
    }

    pub fn take(&mut self) -> (Vec<SessionUpsert>, Vec<EventRecord>) {
        let events = std::mem::take(&mut self.events);
        let sessions = self
            .sessions
            .values()
            .filter(|s| s.seq > 0)
            .map(|s| s.upsert.clone())
            .collect();
        for open in self.sessions.values_mut() {
            open.seq = 0;
        }
        (sessions, events)
    }

    fn skip(&mut self, reason: &'static str) {
        self.skipped.push(SkippedLine {
            line: self.line,
            reason,
        });
    }

    pub fn add_value(&mut self, val: &Value, raw: &str) {
        match val {
            Value::Array(items) => {
                for item in items {
                    self.add_value(item, &item.to_string());
                }
            }
            Value::Object(_) => match otlp::read(val, &mut self.otlp) {
                Some(telemetry) => self.add_telemetry(telemetry),
                None => self.add_message(HarnessKind::GenericJsonl, val, raw),
            },
            _ => self.skip("not a JSON object"),
        }
    }

    pub fn add_waiting(&mut self, age: Duration) {
        for group in self.otlp.take_waiting(age) {
            let telemetry = otlp::read_ended(&group, &mut self.otlp);
            self.add_telemetry(telemetry);
        }
    }

    fn add_telemetry(&mut self, telemetry: otlp::Telemetry) {
        self.not_messages += telemetry.other;
        self.notes.extend(telemetry.notes);
        for _ in 0..telemetry.unnamed {
            self.skip("telemetry without a session, conversation or trace id");
        }
        for message in telemetry.messages {
            let (harness, id) = (message.harness, message.session_id);
            match message.told {
                Told::New => {}
                Told::Repeated => {
                    self.repeated += 1;
                    continue;
                }
                Told::Older => {
                    self.older += 1;
                    let uid = derive_session_uid(&self.namespace, harness, &id);
                    self.older_chats.insert(uid);
                    continue;
                }
            }
            let from_log = &mut self.from_log;
            if harness != HarnessKind::Otlp
                && *from_log
                    .entry(id)
                    .or_insert_with_key(|id| (self.has_log)(harness, id))
            {
                self.in_logs += 1;
                continue;
            }
            let raw = message.fields.to_string();
            if raw.len() > MAX_LINE_BYTES {
                self.skip("longer than 3 MiB");
            } else {
                self.add_message(harness, &message.fields, &raw);
            }
        }
    }

    fn add_message(&mut self, harness: HarnessKind, line: &Value, raw: &str) {
        let fields = &Fields::of(line);
        if harness == HarnessKind::GenericJsonl && !fields.has_message() {
            return self.skip(NO_MESSAGE);
        }
        let external_id = fields
            .text(&["session_id", "sessionId"])
            .unwrap_or_else(|| "generic-default".into());
        let session_uid = derive_session_uid(&self.namespace, harness, &external_id);
        let time = fields.first(TIME_KEYS).and_then(read_time);
        self.untimed += usize::from(time.is_none());
        let open = self.sessions.entry(session_uid.clone()).or_insert_with(|| {
            OpenSession::new(empty_session(harness, &session_uid, &external_id))
        });
        let is_untimed = time.is_none();
        let time = time.or(open.last_time).unwrap_or(self.import_time);

        let repo = fields
            .text(&["repo_slug", "repo"])
            .map(|r| normalize_git_remote_url(&r).unwrap_or(r));
        if let Some(allowed) = &self.allowed {
            open.left_allowed_repos |= repo.as_ref().is_some_and(|r| !allowed.contains(r));
            let known = repo.is_some() || open.upsert.repo_slug.is_some();
            if open.left_allowed_repos || !known {
                self.held_back += 1;
                return;
            }
        }
        if open.upsert.repo_slug.is_none() {
            open.upsert.repo_slug = repo;
        }
        open.last_time = Some(time);
        let role = fields.role();
        let mut parts = message_parts(fields, role, &mut open.tool_names);
        if self.border.is_some_and(|border| time < border) {
            self.older += 1;
            self.older_chats.insert(session_uid);
            return;
        }
        open.upsert.started_at = match open.has_begun {
            true => open.upsert.started_at.min(time),
            false => time,
        };
        open.has_begun = true;

        let model = fields.text(&["model"]);
        if model.is_some() {
            open.upsert.primary_model.clone_from(&model);
        }
        if let Some(branch) = fields.text(&["git_branch"]) {
            open.upsert.git_branch = Some(branch);
        }
        if open.upsert.title.is_none() {
            open.upsert.title = fields.text(&["title"]);
        }
        let id = fields.text(&["id", "message_id", "uuid"]);
        let key = match id {
            Some(id) if harness != HarnessKind::GenericJsonl => format!("gen-id:{id}"),
            // why: without a time or an id nobody can tell a repeated line from a new one
            None if is_untimed => untold_line(),
            _ => {
                let hash = blake3_hex(line.to_string().as_bytes())[..24].to_string();
                let nth = open.repeats.entry(hash.clone()).or_default();
                *nth += 1;
                format!("gen:{hash}:{nth}")
            }
        };
        let mut usage = fields.first(&["usage"]).and_then(|u| {
            // why: Anthropic's format repeats the usage on every line of one message
            let message_id = fields.message.and_then(|m| m.get("id")?.as_str());
            let used_by = message_id.map_or_else(|| key.clone(), |id| format!("usage:{id}:{u}"));
            read_usage(u, &derive_event_uid(&session_uid, &used_by))
        });
        if parts.is_empty() {
            parts.push(Part {
                kind: usage.is_some().then_some(EventKind::Usage),
                ..Part::default()
            });
        }
        for (n, part) in parts.into_iter().enumerate() {
            let event_uid = derive_event_uid(&session_uid, &format!("{key}:{n}"));
            // why: telemetry repeats earlier messages, and agents repeat what their model calls say
            if harness != HarnessKind::GenericJsonl
                && !self.telemetry_uids.insert(event_uid.clone())
            {
                self.repeated += 1;
                continue;
            }
            open.seq += 1;
            let kind = part.kind.unwrap_or(EventKind::Meta);
            let role = match kind {
                EventKind::ToolResult | EventKind::Error => Some("tool"),
                _ => role,
            };
            self.events.push(EventRecord {
                event_uid,
                session_uid: session_uid.clone(),
                seq_num: open.seq,
                parent_event_uid: None,
                event_kind: kind,
                role: role.map(str::to_string),
                model: model.clone(),
                occurred_at: time,
                text_body: part.text,
                tool_call: part.tool_call,
                usage: usage.take(),
                files_touched: part.files,
                redaction_count: 0,
                // why: only the first event carries the whole line, or ten calls would upload it ten times
                raw_verbatim_json: match part.raw {
                    Some(own) if n > 0 => own,
                    _ if n > 0 => "{}".into(),
                    _ => raw.to_string(),
                },
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            });
        }
    }
}

impl OpenSession {
    fn new(upsert: SessionUpsert) -> Self {
        Self {
            upsert,
            last_time: None,
            seq: 0,
            has_begun: false,
            repeats: HashMap::new(),
            tool_names: HashMap::new(),
            left_allowed_repos: false,
        }
    }
}

fn untold_line() -> String {
    let nth = UNTOLD_LINES.fetch_add(1, Ordering::Relaxed);
    let now = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    format!("gen-untold:{now}:{}:{nth}", std::process::id())
}

fn empty_session(harness: HarnessKind, session_uid: &str, external_id: &str) -> SessionUpsert {
    SessionUpsert {
        session_uid: session_uid.to_string(),
        harness,
        external_session_id: external_id.to_string(),
        parent_session_uid: None,
        parent_link: None,
        parent_call_id: None,
        title: None,
        repo_slug: None,
        git_branch: None,
        cwd_hash: None,
        primary_model: None,
        visibility: None,
        title_from_tool: false,
        started_at: DateTime::UNIX_EPOCH,
    }
}

struct Fields<'a> {
    line: &'a Value,
    message: Option<&'a Value>,
}

impl<'a> Fields<'a> {
    fn of(line: &'a Value) -> Self {
        Self {
            line,
            message: line.get("message").filter(|m| m.is_object()),
        }
    }

    fn first(&self, keys: &[&str]) -> Option<&'a Value> {
        [Some(self.line), self.message]
            .into_iter()
            .flatten()
            .flat_map(|v| keys.iter().filter_map(|k| v.get(k)))
            .find(|v| !v.is_null())
    }

    fn text(&self, keys: &[&str]) -> Option<String> {
        match self.first(keys)? {
            Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }

    fn has_message(&self) -> bool {
        let is_plain_message = self.line.get("message").is_some_and(|m| !m.is_null());
        self.first(MESSAGE_KEYS).is_some() || (self.message.is_none() && is_plain_message)
    }

    fn role(&self) -> Option<&'static str> {
        let named = self.text(&["role"]).or_else(|| self.text(&["type"]));
        match named.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("user" | "human") => Some("user"),
            Some("assistant" | "ai" | "model") => Some("assistant"),
            Some("tool" | "function" | "tool_result") => Some("tool"),
            Some("system" | "developer") => Some("system"),
            _ if self.first(CALL_ID_KEYS).is_some() => Some("tool"),
            _ if self.first(&["tool_calls"]).is_some() => Some("assistant"),
            _ => None,
        }
    }
}

const TIME_KEYS: &[&str] = &[
    "timestamp",
    "ts",
    "time",
    "created_at",
    "createdAt",
    "created",
];
// why: a line with only a title or a type still says something about its session
const MESSAGE_KEYS: &[&str] = &[
    "role",
    "type",
    "content",
    "text",
    "reasoning_content",
    "reasoning",
    "thinking",
    "tool_calls",
    "tool_call_id",
    "tool_use_id",
    "usage",
    "title",
];
const NO_MESSAGE: &str = "no message fields such as `role`, `content`, `tool_calls` or `usage`";
const CALL_ID_KEYS: &[&str] = &["tool_call_id", "tool_use_id"];

fn read_time(val: &Value) -> Option<DateTime<Utc>> {
    if let Some(n) = val.as_f64() {
        return epoch_time(n);
    }
    let text = val.as_str()?.trim();
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(time.with_timezone(&Utc));
    }
    // why: a time without a zone is read as UTC, so every machine imports the same moment
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        .map(|t| t.and_utc())
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f%#z"]
                .iter()
                .find_map(|f| DateTime::parse_from_str(text, f).ok())
                .map(|t| t.with_timezone(&Utc))
        })
        .or_else(|| epoch_time(text.parse().ok()?))
}

fn epoch_time(n: f64) -> Option<DateTime<Utc>> {
    let millis = match n.abs() {
        a if a < 1e11 => n * 1e3,
        a if a < 1e14 => n,
        a if a < 1e17 => n / 1e3,
        _ => n / 1e6,
    };
    let whole: i64 = format!("{millis:.0}").parse().ok()?;
    Utc.timestamp_millis_opt(whole).single().filter(|_| n > 0.0)
}

fn message_parts(
    fields: &Fields<'_>,
    role: Option<&str>,
    tool_names: &mut HashMap<String, String>,
) -> Vec<Part> {
    let mut parts = Vec::new();
    if let Some(thought) = fields.text(&["reasoning_content", "reasoning", "thinking"]) {
        parts.push(Part::text(EventKind::Thinking, thought));
    }
    let content = fields
        .first(&["content", "text"])
        .or_else(|| fields.line.get("message").filter(|m| !m.is_object()));
    if role == Some("tool") {
        parts.push(tool_result(fields.line, fields, content, tool_names));
        return parts;
    }
    let kind = match role {
        Some("user") => EventKind::UserMsg,
        Some("assistant") => EventKind::AssistantMsg,
        _ => EventKind::Meta,
    };
    match content {
        Some(Value::Array(blocks)) => {
            for block in blocks {
                parts.extend(block_part(block, kind, tool_names));
            }
        }
        Some(other) => parts.push(Part::text(kind, plain_text(other))),
        None => {}
    }
    let calls = fields.first(&["tool_calls"]).and_then(Value::as_array);
    parts.extend(
        calls
            .into_iter()
            .flatten()
            .map(|c| tool_call(c, tool_names)),
    );
    parts.retain(|p| !p.text.is_empty() || p.tool_call.is_some());
    parts
}

fn block_part(
    block: &Value,
    kind: EventKind,
    tool_names: &mut HashMap<String, String>,
) -> Option<Part> {
    let mut part = match block.get("type").and_then(Value::as_str) {
        Some("tool_use" | "tool_call") => tool_call(block, tool_names),
        Some("tool_result") => {
            let fields = Fields {
                line: block,
                message: None,
            };
            tool_result(block, &fields, block.get("content"), tool_names)
        }
        Some("thinking" | "reasoning") => {
            let thought = ["thinking", "text"].iter().find_map(|k| block.get(k))?;
            Part::text(EventKind::Thinking, plain_text(thought))
        }
        _ => Part::text(kind, plain_text(block)),
    };
    part.raw = Some(block.to_string());
    Some(part)
}

impl Part {
    fn text(kind: EventKind, text: String) -> Self {
        Self {
            kind: Some(kind),
            text,
            ..Self::default()
        }
    }
}

fn tool_call(call: &Value, tool_names: &mut HashMap<String, String>) -> Part {
    let inner = call.get("function").unwrap_or(call);
    let name = inner
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let call_id = call.get("id").and_then(Value::as_str).map(str::to_string);
    if let Some(id) = &call_id {
        tool_names.insert(id.clone(), name.clone());
    }
    let input = ["arguments", "input", "args"]
        .iter()
        .find_map(|k| inner.get(k))
        .cloned()
        .unwrap_or(Value::Null);
    let input = match input.as_str().map(serde_json::from_str::<Value>) {
        Some(Ok(parsed)) => parsed,
        _ => input,
    };
    let mut files = Vec::new();
    extract_file_touches(&name, &input, &mut files);
    Part {
        kind: Some(EventKind::ToolCall),
        text: format!("{name}({})", compact_preview(&input, 1024)),
        tool_call: Some(ToolCallRecord {
            started_session_uid: None,
            call_id,
            tool_name: name,
            status: ToolStatus::Unknown,
            exit_code: None,
            duration_ms: None,
            error_fingerprint: None,
            error_summary: None,
        }),
        files,
        raw: Some(call.to_string()),
    }
}

fn tool_result(
    result: &Value,
    fields: &Fields<'_>,
    content: Option<&Value>,
    tool_names: &HashMap<String, String>,
) -> Part {
    let call_id = fields.text(CALL_ID_KEYS);
    let tool_name = fields
        .text(&["name", "tool_name"])
        .or_else(|| tool_names.get(call_id.as_ref()?).cloned())
        .unwrap_or_else(|| "unknown".into());
    let exit_code = fields.first(&["exit_code"]).and_then(exit_code);
    let error = fields.text(&["error"]);
    let failed = fields.first(&["is_error"]).and_then(Value::as_bool) == Some(true)
        || exit_code.is_some_and(|c| c != 0)
        || error.is_some();
    let mut text = content.map(plain_text).unwrap_or_default();
    if text.is_empty() {
        text = error.unwrap_or_else(|| "(no output)".into());
    }
    Part {
        kind: Some(if failed {
            EventKind::Error
        } else {
            EventKind::ToolResult
        }),
        tool_call: Some(ToolCallRecord {
            started_session_uid: None,
            call_id,
            status: if failed {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            },
            exit_code,
            duration_ms: fields.first(&["duration_ms"]).and_then(Value::as_i64),
            error_fingerprint: failed.then(|| derive_error_fingerprint(&tool_name, &text)),
            error_summary: failed.then(|| truncate_chars(&text, 512)),
            tool_name,
        }),
        text,
        files: Vec::new(),
        raw: Some(result.to_string()),
    }
}

fn plain_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Array(items) => items
            .iter()
            .map(plain_text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) => match (val.get("text"), val.get("type")) {
            (Some(Value::String(text)), _) => text.clone(),
            (_, Some(Value::String(kind)))
                if ["image", "audio", "file"].iter().any(|m| kind.contains(m)) =>
            {
                format!("[{kind}]")
            }
            _ => val.to_string(),
        },
        other => other.to_string(),
    }
}

fn read_usage(usage: &Value, dedup_key: &str) -> Option<UsageRecord> {
    let mut out = extract_generic_usage(usage, dedup_key)?;
    let inside = |keys: [&str; 2], field: &str| {
        token_count(keys.iter().find_map(|k| usage.get(k)?.get(field)?.as_i64()))
    };
    // why: OpenAI counts cached tokens inside the prompt; we store them apart
    let cached = inside(
        ["prompt_tokens_details", "input_tokens_details"],
        "cached_tokens",
    )
    .min(out.input_tokens);
    out.input_tokens -= cached;
    out.cache_read_tokens += cached;
    if out.reasoning_tokens == 0 {
        out.reasoning_tokens = inside(
            ["completion_tokens_details", "output_tokens_details"],
            "reasoning_tokens",
        );
    }
    Some(out)
}
