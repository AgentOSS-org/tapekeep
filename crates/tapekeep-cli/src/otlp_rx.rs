use std::collections::{HashMap, HashSet};
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tapekeep_harnesses::json_lines::{HasLog, JsonLines};
use tapekeep_harnesses::{DiscoveryConfig, has_session_log};
use tapekeep_redact::Redactor;
use tapekeep_schema::prices;
use tapekeep_schema::{
    E_INTERNAL, E_USAGE, EventKind, EventRecord, HarnessKind, derive_event_uid, derive_session_uid,
};
use tapekeep_spool::Queue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::json_import::{ImportReport, ImportTarget, import_lines};
use crate::older_chats::OlderChats;
use crate::onboarding::CliError;
use crate::otlp_wire::{self, Chunks, GenAiSpan, Unreadable, gunzip};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const LARGE_BODY_BYTES: usize = 64 * 1024;
// why: a decoded request can take over 100 MB, and many at once would add up
static LARGE_REQUESTS: Semaphore = Semaphore::const_new(2);
const MAX_REMEMBERED_EVENTS: usize = 200_000;
const ACCEPT_AGAIN: Duration = Duration::from_millis(200);
const OTLP_CONN_TIMEOUT: Duration = Duration::from_secs(10);
// why: a cut history goes on within a few seconds, and what waits longer was the end of it
const LONGEST_WAIT: Duration = Duration::from_secs(10);
const WAITING_CHECK_GAP: Duration = Duration::from_secs(1);
// why: a tool may send its first events just before its log file appears
const LOG_FILE_CHECKS: usize = 4;
const LOG_FILE_CHECK_GAP: Duration = Duration::from_millis(250);
const OTHER_PORT: &str = "Give `--otlp-listen` and your tools another port.";
const STOP_IT_OR_OTHER_PORT: &str =
    "Stop that program, or give `--otlp-listen` and your tools another port.";

#[derive(Clone)]
pub struct OtlpReceiver {
    pub client_id: String,
    pub host_label: String,
    pub settings: SharedSettings,
    pub redactor: Arc<Redactor>,
    pub queue: Arc<Mutex<Queue>>,
    pub memory: Arc<Mutex<Memory>>,
}

#[derive(Clone)]
pub struct CaptureSettings {
    pub namespace: String,
    pub server: String,
    pub allowed_repos: Option<Vec<String>>,
    pub send_from: Option<DateTime<Utc>>,
    pub discovery: DiscoveryConfig,
}

pub type SharedSettings = Arc<Mutex<CaptureSettings>>;

#[derive(Default)]
pub struct Memory {
    lines: tapekeep_harnesses::json_lines::OtlpMemory,
    saved: HashSet<String>,
    logged: Arc<Mutex<HashSet<String>>>,
    told: HashSet<String>,
}

struct Request {
    method: String,
    path: String,
    is_protobuf: bool,
    body: Vec<u8>,
}

