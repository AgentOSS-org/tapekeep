use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tapekeep_schema::{HarnessKind, blake3_hex, token_count};

use crate::otlp_border::{Border, History, Told, as_history, bursts_without_span};
use crate::otlp_bursts::{Call, Waiting};
use crate::otlp_places::{Answer, Kind, Places, Said, Teller};
pub use crate::otlp_places::{Recall, Remembered, Unreadable};
use crate::parsers::codex_exit_code;

type Fields = Map<String, Value>;

pub(crate) const MAX_REMEMBERED: usize = 100_000;
// why: a whole history is written at one moment, while a real reply takes longer than this
const ONE_MOMENT_NANOS: u64 = 100_000_000;
pub(crate) const LONGEST_PAUSE_NANOS: u64 = 2_000_000_000;
// why: the usual senders put at most this many records into one request
const FULL_REQUEST: usize = 512;
const REPO: &str = "vcs.repository.url.full";
const CLAUDE_PROMPT_HIDDEN: &str =
    "(Claude Code did not send this prompt: set OTEL_LOG_USER_PROMPTS=1)";
const CLAUDE_REPLY_HIDDEN: &str =
    "(Claude Code did not send this reply: set OTEL_LOG_ASSISTANT_RESPONSES=1)";
const CODEX_PROMPT_HIDDEN: &str =
    "(Codex did not send this prompt: set log_user_prompt = true under [otel])";
const GEMINI_PROMPT_HIDDEN: &str =
    "(Gemini CLI did not send this prompt: set telemetry.logPrompts to true)";
const CLAUDE_TRACES: &str = "Claude Code's traces repeat its logs and are not stored: send its logs (OTEL_LOGS_EXPORTER=otlp)";
const CODEX_TRACES: &str =
    "Codex's traces repeat its logs and are not stored: send its logs (otel.exporter)";
const GEMINI_TRACES: &str = "Gemini CLI's traces repeat its logs and are not stored";
const MODEL_CALLS: &[&str] = &[
    "chat",
    "text_completion",
    "generate_content",
    "fetch_response",
    "realtime_inference",
];

#[derive(Debug, Default)]
pub struct OtlpMemory {
    conversations: HashMap<String, String>,
    places: Places,
    pub waiting: Waiting,
    // why: a slow reply and a cut history go on in a later request
    calls: Calls,
    before: HashMap<Call, Option<String>>,
    // why: what was written before somebody joined a team never goes there
    pub border: Option<u64>,
    older_calls: HashSet<Call>,
}

#[derive(Default)]
pub(crate) struct Telemetry {
    pub messages: Vec<Message>,
    pub other: usize,
    pub unnamed: usize,
    pub notes: BTreeSet<&'static str>,
    event_counts: Counts,
    lined_up: LinedUp,
    histories: HashMap<usize, History>,
    before: HashMap<Call, Option<String>>,
    history: HashSet<usize>,
    told: HashMap<usize, Vec<Told>>,
    going_on: HashSet<Call>,
    asked_at: HashMap<String, u64>,
}

pub(crate) struct Message {
    pub harness: HarnessKind,
    pub session_id: String,
    pub order: u64,
    pub told: Told,
    pub fields: Value,
}

type Counts = HashMap<(String, bool), usize>;
type Calls = HashMap<String, usize>;
type LinedUp = HashMap<String, Vec<usize>>;

pub(crate) struct Record<'a> {
    pub nth: usize,
    attrs: Fields,
    resource: &'a Fields,
    sender: HarnessKind,
    pub trace: String,
    span: String,
    parent: String,
    pub start: u64,
    end: u64,
    pub name: String,
    body: Value,
    calls_out: bool,
    is_event: bool,
    failure: Option<String>,
}

pub(crate) struct Part {
    pub key: String,
    pub content: Option<String>,
    pub answers: Option<String>,
    pub fields: Value,
}

pub(crate) fn read(doc: &Value, memory: &mut OtlpMemory) -> Option<Telemetry> {
    let logs = doc.get("resourceLogs").and_then(Value::as_array);
    let spans = doc.get("resourceSpans").and_then(Value::as_array);
    if logs.is_none() && spans.is_none() {
        return None;
    }
    let mut out = Telemetry::default();
    let mut joined = None;
    if !memory.waiting.is_empty() {
        let mut doc = doc.clone();
        out.going_on = memory.waiting.join(&mut doc);
        joined = Some(doc);
    }
    let joined = joined.as_ref().and_then(|d| d["resourceLogs"].as_array());
    for group in joined.or(logs).into_iter().flatten() {
        out.logs(group, memory, true);
    }
    for group in spans.into_iter().flatten() {
        let resource = attributes(group.get("resource"));
        let records = scoped(group, "scopeSpans", "spans")
            .flat_map(|(scope, s)| Record::span(scope, s, &resource));
        let records = numbered(records);
        memory.learn_conversations(&records);
        out.find_history(&records, memory, false);
        for record in &records {
            let note = match record.sender {
                HarnessKind::ClaudeCode => CLAUDE_TRACES,
                HarnessKind::Codex => CODEX_TRACES,
                HarnessKind::GeminiCli => GEMINI_TRACES,
                _ => {
                    out.genai(record, memory);
                    continue;
                }
            };
            out.notes.insert(note);
            out.other += 1;
        }
    }
    out.messages.sort_by_key(|m| m.order);
    Some(out)
}

pub(crate) fn read_ended(group: &Value, memory: &mut OtlpMemory) -> Telemetry {
    let mut out = Telemetry::default();
    out.logs(group, memory, false);
    out
}