struct Refusal(u16, &'static str);

#[derive(Default)]
struct Outcome {
    accepted: usize,
    rejected: usize,
    held_back: usize,
    skipped: usize,
    stored_before: usize,
    older: usize,
    notes: Vec<String>,
}

pub(crate) fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn validate_loopback_bind(addr: SocketAddr) -> Result<()> {
    // why: on 127.0.0.2, another program could still take what is sent to 127.0.0.1
    let local: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
    if local.contains(&addr.ip()) {
        return Ok(());
    }
    let what = format!("telemetry can only be received on 127.0.0.1 or [::1], not on '{addr}'");
    let hint = format!("Use `--otlp-listen 127.0.0.1:{}`.", addr.port());
    Err(CliError::new(E_USAGE, what, hint).into())
}

pub struct Listening {
    pub address: SocketAddr,
    listener: TcpListener,
    twin: Option<TcpListener>,
}

pub async fn listen(addr: Option<SocketAddr>) -> Result<Option<Listening>> {
    let Some(addr) = addr else {
        return Ok(None);
    };
    validate_loopback_bind(addr)?;
    let listener = match TcpListener::bind(addr).await {
        Err(e) if port_conflict(&e) => return Err(taken(addr, &e)),
        Err(e) => {
            let what = format!("cannot listen on {addr} for telemetry: {e}");
            return Err(CliError::new(E_INTERNAL, what, OTHER_PORT).into());
        }
        Ok(listener) => listener,
    };
    let address = listener.local_addr()?;
    // why: `localhost` can mean either address, and data sent to another program there would be lost
    let other_ip: IpAddr = match address.ip() {
        IpAddr::V4(_) => Ipv6Addr::LOCALHOST.into(),
        IpAddr::V6(_) => Ipv4Addr::LOCALHOST.into(),
    };
    let other = SocketAddr::new(other_ip, address.port());
    let twin = match TcpListener::bind(other).await {
        Err(e) if port_conflict(&e) => return Err(taken(other, &e)),
        bound => bound.ok(),
    };
    Ok(Some(Listening {
        address,
        listener,
        twin,
    }))
}

fn port_conflict(error: &Error) -> bool {
    // why: Winsock can report an exclusive listener as WSAEACCES instead of WSAEADDRINUSE
    const WSAEACCES: i32 = 10013;
    error.kind() == ErrorKind::AddrInUse
        || (cfg!(windows) && error.raw_os_error() == Some(WSAEACCES))
}

fn taken(addr: SocketAddr, error: &Error) -> anyhow::Error {
    let (what, hint) = if error.kind() == ErrorKind::AddrInUse {
        let lost = format!(
            "telemetry sent to port {} could go there and be lost",
            addr.port()
        );
        (
            format!("another program is already listening on {addr}, so {lost}"),
            STOP_IT_OR_OTHER_PORT,
        )
    } else {
        (
            format!(
                "another program is already listening on {addr} or Windows has restricted the port ({error})"
            ),
            OTHER_PORT,
        )
    };
    CliError::new(E_INTERNAL, what, hint).into()
}

pub struct Serving {
    task: tokio::task::JoinHandle<()>,
    receiver: OtlpReceiver,
}

impl Serving {
    pub fn start(listening: Listening, receiver: OtlpReceiver) -> Self {
        let task = tokio::spawn(serve_otlp_loopback(listening, receiver.clone()));
        Self { task, receiver }
    }

    pub fn take_over(&self, settings: CaptureSettings) {
        self.receiver.take_over(settings);
    }

    pub fn stop(self) {
        self.task.abort();
        self.receiver.store_the_rest();
    }
}

async fn serve_otlp_loopback(listening: Listening, receiver: OtlpReceiver) {
    let twin = async {
        match listening.twin {
            Some(listener) => accept(listener, receiver.clone()).await,
            None => std::future::pending().await,
        }
    };
    let waiting = async {
        loop {
            tokio::time::sleep(WAITING_CHECK_GAP).await;
            let receiver = receiver.clone();
            let stored = tokio::task::spawn_blocking(move || receiver.store_waiting(LONGEST_WAIT));
            let _ = stored.await;
        }
    };
    tokio::join!(accept(listening.listener, receiver.clone()), twin, waiting);
}

async fn accept(listener: TcpListener, receiver: OtlpReceiver) {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            // why: one failed connection must not end the listener while the watcher runs on
            Err(_) => {
                tokio::time::sleep(ACCEPT_AGAIN).await;
                continue;
            }
        };
        let receiver = receiver.clone();
        tokio::spawn(async move {
            let _ = answer(stream, receiver).await;
        });
    }
}

async fn answer(mut stream: TcpStream, receiver: OtlpReceiver) -> Result<()> {
    // why: only a slow sender is cut off; storing a large request may take longer
    let request = tokio::time::timeout(OTLP_CONN_TIMEOUT, read_request(&mut stream));
    let request = match request.await?? {
        Ok(request) => request,
        Err(Refusal(code, error)) => {
            return write_http(&mut stream, code, false, error_body(error).as_bytes()).await;
        }
    };
    let is_protobuf = request.is_protobuf;
    let _turn = match request.body.len() > LARGE_BODY_BYTES {
        true => Some(LARGE_REQUESTS.acquire().await?),
        false => None,
    };
    let (code, body) = tokio::task::spawn_blocking(move || respond(&receiver, &request)).await?;
    let sent = write_http(&mut stream, code, is_protobuf, &body);
    tokio::time::timeout(OTLP_CONN_TIMEOUT, sent).await?
}

fn respond(receiver: &OtlpReceiver, request: &Request) -> (u16, Vec<u8>) {
    let is_protobuf = request.is_protobuf;
    let failed = |code: u16, error: &str| match is_protobuf {
        true => (code, otlp_wire::encode_status(error)),
        false => (code, error_body(error).into_bytes()),
    };
    let path = request.path.as_str();
    let rejected_name = match (request.method.as_str(), path) {
        ("GET", "/healthz") => {
            return (200, br#"{"ok":true,"service":"tapekeep-otlp-rx"}"#.to_vec());
        }
        ("POST", "/v1/metrics") => "rejectedDataPoints",
        ("POST", "/v1/logs" | "/v1/events") => "rejectedLogRecords",
        ("POST", "/v1/traces") => "rejectedSpans",
        _ => return failed(404, "not found"),
    };
    let body = request.body.as_slice();
    let decoded = |document: Result<Value, Unreadable>| {
        document.map(Some).map_err(|e| match e {
            Unreadable::Damaged => failed(400, "nothing saved: not complete OTLP protobuf"),
            Unreadable::TooManyItems => failed(
                413,
                "nothing saved: more than 100000 records and attributes in one request, send smaller batches",
            ),
        })
    };
    let document = match (path, is_protobuf) {
        ("/v1/metrics", _) => {
            let outcome = Outcome {
                notes: vec!["Tapekeep does not store metrics".into()],
                ..Outcome::default()
            };
            return (200, outcome.otlp(is_protobuf, rejected_name));
        }
        ("/v1/logs", true) => decoded(otlp_wire::decode_logs(body)),
        ("/v1/traces", true) => decoded(otlp_wire::decode_traces(body)),
        (_, true) => return failed(415, "send JSON lines here, not protobuf"),
        _ => Ok(serde_json::from_slice::<Value>(body)
            .ok()
            .filter(|d| d.get("resourceLogs").is_some() || d.get("resourceSpans").is_some())),
    };
    let document = match document {
        Ok(document) => document,
        Err(answer) => return answer,
    };
    let result = match document {
        Some(mut document) => {
            otlp_wire::normalize_operations(&mut document);
            receiver
                .store(&document)
                .map(|outcome| (200, outcome.otlp(is_protobuf, rejected_name)))
        }
        None if body == b"{}" && path != "/v1/events" => return (200, b"{}".to_vec()),
        None => match receiver.store_lines(body) {
            Ok(Err(reason)) => return failed(400, &format!("nothing saved: {reason}")),
            Ok(Ok(outcome)) => Ok((200, outcome.lines())),
            Err(e) => Err(e),
        },
    };
    // why: senders keep a batch and try again after 503, and drop it after other errors
    result.unwrap_or_else(|e| {
        eprintln!("tapekeep: telemetry could not be stored, the sender may try again: {e:#}");
        failed(503, &format!("{e:#}"))
    })
}

impl OtlpReceiver {
    fn target<'a>(&'a self, settings: &'a CaptureSettings) -> ImportTarget<'a> {
        ImportTarget {
            namespace: &settings.namespace,
            client_id: &self.client_id,
            host_label: &self.host_label,
            redactor: &self.redactor,
            queue: &self.queue,
            server: &settings.server,
            origin: "OpenTelemetry",
        }
    }

    // why: holding memory across the flush and swap keeps waiting messages from landing on the wrong server
    fn take_over(&self, settings: CaptureSettings) {
        let mut memory = locked(&self.memory);
        let now = self.settings();
        let goes_elsewhere = (&now.server, &now.namespace, now.send_from)
            != (&settings.server, &settings.namespace, settings.send_from);
        if goes_elsewhere
            && memory.lines.is_waiting(Duration::ZERO)
            && let Err(e) =
                self.store_what_locked(&mut memory, &[], |lines| lines.add_waiting(Duration::ZERO))
        {
            eprintln!("tapekeep: the last telemetry messages could not be stored: {e:#}");
        }
        *locked(&self.settings) = settings;
    }

    fn settings(&self) -> CaptureSettings {
        locked(&self.settings).clone()
    }

    fn store_lines(&self, body: &[u8]) -> Result<Result<Outcome, &'static str>> {
        // why: a whole document may be spread over many lines, and events may come one per line
        let whole = serde_json::from_slice::<Value>(body).map(|v| v.to_string());
        let input = whole.as_ref().map_or(body, String::as_bytes);
        let settings = self.settings();
        let report = import_lines(&self.target(&settings), settings.lines(), &mut &input[..])?;
        Ok(match report.skipped.first() {
            Some(first) if report.events + report.stored_before == 0 => Err(first.reason),
            _ => {
                let outcome = Outcome::of(&report);
                self.count_older(report.older_chats, &settings);
                self.tell_what_stays_here(&mut locked(&self.memory), &outcome);
                Ok(outcome)
            }
        })
    }

    fn store(&self, document: &Value) -> Result<Outcome> {
        let spans = otlp_wire::gen_ai_spans(document);
        let metadata = spans
            .iter()
            .filter_map(|s| s.metadata.as_ref())
            .collect::<Vec<_>>();
        let mut memory = locked(&self.memory);
        self.store_what_locked(&mut memory, &spans, |lines| {
            lines.add_value(document, "");
            if !metadata.is_empty() {
                lines.not_messages = lines.not_messages.saturating_sub(metadata.len());
                let logs = json!({"resourceLogs":[{"scopeLogs":[{"logRecords":metadata}]}]});
                lines.add_value(&logs, "");
            }
        })
    }

    pub fn store_the_rest(&self) {
        if let Err(e) = self.store_waiting(Duration::ZERO) {
            eprintln!("tapekeep: the last telemetry messages could not be stored: {e:#}");
        }
    }

    pub fn store_waiting(&self, age: Duration) -> Result<()> {
        let mut memory = locked(&self.memory);
        if memory.lines.is_waiting(age) {
            self.store_what_locked(&mut memory, &[], |lines| lines.add_waiting(age))?;
        }
        Ok(())
    }

    fn store_what_locked(
        &self,
        memory: &mut Memory,
        spans: &[GenAiSpan<'_>],
        add: impl FnOnce(&mut JsonLines),
    ) -> Result<Outcome> {
        let logged = Arc::clone(&memory.logged);
        // why: all of one request goes to one server, also when the settings change in the middle
        let settings = self.settings();
        let target = self.target(&settings);
        let check = self.log_check(&settings.namespace, logged);
        let mut lines = settings.lines().unless_logged(check);
        let _turn = target.turn()?;
        lines.otlp = std::mem::take(&mut memory.lines);
        lines = lines.remembering(target.recall());
        let waiting = lines.otlp.waiting.clone();
        add(&mut lines);
        let (sessions, mut events) = lines.take();
        let enriched = enrich(&mut events, spans);
        events.retain(|e| !memory.saved.contains(&e.event_uid));
        let ids: Vec<_> = events.iter().map(|e| e.event_uid.clone()).collect();
        let total = events.len();
        let new = enriched.and_then(|()| target.queue(sessions, events, &mut lines.otlp));
        memory.lines = std::mem::take(&mut lines.otlp);
        if new.is_err() {
            memory.lines.waiting = waiting;
        }
        let new = new?;
        let report = ImportReport {
            events: new,
            stored_before: total - new,
            held_back: lines.held_back,
            in_logs: lines.in_logs,
            not_messages: lines.not_messages,
            older: lines.older,
            skipped: std::mem::take(&mut lines.skipped),
            ..ImportReport::default()
        };
        if memory.saved.len() > MAX_REMEMBERED_EVENTS {
            memory.saved.clear();
        }
        memory.saved.extend(ids);
        let mut outcome = Outcome::of(&report);
        for note in &lines.notes {
            if memory.told.insert((*note).to_string()) {
                eprintln!("tapekeep: {note}");
            }
            outcome.notes.push((*note).to_string());
        }
        self.count_older(lines.older_chats, &settings);
        self.tell_what_stays_here(memory, &outcome);
        Ok(outcome)
    }

    fn count_older(&self, chats: HashSet<String>, settings: &CaptureSettings) {
        let state_dir = locked(&self.queue).state_dir().to_path_buf();
        let mut older = OlderChats::default();
        older.add(HarnessKind::Otlp, chats);
        older.save(&state_dir, settings.send_from);
    }

    fn tell_what_stays_here(&self, memory: &mut Memory, outcome: &Outcome) {
        if outcome.held_back > 0 && memory.told.insert("held back".into()) {
            eprintln!(
                "tapekeep: telemetry is held back, because it names no repository or one that is not on your allowlist (`tapekeep init --allow-repo`)"
            );
        }
        if outcome.older > 0 && memory.told.insert("older".into()) {
            eprintln!(
                "tapekeep: telemetry repeats messages from before this computer was connected to its server. They are not sent there"
            );
        }
    }

    fn log_check(&self, namespace: &str, logged: Arc<Mutex<HashSet<String>>>) -> HasLog {
        let (receiver, namespace) = (self.clone(), namespace.to_string());
        // why: many new sessions in one request wait together, or the sender gets no answer in time
        let mut checks_left = LOG_FILE_CHECKS;
        Box::new(move |harness, session_id| {
            let uid = derive_session_uid(&namespace, harness, session_id);
            if locked(&logged).contains(&uid) {
                return true;
            }
            if let Ok(true) = locked(&receiver.queue).has_import(&uid) {
                return false;
            }
            loop {
                let discovery = locked(&receiver.settings).discovery.clone();
                if has_session_log(&discovery, harness, session_id) {
                    locked(&logged).insert(uid);
                    return true;
                }
                checks_left = checks_left.saturating_sub(1);
                if checks_left == 0 {
                    return false;
                }
                std::thread::sleep(LOG_FILE_CHECK_GAP);
            }
        })
    }
}

fn estimate(event: &EventRecord) -> Option<f64> {
    let used = event.usage.as_ref()?;
    let request = prices::Request {
        at: event.occurred_at,
        input: used.input_tokens,
        output: used.output_tokens,
        cache_read: used.cache_read_tokens,
        write_unknown: used.cache_write_tokens,
        ..prices::Request::default()
    };
    prices::cost_of(event.model.as_deref()?, &request)
        .ok()
        .map(|cost| cost.usd)
}

// The importer turns a single GenAI span into several deduplicated messages.
// Charge exactly one event, preferring the identifiable usage record. A span
// with no messages has the same stable ID as a usage row for that span, so a
// parent can arrive in a later batch.
fn span_uid(session: &str, trace: &str, id: &str) -> String {
    derive_event_uid(session, &format!("gen-id:usage:{trace}:{id}:0"))
}

fn enrich(events: &mut [EventRecord], spans: &[GenAiSpan<'_>]) -> Result<()> {
    if spans.is_empty() {
        return Ok(());
    }
    let mut by_id = HashMap::new();
    let mut by_time = HashMap::new();
    for (n, s) in spans.iter().enumerate() {
        for prefix in ["usage", "failed"] {
            by_id.insert(format!("{prefix}:{}:{}", s.trace, s.id), n);
        }
        let at = if s.kind == "tool" || s.metadata.is_some() {
            s.start.or(s.end)
        } else {
            s.end.or(s.start)
        };
        if let Some(t) = at {
            by_time
                .entry((s.session, t))
                .or_insert_with(Vec::new)
                .push(n);
        }
    }
    let mut selected = vec![None; spans.len()];
    for (index, event) in events.iter().enumerate() {
        let raw: Value = serde_json::from_str(&event.raw_verbatim_json)?;
        if let Some(n) = raw["id"].as_str().and_then(|key| by_id.get(key)) {
            if event.usage.is_some() || selected[*n].is_none() {
                selected[*n] = Some(index);
            }
            continue;
        }
        let Some(time) = raw["timestamp"]
            .as_str()
            .and_then(|t| t.parse::<u64>().ok())
        else {
            continue;
        };
        let Some(session) = raw["session_id"].as_str() else {
            continue;
        };
        let Some(candidates) = by_time.get(&(session, time)) else {
            continue;
        };
        for &n in candidates {
            let span = &spans[n];
            let matches = if let Some(note) = &span.metadata {
                note["body"]["stringValue"] == event.text_body
                    && event.role.as_deref() == Some("system")
            } else if span.kind == "tool" {
                event.event_kind == EventKind::ToolCall
                    && event
                        .tool_call
                        .as_ref()
                        .and_then(|call| call.call_id.as_deref())
                        .is_none_or(|id| id == span.tool_id)
            } else {
                event.usage.is_none() && event.role.as_deref() == Some("assistant")
            };
            if matches && selected[n].is_none() {
                selected[n] = Some(index);
                break;
            }
        }
    }
    let mut ids = HashMap::new();
    for (span, index) in spans.iter().zip(&selected) {
        let Some(index) = index else { continue };
        let event = &mut events[*index];
        if span.metadata.is_some() {
            event.event_kind = EventKind::Meta;
            event.role = None;
            event.event_uid = span_uid(&event.session_uid, span.trace, span.id);
        }
        ids.insert((span.trace, span.id), event.event_uid.clone());
    }
    for (span, index) in spans.iter().zip(selected) {
        let Some(index) = index else { continue };
        let event = &mut events[index];
        event.parent_event_uid = span.parent.map(|parent| {
            ids.get(&(span.trace, parent))
                .cloned()
                .unwrap_or_else(|| span_uid(&event.session_uid, span.trace, parent))
        });
        let (cost, is_estimated) = match span.cost {
            Some(told) => (Some(told), Some(false)),
            None => match estimate(event) {
                Some(usd) => (Some(usd), Some(true)),
                None => (None, None),
            },
        };
        let metrics = json!({
            "duration_ms":span.duration_ms(), "ttft_ms":span.ttft_ms,
            "span_kind":span.kind, "cost_usd":cost, "cost_estimated":is_estimated,
        });
        // The v1 event type ignores additive fields, so also retain the
        // measurements in the redacted raw record when reading a v1 spool.
        let mut raw: Value = serde_json::from_str(&event.raw_verbatim_json)?;
        raw["trace_id"] = span.trace.into();
        raw["span_id"] = span.id.into();
        raw["parent_span_id"] = span.parent.into();
        let mut enriched = serde_json::to_value(&*event)?;
        if let Value::Object(fields) = metrics {
            for (key, value) in fields {
                raw[&key] = value.clone();
                enriched[key] = value;
            }
        }
        enriched["raw_verbatim_json"] = raw.to_string().into();
        *event = serde_json::from_value(enriched)?;
    }
    Ok(())
}

impl CaptureSettings {
    fn lines(&self) -> JsonLines {
        JsonLines::new(&self.namespace, self.allowed_repos.as_deref()).written_since(self.send_from)
    }
}

impl Outcome {
    fn of(report: &ImportReport) -> Self {
        let mut notes = Vec::new();
        let mut note = |count: usize, text: &str| {
            if count > 0 {
                notes.push(format!("{count} {text}"));
            }
        };
        note(
            report.held_back,
            "message(s) held back: their repository is missing or not on your allowlist",
        );
        note(
            report.in_logs,
            "message(s) not taken from here: Tapekeep reads the same session from its log file",
        );
        note(
            report.not_messages,
            "record(s) not stored: no prompt, reply, tool call or token count in them",
        );
        if let Some(first) = report.skipped.first() {
            note(
                report.skipped.len(),
                &format!("not stored: {}", first.reason),
            );
        }
        Self {
            accepted: report.events,
            rejected: report.held_back + report.skipped.len(),
            held_back: report.held_back,
            skipped: report.skipped.len(),
            stored_before: report.stored_before,
            older: report.older,
            notes,
        }
    }

    fn otlp(&self, is_protobuf: bool, rejected_name: &str) -> Vec<u8> {
        let note = self.notes.join("; ");
        if is_protobuf {
            return otlp_wire::encode_partial_success(self.rejected, &note);
        }
        let mut partial = json!({});
        if self.rejected > 0 {
            partial[rejected_name] = self.rejected.into();
        }
        if !note.is_empty() {
            partial["errorMessage"] = note.into();
        }
        json!({ "partialSuccess": partial })
            .to_string()
            .into_bytes()
    }

    fn lines(&self) -> Vec<u8> {
        let answer = json!({
            "ok": self.skipped == 0,
            "accepted": self.accepted,
            "held_back": self.held_back,
            "skipped": self.skipped,
            "stored_before": self.stored_before,
            "older_than_connection": self.older,
        });
        answer.to_string().into_bytes()
    }
}

fn error_body(error: &str) -> String {
    json!({ "error": error, "message": error }).to_string()
}

async fn read_request(stream: &mut TcpStream) -> Result<Result<Request, Refusal>> {
    let mut buf = Vec::with_capacity(4096);
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Ok(Err(Refusal(431, "headers too large")));
        }
        read_more(stream, &mut buf).await?;
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut body = buf.split_off(head_end + 4);
    let mut lines = head.split("\r\n");
    let mut words = lines.next().unwrap_or("").split_whitespace();
    let mut word = || words.next().unwrap_or("").to_string();
    let (method, path) = (word(), word());
    let headers: Vec<_> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase()))
        .collect();
    let header = |name: &str| {
        let found = headers.iter().find(|(k, _)| k == name);
        found.map(|(_, v)| v.as_str())
    };

    // why: any web page can post to a local port, but its browser always names the page or the host
    if header("origin").is_some() || !header("host").is_none_or(is_loopback_host) {
        return Ok(Err(Refusal(
            403,
            "only programs on this machine may post here",
        )));
    }
    if header("expect") == Some("100-continue") {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let too_large = Ok(Err(Refusal(413, "larger than 16 MiB")));
    match header("transfer-encoding") {
        Some("chunked") => {
            let mut chunks = Chunks::default();
            loop {
                match chunks.take(&body) {
                    Some(true) => break,
                    None => return Ok(Err(Refusal(400, "the chunked body is damaged"))),
                    Some(false) if body.len() > MAX_BODY_BYTES => return too_large,
                    Some(false) => read_more(stream, &mut body).await?,
                }
            }
            body = chunks.joined;
        }
        Some(_) => return Ok(Err(Refusal(501, "unknown Transfer-Encoding"))),
        None => {
            let length = header("content-length").map_or(Ok(0), str::parse::<usize>);
            let Ok(length) = length else {
                return Ok(Err(Refusal(400, "the Content-Length is not a number")));
            };
            if length > MAX_BODY_BYTES {
                return too_large;
            }
            while body.len() < length {
                read_more(stream, &mut body).await?;
            }
            body.truncate(length);
        }
    }
    match header("content-encoding") {
        None | Some("" | "identity") => {}
        Some("gzip" | "x-gzip") => match gunzip(&body, MAX_BODY_BYTES) {
            Ok(unpacked) => body = unpacked,
            Err(error) => return Ok(Err(Refusal(400, error))),
        },
        Some(_) => {
            return Ok(Err(Refusal(
                415,
                "send the body as gzip or uncompressed (OTEL_EXPORTER_OTLP_COMPRESSION)",
            )));
        }
    }
    let kind = header("content-type").unwrap_or_default();
    if kind.contains("grpc") {
        return Ok(Err(Refusal(
            415,
            "send OTLP over HTTP, not gRPC (OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf)",
        )));
    }
    Ok(Ok(Request {
        method,
        path: path.split('?').next().unwrap_or("").to_string(),
        is_protobuf: kind.contains("protobuf"),
        body,
    }))
}

async fn read_more(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<()> {
    let mut piece = vec![0u8; 64 * 1024];
    let n = stream.read(&mut piece).await?;
    if n == 0 {
        return Err(Error::from(ErrorKind::UnexpectedEof).into());
    }
    buf.extend_from_slice(&piece[..n]);
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

async fn write_http(stream: &mut TcpStream, code: u16, protobuf: bool, body: &[u8]) -> Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "Service Unavailable",
    };
    let kind = match protobuf {
        true => "application/x-protobuf",
        false => "application/json",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(&[head.as_bytes(), body].concat()).await?;
    stream.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