// why: the messages before a call are written at one moment, and its reply comes later
fn at_one_moment<'r, 'a>(events: &'r [&'a Record<'a>], goes_on: bool) -> &'r [&'a Record<'a>] {
    let end = events.iter().position(|r| r.name == "gen_ai.choice");
    let events = &events[..end.unwrap_or(events.len())];
    let replies = events
        .iter()
        .filter(|r| r.name == "gen_ai.assistant.message");
    let replies: Vec<_> = replies.map(|r| r.start).collect();
    let mut replies = replies.windows(2).map(|pair| pair[0].abs_diff(pair[1]));
    // why: no model answers twice at one moment, so this is a history, and its sender may pause
    let longest = match goes_on || replies.any(|gap| gap <= ONE_MOMENT_NANOS) {
        true => LONGEST_PAUSE_NANOS,
        false => ONE_MOMENT_NANOS,
    };
    let mut gaps = events
        .windows(2)
        .map(|pair| pair[0].start.abs_diff(pair[1].start));
    let end = gaps.position(|gap| gap > longest);
    &events[..end.map_or(events.len(), |n| n + 1)]
}

fn numbered<'a>(records: impl Iterator<Item = Record<'a>>) -> Vec<Record<'a>> {
    let records = records.enumerate();
    records.map(|(nth, r)| Record { nth, ..r }).collect()
}

impl OtlpMemory {
    pub fn start(&mut self, recall: Recall) {
        self.places.start(recall);
    }

    pub fn take_changes(&mut self) -> Vec<Remembered> {
        self.places.take_changes()
    }

    pub fn take_unreadable(&mut self) -> Vec<Unreadable> {
        std::mem::take(&mut self.places.unreadable)
    }

    pub fn cannot_recall(&self) -> bool {
        self.places.cannot_recall
    }

    pub fn is_waiting(&self, age: Duration) -> bool {
        self.waiting.has_older(age)
    }

    pub fn take_waiting(&mut self, age: Duration) -> Vec<Value> {
        self.waiting.take_older(age)
    }

    fn session_of(&self, record: &Record<'_>) -> Option<String> {
        record
            .conversation()
            .or_else(|| self.conversations.get(&record.trace).cloned())
            .or_else(|| Some(record.trace.clone()).filter(|t| !t.is_empty()))
    }

    fn knows(&mut self, session: &str, record: &Record<'_>) -> bool {
        let by = record.teller(Kind::Event);
        record.parts(&event_message(record)).iter().all(|part| {
            let key = match &part.answers {
                Some(id) => {
                    let own = self.calls.get(&by.call(session, id)).copied();
                    match own.or_else(|| self.places.call_before(session, id, &by)) {
                        Some(place) => format!("{}@{place}", part.key),
                        None => return false,
                    }
                }
                None => part.key.clone(),
            };
            self.places.has(session, &key, part.content.as_deref())
        })
    }

    fn learn_conversations(&mut self, records: &[Record<'_>]) {
        if self.conversations.len() > MAX_REMEMBERED {
            self.conversations.clear();
        }
        if self
            .calls
            .len()
            .max(self.before.len())
            .max(self.older_calls.len())
            > MAX_REMEMBERED
        {
            self.calls.clear();
            self.before.clear();
            self.older_calls.clear();
        }
        for record in records.iter().filter(|r| !r.trace.is_empty()) {
            if let Some(id) = record.conversation() {
                self.conversations.insert(record.trace.clone(), id);
            }
        }
    }
}

impl<'a> Record<'a> {
    fn new(scope: &str, item: &Value, resource: &'a Fields) -> Self {
        let service = resource.get("service.name").and_then(Value::as_str);
        let service = service.unwrap_or_default();
        let sender = if scope.starts_with("com.anthropic.claude_code") {
            HarnessKind::ClaudeCode
        } else if scope.starts_with("codex") || service.starts_with("codex") {
            HarnessKind::Codex
        } else if scope == "gemini-cli" || service == "gemini-cli" {
            HarnessKind::GeminiCli
        } else {
            HarnessKind::Otlp
        };
        Self {
            nth: 0,
            attrs: attributes(Some(item)),
            resource,
            sender,
            trace: string(item, "traceId"),
            span: string(item, "spanId"),
            parent: string(item, "parentSpanId"),
            start: 0,
            end: 0,
            name: string(item, "name"),
            body: item.get("body").map_or(Value::Null, plain),
            calls_out: item.get("kind").is_some_and(is_client),
            is_event: true,
            failure: None,
        }
    }

    fn log(scope: &str, item: &Value, resource: &'a Fields) -> Self {
        let mut record = Self::new(scope, item, resource);
        record.name = record
            .text("event.name")
            .unwrap_or_else(|| string(item, "eventName"));
        let time = [
            nanos(item, "timeUnixNano"),
            nanos(item, "observedTimeUnixNano"),
        ];
        record.start = time.into_iter().find(|t| *t > 0).unwrap_or(0);
        record.end = record.start;
        record
    }

    fn span(scope: &str, item: &Value, resource: &'a Fields) -> Vec<Self> {
        let mut record = Self::new(scope, item, resource);
        record.is_event = false;
        record.start = nanos(item, "startTimeUnixNano");
        record.end = nanos(item, "endTimeUnixNano").max(record.start);
        let status = item.get("status");
        let code = status.and_then(|s| s.get("code"));
        let failed = code.is_some_and(|c| *c == 2 || *c == "STATUS_CODE_ERROR");
        let kind = record.text("error.type");
        if failed || kind.is_some() {
            let message = status.map(|s| string(s, "message"));
            let message = message.filter(|m| !m.is_empty());
            record.failure = Some(message.or(kind).unwrap_or_else(|| "failed".into()));
        }
        let events = item.get("events").and_then(Value::as_array);
        let mut events: Vec<_> = events
            .into_iter()
            .flatten()
            .filter(|e| string(e, "name").starts_with("gen_ai."))
            .map(|e| {
                let mut event = Self::new(scope, e, resource);
                event.start = nanos(e, "timeUnixNano");
                event.end = event.start;
                event.trace.clone_from(&record.trace);
                event.span.clone_from(&record.span);
                event.parent.clone_from(&record.parent);
                for key in ["gen_ai.conversation.id", "session.id", REPO] {
                    if let Some(value) = record.attrs.get(key) {
                        event.attrs.insert(key.into(), value.clone());
                    }
                }
                event
            })
            .collect();
        events.push(record);
        events
    }

    fn get(&self, key: &str) -> Option<&Value> {
        let found = self.attrs.get(key).or_else(|| self.resource.get(key));
        found.filter(|v| !v.is_null())
    }

    fn text(&self, key: &str) -> Option<String> {
        match self.get(key)? {
            Value::String(s) if s.is_empty() => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    }

    fn number(&self, keys: &[&str]) -> i64 {
        let found = keys.iter().find_map(|k| match self.get(k)? {
            Value::String(s) => s.parse().ok(),
            other => other.as_i64(),
        });
        found.unwrap_or(0).max(0)
    }

    fn structured(&self, key: &str) -> Option<Value> {
        let value = self.get(key)?;
        let parsed = value.as_str().and_then(|s| serde_json::from_str(s).ok());
        Some(parsed.unwrap_or_else(|| value.clone()))
    }

    pub fn conversation(&self) -> Option<String> {
        self.text("gen_ai.conversation.id")
            .or_else(|| self.text("session.id"))
    }

    fn is_message_event(&self) -> bool {
        self.name == "gen_ai.choice"
            || (self.name.starts_with("gen_ai.") && self.name.ends_with(".message"))
    }

    fn key(&self) -> String {
        let all = json!([self.name, self.start, self.attrs, self.body]).to_string();
        blake3_hex(all.as_bytes())[..24].to_string()
    }

    fn teller(&self, kind: Kind) -> Teller {
        let span = match self.span.as_str() {
            "" => format!("#{}", self.key()),
            span => span.to_string(),
        };
        Teller {
            trace: self.trace.clone(),
            span,
            parent: self.parent.clone(),
            kind,
            start: self.start,
            end: self.end,
        }
    }

    fn message(&self, session_id: &str, nanos: u64, id: &str, own: Value) -> Message {
        let mut fields = json!({
            "session_id": session_id,
            "timestamp": self.timestamp(nanos),
            "id": id,
            "repo_slug": self.text(REPO),
            "git_branch": self.text("vcs.ref.head.name"),
            "model": self.text("gen_ai.response.model")
                .or_else(|| self.text("gen_ai.request.model"))
                .or_else(|| self.text("model")),
        });
        if let (Some(fields), Value::Object(own)) = (fields.as_object_mut(), own) {
            fields.retain(|_, v| !v.is_null());
            fields.extend(own);
        }
        Message {
            harness: self.sender,
            session_id: session_id.to_string(),
            order: nanos,
            told: Told::New,
            fields,
        }
    }

    fn timestamp(&self, nanos: u64) -> Value {
        if nanos > 0 {
            return nanos.to_string().into();
        }
        self.get("event.timestamp").cloned().unwrap_or(Value::Null)
    }

    pub fn parts(&self, message: &Value) -> Vec<Part> {
        let role = message["role"].as_str().unwrap_or("user").to_string();
        let blocks = match message.get("parts").or_else(|| message.get("content")) {
            Some(Value::Array(parts)) => parts.clone(),
            Some(Value::Null) | None => Vec::new(),
            Some(text) => vec![json!({ "type": "text", "content": text })],
        };
        let calls = message.get("tool_calls").and_then(Value::as_array);
        let calls = calls.into_iter().flatten().map(|call| {
            let inner = call.get("function").unwrap_or(call);
            json!({
                "type": "tool_call",
                "id": call["id"],
                "name": inner["name"],
                "arguments": inner["arguments"],
            })
        });
        let blocks = blocks.into_iter().chain(calls);
        blocks
            .filter_map(|block| self.part(&role, message, &block))
            .collect()
    }

    fn part(&self, role: &str, message: &Value, block: &Value) -> Option<Part> {
        let kind = block["type"].as_str().unwrap_or("text");
        let own_id = |keys: [&str; 3]| {
            let found = keys.iter().find_map(|k| block[k].as_str());
            found.or_else(|| message["tool_call_id"].as_str())
        };
        let content = ["content", "text"].iter().find_map(|k| block.get(k));
        let part = match kind {
            "tool_call" | "tool_use" | "server_tool_call" => {
                let id = own_id(["id", "tool_call_id", "call_id"]);
                let input = ["arguments", "input", "server_tool_call"];
                let input = input.iter().find_map(|k| block.get(k));
                let sent = input.filter(|i| !i.is_null()).cloned();
                let input = sent.clone().unwrap_or_else(|| json!({}));
                let call = json!({ "id": id, "name": block["name"], "input": input });
                let fields = json!({ "role": "assistant", "tool_calls": [call] });
                Part::named("call", id.map(str::to_string), sent.as_ref(), fields)
            }
            "tool_call_response" | "tool_result" | "server_tool_call_response" => {
                let id = own_id(["id", "tool_call_id", "tool_use_id"]);
                let keys = ["response", "result", "content", "server_tool_call_response"];
                let text = keys.iter().find_map(|k| block.get(k));
                let fields = json!({ "role": "tool", "tool_call_id": id, "content": text });
                Part::named("result", id.map(str::to_string), text, fields)
            }
            "reasoning" | "thinking" => {
                let text = content.or_else(|| block.get("thinking"))?;
                Part::text(json!({ "role": "assistant", "reasoning": text }))
            }
            "text" if role == "tool" => {
                let id = message["tool_call_id"].as_str();
                let id = id.or_else(|| message["id"].as_str());
                let id = id.map(str::to_string);
                let id = id.or_else(|| self.text("gen_ai.tool.call.id"));
                let fields = json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "name": self.text("gen_ai.tool.name"),
                    "content": content?,
                    "error": self.text("error.type"),
                });
                Part::named("result", id, content, fields)
            }
            "text" => {
                let text = content.filter(|t| t.as_str().is_none_or(|t| !t.trim().is_empty()))?;
                Part::text(json!({ "role": role, "content": text }))
            }
            other => {
                let label = block["modality"].as_str().unwrap_or(other);
                let content = content.filter(|_| label == other);
                let text = content.map_or_else(|| format!("[{label}]"), Value::to_string);
                Part::text(json!({ "role": role, "content": text }))
            }
        };
        Some(part)
    }

    // why: a history is lined up with the calls that the session already has
    fn line_up_calls<'m>(
        &self,
        messages: impl Iterator<Item = (&'m Value, bool)>,
        session: &str,
        by: &Teller,
        places: &mut Places,
        lined_up: &mut LinedUp,
    ) {
        let mut calls: Vec<(Part, Vec<Answer>)> = Vec::new();
        let mut open = HashMap::new();
        let mut before = None;
        for (message, is_new) in messages {
            let parts = self.parts(message);
            let after = before.replace(fingerprint(&parts));
            for part in parts {
                if let Some(id) = part.key.strip_prefix("call:").filter(|_| !is_new) {
                    let same = |(p, _): &(Part, _)| p.key == part.key && p.content == part.content;
                    let id = id.to_string();
                    let call = calls.iter().position(same).unwrap_or_else(|| {
                        calls.push((part, Vec::new()));
                        calls.len() - 1
                    });
                    calls[call].1.push(Answer {
                        after: after.clone(),
                        content: None,
                        is_new: false,
                    });
                    open.insert(id, (call, calls[call].1.len() - 1));
                } else if let Some((call, nth)) = part.answers.as_ref().and_then(|a| open.remove(a))
                {
                    let answer = &mut calls[call].1[nth];
                    (answer.content, answer.is_new) = (part.content, is_new);
                }
            }
        }
        for (part, answers) in calls {
            let said = Said {
                session,
                key: &part.key,
                content: part.content.as_deref(),
                nth: 1,
                after: None,
            };
            let found = places.line_up(&said, &answers, by);
            lined_up.insert(self.said_in(&part), found);
        }
    }

    fn said_in(&self, part: &Part) -> String {
        let content = part.content.as_deref().unwrap_or_default();
        format!("{} {} {} {content}", self.trace, self.span, part.key)
    }
}

impl Telemetry {
    fn logs(&mut self, group: &Value, memory: &mut OtlpMemory, may_wait: bool) {
        let resource = attributes(group.get("resource"));
        let records = scoped(group, "scopeLogs", "logRecords");
        let records = records.map(|(scope, r)| Record::log(scope, r, &resource));
        let records = numbered(records);
        memory.learn_conversations(&records);
        let ends = self.find_history(&records, memory, may_wait);
        let is_end = |r: &&Record<'_>| ends.iter().any(|(_, nths)| nths.contains(&r.nth));
        for record in records.iter().filter(|r| !is_end(r)) {
            self.log(record, memory);
        }
        // why: the messages before a cut can come first in the same request, so this looks last
        for (call, nths) in ends {
            let session = records.get(nths[0]).and_then(|r| memory.session_of(r));
            let session = session.unwrap_or_default();
            let end = nths.iter().filter_map(|nth| records.get(*nth));
            // why: with a border, the end of a cut history must not go out before it is known to be new
            if memory.border.is_some() || end.clone().all(|r| memory.knows(&session, r)) {
                memory.waiting.hold(call, group, &nths);
            } else {
                end.for_each(|r| self.log(r, memory));
            }
        }
    }

    fn log(&mut self, record: &Record<'_>, memory: &mut OtlpMemory) {
        match record.sender {
            HarnessKind::ClaudeCode => self.claude(record),
            HarnessKind::Codex => self.codex(record),
            HarnessKind::GeminiCli => self.gemini(record),
            _ => self.genai(record, memory),
        }
    }

    fn find_history(
        &mut self,
        records: &[Record<'_>],
        memory: &mut OtlpMemory,
        may_wait: bool,
    ) -> Vec<(Call, Vec<usize>)> {
        self.history.clear();
        self.told.clear();
        self.histories.clear();
        if memory.border.is_some() {
            let alone = records.iter();
            let alone = alone.filter(|r| r.is_message_event() && r.span.is_empty());
            for burst in bursts_without_span(alone) {
                let before_last = &burst[..burst.len() - 1];
                let is_reply = |r: &&Record<'_>| r.name == "gen_ai.assistant.message";
                let old = before_last.iter().rposition(is_reply).map_or(0, |n| n + 1);
                self.histories.insert(burst[0].nth, as_history(&burst, old));
            }
        }
        let mut ends = Vec::new();
        let mut calls: HashMap<_, Vec<_>> = HashMap::new();
        for r in records.iter().filter(|r| r.is_message_event()) {
            if !r.span.is_empty() {
                calls.entry(call_of(r)).or_default().push(r);
            }
        }
        for (call, all) in calls {
            let Some(session) = all.first().and_then(|r| memory.session_of(r)) else {
                continue;
            };
            let goes_on = self.going_on.contains(&call);
            let events = at_one_moment(&all, goes_on);
            let Some((end, before_end)) = events.split_last() else {
                continue;
            };
            // why: a call never starts with a reply at the end, so that one is new
            let is_reply = |r: &&Record<'_>| r.name == "gen_ai.assistant.message";
            let mut old = before_end.iter().rposition(is_reply).map_or(0, |n| n + 1);
            if let Some((time, key)) = memory.places.end_of_history(&session, &call) {
                let is_old = |r: &&Record<'_>| r.start < time || r.key() == key;
                old = old.max(events.iter().rposition(is_old).map_or(0, |n| n + 1));
            }
            let (history, new) = events.split_at(old);
            if let (true, Some(last)) = (goes_on, history.last()) {
                let end = (last.start, last.key());
                memory
                    .places
                    .set_end_of_history(&session, &call, (end.0, &end.1));
            }
            let fills_request = records.len() >= FULL_REQUEST && end.nth + 1 == records.len();
            let can_be_cut =
                goes_on || !history.is_empty() || fills_request || memory.border.is_some();
            if may_wait && can_be_cut && events.len() == all.len() && !new.is_empty() {
                ends.push((call, new.iter().map(|r| r.nth).collect()));
            }
            self.history.extend(history.iter().map(|r| r.nth));
            if !history.is_empty() || memory.border.is_some() {
                self.histories
                    .insert(events[0].nth, as_history(events, old));
            }
        }
        ends
    }

    fn push(&mut self, record: &Record<'_>, session: Option<String>, id: &str, fields: Value) {
        let message = session.map(|s| record.message(&s, record.start, id, fields));
        self.unnamed += usize::from(message.is_none());
        self.messages.extend(message);
    }

    // why: a call can end before the reply that asked for it is reported
    fn order_last(&mut self, order: Option<u64>) {
        if let (Some(last), Some(order)) = (self.messages.last_mut(), order) {
            last.order = order;
        }
    }

    fn claude(&mut self, record: &Record<'_>) {
        let session = record.text("session.id");
        let id = record.key();
        let shown = |key: &str, hidden: &str| {
            let text = record.text(key).filter(|t| t != "<REDACTED>");
            text.unwrap_or_else(|| hidden.to_string())
        };
        let name = record.name.trim_start_matches("claude_code.");
        match name {
            "user_prompt" => {
                let text = shown("prompt", CLAUDE_PROMPT_HIDDEN);
                self.push(
                    record,
                    session,
                    &id,
                    json!({ "role": "user", "content": text }),
                );
            }
            "assistant_response" => {
                let reply = shown("response", CLAUDE_REPLY_HIDDEN);
                let reply = json!({ "role": "assistant", "content": reply });
                let asked = self.asked_at.remove(session.as_deref().unwrap_or_default());
                self.push(record, session, &id, reply);
                self.order_last(asked);
            }
            "api_request" => {
                let usage = json!({
                    "input_tokens": record.number(&["input_tokens"]),
                    "output_tokens": record.number(&["output_tokens"]),
                    "cache_read_input_tokens": record.number(&["cache_read_tokens"]),
                    "cache_creation_input_tokens": record.number(&["cache_creation_tokens"]),
                });
                let took = record.number(&["duration_ms"]).cast_unsigned();
                let asked = record.start.saturating_sub(took.saturating_mul(1_000_000));
                self.asked_at
                    .insert(session.clone().unwrap_or_default(), asked);
                self.push(record, session, &id, json!({ "usage": usage }));
                self.order_last(Some(asked));
            }
            "api_error" => {
                let error = record.text("error").unwrap_or_default();
                let error = format!("Model call failed: {error}");
                self.push(
                    record,
                    session,
                    &id,
                    json!({ "role": "system", "content": error }),
                );
            }
            "tool_decision" if record.text("decision").as_deref() == Some("reject") => {
                self.tool(record, session, "tool_use_id", &Outcome::refused());
            }
            "tool_result" => {
                let failed = record.text("success").as_deref() == Some("false");
                let error = record.text("error").or_else(|| record.text("error_type"));
                let outcome = Outcome {
                    failed,
                    exit_code: None,
                    text: match failed {
                        true => error.unwrap_or_else(|| "failed".into()),
                        false => "(Claude Code does not send the output)".into(),
                    },
                };
                self.tool(record, session, "tool_use_id", &outcome);
            }
            _ => self.other += 1,
        }
    }

    fn codex(&mut self, record: &Record<'_>) {
        let session = record.text("conversation.id");
        match record.name.as_str() {
            "codex.user_prompt" => {
                let text = record.text("prompt").filter(|t| t != "[REDACTED]");
                let text = text.unwrap_or_else(|| CODEX_PROMPT_HIDDEN.into());
                let prompt = json!({ "role": "user", "content": text });
                self.push(record, session, &record.key(), prompt);
            }
            "codex.sse_event" if record.get("input_token_count").is_some() => {
                let usage = usage(
                    record.number(&["input_token_count"]),
                    record.number(&["output_token_count"]),
                    record.number(&["cached_token_count"]),
                    record.number(&["cache_write_token_count"]),
                    record.number(&["reasoning_token_count"]),
                );
                self.push(record, session, &record.key(), json!({ "usage": usage }));
            }
            "codex.tool_decision"
                if record
                    .text("decision")
                    .is_some_and(|d| d.starts_with("denied") || d == "abort") =>
            {
                // why: Codex reports the refused call itself as a failed result too
                let tool = record.text("tool_name").unwrap_or_default();
                let text = format!("The user did not allow this tool call: {tool}");
                let refused = json!({ "role": "system", "content": text });
                self.push(record, session, &record.key(), refused);
            }
            "codex.tool_result" => {
                let text = record.text("output").unwrap_or_default();
                let exit_code = codex_exit_code(&text);
                let outcome = Outcome {
                    failed: record.text("success").as_deref() == Some("false")
                        || exit_code.is_some_and(|c| c != 0),
                    exit_code,
                    text,
                };
                self.tool(record, session, "call_id", &outcome);
            }
            _ => self.other += 1,
        }
    }

    fn gemini(&mut self, record: &Record<'_>) {
        let session = record.text("session.id");
        let id = record.key();
        match record.name.as_str() {
            "gemini_cli.user_prompt" => {
                let text = record.text("prompt");
                let text = text.unwrap_or_else(|| GEMINI_PROMPT_HIDDEN.into());
                self.push(
                    record,
                    session,
                    &id,
                    json!({ "role": "user", "content": text }),
                );
            }
            "gemini_cli.api_response" => {
                let pieces = record.structured("response_text").unwrap_or_default();
                let pieces = pieces.as_array().into_iter().flatten();
                let parts =
                    pieces.filter_map(|p| p["candidates"][0]["content"]["parts"].as_array());
                let texts = parts.flatten().filter(|p| p["thought"] != true);
                let reply: String = texts.filter_map(|p| p["text"].as_str()).collect();
                let usage = usage(
                    record.number(&["input_token_count"]),
                    record.number(&["output_token_count"]),
                    record.number(&["cached_content_token_count"]),
                    0,
                    record.number(&["thoughts_token_count"]),
                );
                let reply = json!({ "role": "assistant", "content": reply, "usage": usage });
                self.push(record, session, &id, reply);
            }
            "gemini_cli.tool_call" => {
                let failed = record.text("success").as_deref() == Some("false");
                let refused = record.text("decision").as_deref() == Some("reject");
                let error = record.text("error");
                let error = error.unwrap_or_else(|| "failed".into());
                let outcome = Outcome {
                    failed,
                    exit_code: None,
                    text: match failed {
                        true => error,
                        false => "(output not taken from Gemini CLI's telemetry)".into(),
                    },
                };
                let outcome = if refused { Outcome::refused() } else { outcome };
                self.tool(record, session, "", &outcome);
            }
            _ => self.other += 1,
        }
    }

    fn tool(
        &mut self,
        record: &Record<'_>,
        session: Option<String>,
        id_field: &str,
        end: &Outcome,
    ) {
        let key = record.key();
        let id = record.text(id_field).unwrap_or_else(|| key.clone());
        let name = record.text("tool_name");
        let name = name.or_else(|| record.text("function_name"));
        let input = [
            "tool_input",
            "arguments",
            "function_args",
            "tool_parameters",
        ]
        .iter()
        .find_map(|k| record.structured(k))
        .unwrap_or_else(|| json!({}));
        let call = json!({ "id": id, "name": name, "input": input });
        let call = json!({ "role": "assistant", "tool_calls": [call] });
        self.push(record, session.clone(), &format!("call:{key}"), call);
        if session.is_none() {
            return;
        }
        let result = json!({
            "role": "tool",
            "tool_call_id": id,
            "name": name,
            "content": end.text,
            "is_error": end.failed,
            "exit_code": end.exit_code,
            "duration_ms": record.get("duration_ms").map(|_| record.number(&["duration_ms"])),
        });
        self.push(record, session, &format!("result:{key}"), result);
    }

    fn genai(&mut self, record: &Record<'_>, memory: &mut OtlpMemory) {
        let session = memory.session_of(record);
        let operation = record.text("gen_ai.operation.name").unwrap_or_else(|| {
            let word = record.name.split_whitespace().next();
            word.unwrap_or_default().to_string()
        });
        let is_genai = record.name.starts_with("gen_ai.")
            || record.attrs.keys().any(|k| k.starts_with("gen_ai."));
        let Some(session) = session else {
            match is_genai {
                true => self.unnamed += 1,
                false => self.other += 1,
            }
            return;
        };
        let before = self.messages.len();
        let mut add_said = |nanos: u64, id: &str, fields: Value, told: Told| {
            let message = record.message(&session, nanos, id, fields);
            self.messages.push(Message { told, ..message });
        };
        if operation == "execute_tool" {
            let by = record.teller(Kind::Tool);
            let mut calls = Calls::new();
            for (nanos, part) in tool_span(record) {
                let id = part.id(
                    &session,
                    &Spot::default(),
                    true,
                    &by,
                    &mut memory.places,
                    &mut calls,
                );
                add_said(nanos, &id, part.fields, Told::New);
            }
        } else if is_genai {
            let (mut counts, mut calls) = (Counts::new(), Calls::new());
            let is_event = record.is_message_event();
            let is_history = self.history.contains(&record.nth);
            let messages = conversation(record, is_history);
            let by = record.teller(match operation.as_str() {
                // why: a sender can report one call twice, as a span and as an event of that span
                _ if record.is_event => Kind::Event,
                "invoke_agent" | "create_agent" | "invoke_workflow" => Kind::Agent,
                _ => Kind::Model,
            });
            let mut lined_up = LinedUp::new();
            let call = call_of(record);
            let mut border = memory.border.map(|since| Border {
                since,
                session: &session,
                places: &mut memory.places,
                has_older: is_event && !call.1.is_empty() && memory.older_calls.contains(&call),
            });
            let mut told = Vec::new();
            if let (false, Some(border)) = (is_event, &mut border) {
                let said = messages.iter().map(|(_, m, is_new)| (m.clone(), *is_new));
                let said: Vec<_> = said.collect();
                let outputs = record.structured("gen_ai.output.messages");
                let outputs = outputs
                    .as_ref()
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                // why: the span of an agent can hold all replies of a run that began before
                let is_older_run = by.kind == Kind::Agent && record.start < border.since;
                told = border.tell_apart(record, &said, outputs, is_older_run);
            }
            // why: calls that come earlier in the same request must be known by now
            let history = self.histories.remove(&record.nth).filter(|_| is_event);
            if let (Some(history), Some(border)) = (&history, &mut border) {
                let found = border.tell_apart(record, &history.said, 0, false);
                self.told.extend(history.nths.iter().copied().zip(found));
                if border.has_older {
                    memory.older_calls.insert(call.clone());
                }
            }
            if is_event {
                told.extend(self.told.remove(&record.nth));
            }
            if !is_event {
                let said = messages.iter().map(|(_, m, is_new)| (m, *is_new));
                record.line_up_calls(said, &session, &by, &mut memory.places, &mut lined_up);
            }
            let is_later = record.name == "gen_ai.choice" || self.going_on.contains(&call);
            if is_event && is_later && !self.before.contains_key(&call) {
                let before = memory.before.get(&call).cloned().flatten();
                self.before.insert(call.clone(), before);
            } else if !is_event {
                self.before.clear();
            }
            if let Some(history) = history.filter(|_| !record.span.is_empty()) {
                let said = history.said.iter().map(|(m, is_new)| (m, *is_new));
                let places = &mut memory.places;
                record.line_up_calls(said, &session, &by, places, &mut self.lined_up);
            }
            let mut window = Window {
                record,
                by,
                places: &mut memory.places,
                session: &session,
                counts: match is_event {
                    true => &mut self.event_counts,
                    false => &mut counts,
                },
                calls: match is_event {
                    true => &mut memory.calls,
                    false => &mut calls,
                },
                before: self.before.entry(call.clone()).or_default(),
                has_border: memory.border.is_some(),
                lined_up: match is_event {
                    true => &self.lined_up,
                    false => &lined_up,
                },
            };
            let mut told = told.into_iter();
            for (nanos, message, is_new) in messages {
                let told = told.next().unwrap_or_default();
                for (id, fields, told) in window.parts(&message, is_new, &told) {
                    add_said(nanos, &id, fields, told);
                }
            }
            if is_event {
                memory.before.insert(call, window.before.clone());
            }
            let id = match record.span.as_str() {
                "" => record.key(),
                span => format!("{}:{span}", record.trace),
            };
            // why: an agent's own span sums up the model calls that are sent beside it
            let counts = MODEL_CALLS.contains(&operation.as_str())
                || record.text("gen_ai.operation.name").is_none()
                || (operation == "invoke_agent" && record.calls_out);
            let used = genai_usage(record);
            if counts && used != usage(0, 0, 0, 0, 0) {
                let used = json!({ "usage": used });
                add_said(record.end, &format!("usage:{id}"), used, Told::New);
            }
            if let Some(error) = &record.failure {
                let text = format!("{operation} failed: {error}");
                let failed = json!({ "role": "system", "content": text });
                add_said(record.end, &format!("failed:{id}"), failed, Told::New);
            }
        } else if let (Some(text), true) = (record.body.as_str(), record.conversation().is_some())
            && !text.trim().is_empty()
        {
            let note = json!({ "role": "system", "content": text });
            add_said(record.start, &record.key(), note, Told::New);
        }
        if self.messages.len() == before {
            self.other += 1;
        }
    }
}

struct Outcome {
    failed: bool,
    exit_code: Option<i32>,
    text: String,
}

impl Outcome {
    fn refused() -> Self {
        Self {
            failed: true,
            exit_code: None,
            text: "The user did not allow this tool call".into(),
        }
    }
}

struct Window<'a> {
    record: &'a Record<'a>,
    by: Teller,
    places: &'a mut Places,
    session: &'a str,
    counts: &'a mut Counts,
    // why: the ids of calls repeat, so a result belongs to the call before it
    calls: &'a mut Calls,
    lined_up: &'a LinedUp,
    before: &'a mut Option<String>,
    has_border: bool,
}

struct Spot<'a> {
    nth: usize,
    lined_up: Option<usize>,
    after: Option<&'a str>,
}

impl Default for Spot<'_> {
    fn default() -> Self {
        Self {
            nth: 1,
            lined_up: None,
            after: None,
        }
    }
}

impl Part {
    fn text(fields: Value) -> Self {
        Self {
            key: format!("text:{}", short_hash(&fields)),
            content: None,
            answers: None,
            fields,
        }
    }

    fn named(kind: &str, id: Option<String>, content: Option<&Value>, fields: Value) -> Self {
        let Some(id) = id else {
            return Self::text(fields);
        };
        let content = content.map(|c| match c.as_str().map(serde_json::from_str) {
            Some(Ok(parsed)) => parsed,
            _ => c.clone(),
        });
        let content = content.filter(|c| !c.is_null());
        Self {
            key: format!("{kind}:{id}"),
            answers: (kind == "result").then_some(id),
            content: Some(content.map_or_else(String::new, |c| short_hash(&c))),
            fields,
        }
    }

    fn id(
        &self,
        session: &str,
        spot: &Spot<'_>,
        is_new: bool,
        by: &Teller,
        places: &mut Places,
        calls: &mut Calls,
    ) -> String {
        let answered = self.answers.as_ref().and_then(|id| {
            let known = calls.get(&by.call(session, id)).copied();
            known.or_else(|| {
                let place = places.call_before(session, id, by)?;
                let key = format!("{}@{place}", self.key);
                let is_free = !is_new || !places.is_told_by_another(session, &key, by);
                is_free.then_some(place)
            })
        });
        let key = match answered {
            Some(place) => format!("{}@{place}", self.key),
            None => self.key.clone(),
        };
        let said = Said {
            session,
            key: &key,
            content: self.content.as_deref(),
            nth: spot.nth,
            after: spot.after,
        };
        let place = match (answered, is_new) {
            _ if spot.lined_up.is_some() => spot.lined_up.unwrap_or(spot.nth),
            (Some(_), _) => places.answered(&said, by),
            (None, true) => places.told(&said, by),
            (None, false) => places.repeated(&said, by),
        };
        if let Some(id) = self.key.strip_prefix("call:") {
            calls.insert(by.call(session, id), place);
        }
        places.name(&said, place)
    }
}

impl Window<'_> {
    fn parts(
        &mut self,
        message: &Value,
        is_new: bool,
        told: &[Told],
    ) -> Vec<(String, Value, Told)> {
        let role = message["role"].as_str().unwrap_or("user");
        let parts = self.record.parts(message);
        let after = self.before.replace(fingerprint(&parts));
        // why: the same rules go with every call
        let is_new = is_new && role != "system" && role != "developer";
        let is_alone = self.record.is_message_event() && self.record.span.is_empty();
        let mut out = Vec::new();
        for (n, part) in parts.into_iter().enumerate() {
            let told = told.get(n).copied().unwrap_or(Told::New);
            let is_new = is_new && told == Told::New;
            let own_id = format!("event:{}:{n}", self.record.key());
            let has_own_id = is_alone && part.content.is_none();
            let id = if has_own_id && !self.has_border {
                own_id
            } else {
                let said = self.record.said_in(&part);
                let lined_up = self.lined_up.get(&said).filter(|_| !is_new);
                let count = match is_new {
                    true => format!("{} {} {}", self.record.trace, self.record.span, part.key),
                    false => said,
                };
                let nth = self.counts.entry((count, is_new)).or_default();
                *nth += 1;
                let lined_up = lined_up.and_then(|places| places.get(*nth - 1)).copied();
                let spot = Spot {
                    nth: *nth,
                    lined_up,
                    after: after.as_deref(),
                };
                let id = part.id(
                    self.session,
                    &spot,
                    is_new,
                    &self.by,
                    self.places,
                    self.calls,
                );
                if has_own_id { own_id } else { id }
            };
            out.push((id, part.fields, told));
        }
        out
    }
}

fn call_of(record: &Record<'_>) -> Call {
    (record.trace.clone(), record.span.clone())
}

fn fingerprint(parts: &[Part]) -> String {
    let parts = parts.iter().map(|p| json!([p.key, p.content]));
    short_hash(&parts.collect())
}

pub(crate) fn short_hash(value: &Value) -> String {
    blake3_hex(value.to_string().as_bytes())[..24].to_string()
}

// why: a sender repeats the whole conversation with every model call; new is what follows the last reply
fn conversation(record: &Record<'_>, is_history: bool) -> Vec<(u64, Value, bool)> {
    if record.is_message_event() {
        return vec![(record.start, event_message(record), !is_history)];
    }
    let all = |key: &str| match record.structured(key) {
        Some(Value::Array(messages)) => messages,
        _ => Vec::new(),
    };
    let rules = record.structured("gen_ai.system_instructions");
    let rules = rules.map(|parts| json!({ "role": "system", "parts": parts }));
    let input = all("gen_ai.input.messages");
    let is_reply = |m: &Value| m["role"] == "assistant" || m["role"] == "model";
    let before_last = &input[..input.len().saturating_sub(1)];
    let old = before_last.iter().rposition(is_reply).map_or(0, |n| n + 1);
    let input = input.into_iter().enumerate();
    let input = input.map(|(n, m)| (record.start, m, n >= old));
    let output = all("gen_ai.output.messages").into_iter().map(|mut m| {
        if let Some(fields) = m.as_object_mut() {
            fields.insert("role".into(), "assistant".into());
        }
        m
    });
    let rules = rules.map(|r| (record.start, r, false));
    let output = output.map(|m| (record.end, m, true));
    rules.into_iter().chain(input).chain(output).collect()
}

pub(crate) fn event_message(record: &Record<'_>) -> Value {
    let role = match record.name.as_str() {
        "gen_ai.choice" => "assistant",
        name => name.split('.').nth(1).unwrap_or("user"),
    };
    let body = match &record.body {
        Value::Null => Value::Object(record.attrs.clone()),
        body => body.clone(),
    };
    let content = record.structured("gen_ai.event.content");
    let body = content.unwrap_or(body);
    let body = body.get("message").cloned().unwrap_or(body);
    match body {
        Value::Object(mut fields) => {
            fields.insert("role".into(), role.into());
            fields.into()
        }
        text => json!({ "role": role, "content": text }),
    }
}

fn tool_span(record: &Record<'_>) -> Vec<(u64, Part)> {
    let id = record.text("gen_ai.tool.call.id");
    let id = id.unwrap_or_else(|| record.teller(Kind::Tool).span);
    let name = record.text("gen_ai.tool.name");
    let input = record.structured("gen_ai.tool.call.arguments");
    let sent = input.clone();
    let input = input.unwrap_or_else(|| json!({}));
    let call = json!({ "id": id, "name": name, "input": input });
    let call = json!({ "role": "assistant", "tool_calls": [call] });
    let call = Part::named("call", Some(id.clone()), sent.as_ref(), call);
    let mut parts = vec![(record.start, call)];
    let output = record.structured("gen_ai.tool.call.result");
    if output.is_some() || record.failure.is_some() {
        let fields = json!({
            "role": "tool",
            "tool_call_id": id,
            "name": name,
            "content": output,
            "error": record.failure,
            "duration_ms": (record.end - record.start) / 1_000_000,
        });
        let result = Part::named("result", Some(id), output.as_ref(), fields);
        parts.push((record.end, result));
    }
    parts
}

fn genai_usage(record: &Record<'_>) -> Value {
    usage(
        record.number(&["gen_ai.usage.input_tokens", "gen_ai.usage.prompt_tokens"]),
        record.number(&[
            "gen_ai.usage.output_tokens",
            "gen_ai.usage.completion_tokens",
        ]),
        record.number(&["gen_ai.usage.cache_read.input_tokens"]),
        record.number(&[
            "gen_ai.usage.cache_write.input_tokens",
            "gen_ai.usage.cache_creation.input_tokens",
        ]),
        record.number(&["gen_ai.usage.reasoning.output_tokens"]),
    )
}

fn usage(input: i64, output: i64, read: i64, written: i64, reasoning: i64) -> Value {
    // why: the standard counts cached tokens as input too; a smaller input was sent without them
    let [input, output, read, written, reasoning] =
        [input, output, read, written, reasoning].map(|n| token_count(Some(n)));
    let cached = read + written;
    let input = if cached <= input {
        input - cached
    } else {
        input
    };
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "cache_read_input_tokens": read,
        "cache_creation_input_tokens": written,
        "reasoning_tokens": reasoning,
    })
}

fn scoped<'v>(
    group: &'v Value,
    scopes: &'v str,
    items: &'v str,
) -> impl Iterator<Item = (&'v str, &'v Value)> {
    let list = |v: &'v Value, key: &str| v.get(key).and_then(Value::as_array);
    let scopes = list(group, scopes).into_iter().flatten();
    scopes.flat_map(move |scope| {
        let name = scope["scope"]["name"].as_str().unwrap_or_default();
        let items = list(scope, items).into_iter().flatten();
        items.map(move |item| (name, item))
    })
}

fn attributes(holder: Option<&Value>) -> Fields {
    let pairs = holder.and_then(|h| h.get("attributes")?.as_array());
    named_values(pairs)
}

fn named_values(pairs: Option<&Vec<Value>>) -> Fields {
    let pairs = pairs.into_iter().flatten();
    pairs
        .filter_map(|p| Some((p.get("key")?.as_str()?.to_string(), plain(p.get("value")?))))
        .collect()
}

fn plain(value: &Value) -> Value {
    let Some((kind, inner)) = value.as_object().and_then(|v| v.iter().next()) else {
        return Value::Null;
    };
    let values = inner.get("values").and_then(Value::as_array);
    match kind.as_str() {
        "intValue" => {
            let number = inner.as_str().and_then(|s| s.parse::<i64>().ok());
            number.map_or_else(|| inner.clone(), Value::from)
        }
        "arrayValue" => values.into_iter().flatten().map(plain).collect(),
        "kvlistValue" => named_values(values).into(),
        _ => inner.clone(),
    }
}

fn string(item: &Value, key: &str) -> String {
    let text = item.get(key).and_then(Value::as_str);
    text.unwrap_or_default().to_string()
}

fn nanos(item: &Value, key: &str) -> u64 {
    let value = item.get(key);
    let number = value.and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
    number.unwrap_or(0)
}

fn is_client(kind: &Value) -> bool {
    *kind == 3 || *kind == "SPAN_KIND_CLIENT"
}
