use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tapekeep_schema::{
    EventKind, HarnessKind, SessionUpsert, ToolStatus, derive_session_uid, token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::aider::is_quiet;
use crate::cline::{Body, Message, MessageReader, only_new, text_at};
use crate::parsers::{exit_code, extract_generic_usage, parse_timestamp};
use crate::safe_fs::{MAX_SAFE_FILE_BYTES, open_regular_path, resolve_repo_context};
use crate::{DiscoveredSource, HarnessError, PollOutput, decode_file_uri_to_path};

const GIVEN_UP: Duration = Duration::from_secs(600);

pub(crate) fn poll_thread(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (mut file, ident) = open_regular_path(&source.path, MAX_SAFE_FILE_BYTES)?;
    if prev.is_some_and(|cp| cp.mtime_ns == ident.mtime_ns && cp.size_bytes == ident.size_bytes) {
        return Ok(PollOutput::default());
    }
    let given_up = is_quiet(&source.path, GIVEN_UP);
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    // why: a file caught halfway through a write is read again next time
    let Ok(thread) = serde_json::from_str::<Value>(&raw) else {
        return Ok(PollOutput::default());
    };
    let file_name = source.path.file_stem().and_then(|s| s.to_str());
    let thread_id = text_at(&thread, "/id")
        .filter(|id| !id.is_empty())
        .or(file_name)
        .unwrap_or("amp-thread");
    let session_uid = derive_session_uid(namespace, HarnessKind::Amp, thread_id);
    let messages: &[Value] = thread["messages"].as_array().map_or(&[], Vec::as_slice);
    let told_start = parse_timestamp(thread.get("created").or_else(|| thread.get("createdAt")))
        .or_else(|| message_time(messages.first()?));
    let started_at = told_start
        .or_else(|| messages.iter().find_map(message_time))
        .or_else(|| {
            Some(
                std::fs::metadata(&source.path)
                    .ok()?
                    .modified()
                    .ok()?
                    .into(),
            )
        })
        .unwrap_or_else(Utc::now);

    let mut reader = ThreadReader {
        inner: MessageReader {
            session_uid: &session_uid,
            session_id: thread_id,
            tool_names: HashMap::new(),
            events: Vec::new(),
            undated: HashSet::new(),
        },
        ledger: &thread["usageLedger"]["events"],
        seen: HashSet::new(),
        now: started_at,
        model: None,
    };
    let mut waiting = false;
    for (idx, msg) in messages.iter().enumerate() {
        let settled = given_up || idx + 1 < messages.len();
        if !reader.message(idx, msg, settled) {
            waiting = true;
            break;
        }
    }

    let folder = text_at(&thread, "/env/initial/trees/0/uri").and_then(decode_file_uri_to_path);
    let session = SessionUpsert {
        harness: HarnessKind::Amp,
        external_session_id: thread_id.to_string(),
        parent_session_uid: None,
        parent_link: None,
        parent_call_id: None,
        title: text_at(&thread, "/title")
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string),
        repo_slug: source
            .repo_slug
            .clone()
            .or_else(|| resolve_repo_context(&folder?)?.repo_slug),
        git_branch: None,
        cwd_hash: None,
        primary_model: reader.model,
        visibility: None,
        title_from_tool: false,
        started_at,
        session_uid: session_uid.clone(),
    };
    let events = reader.inner.events;
    let mut undated = reader.inner.undated;
    if told_start.is_none() {
        undated.insert(session_uid.clone());
    }
    let mut out = only_new(source, prev, &ident, &raw, vec![session], events);
    out.waiting = usize::from(waiting);
    if waiting && let Some(cp) = &mut out.next_checkpoint {
        cp.mtime_ns = 0;
    }
    Ok(PollOutput { undated, ..out }.mark_retelling())
}

fn message_time(msg: &Value) -> Option<DateTime<Utc>> {
    [
        "/usage/timestamp",
        "/created",
        "/timestamp",
        "/meta/sentAt",
        "/createdAt",
    ]
    .iter()
    .find_map(|at| parse_timestamp(msg.pointer(at)))
}

struct ThreadReader<'a> {
    inner: MessageReader<'a>,
    ledger: &'a Value,
    seen: HashSet<&'a str>,
    now: DateTime<Utc>,
    model: Option<String>,
}

impl<'a> ThreadReader<'a> {
    fn message(&mut self, idx: usize, raw: &'a Value, settled: bool) -> bool {
        let role = text_at(raw, "/role").unwrap_or("assistant");
        let ledger = self.ledger_entry(raw);
        let at = message_time(raw).or_else(|| parse_timestamp(ledger.as_ref()?.get("timestamp")));
        self.now = at.map_or(self.now, |at| at.max(self.now));

        // why: after a question is edited, another message stands at the same place
        let key = text_at(raw, "/protocolMessageID")
            .filter(|id| !id.is_empty() && self.seen.insert(id))
            .map_or_else(|| idx.to_string(), str::to_string);
        let usage = [raw.get("usage"), raw.pointer("/meta/usage")]
            .into_iter()
            .chain([ledger.as_ref()])
            .flatten()
            .find_map(|u| {
                let dedup_key = format!("amp:{}:msg:{key}", self.inner.session_id);
                let usage = extract_generic_usage(u, &dedup_key)?;
                (ledger.is_none() || usage.input_tokens + usage.output_tokens > 0).then_some(usage)
            });
        if role == "assistant" && usage.is_none() && !settled {
            return false;
        }
        let model = ["/usage/model", "/model", "/meta/model"]
            .iter()
            .find_map(|at| text_at(raw, at))
            .or_else(|| text_at(ledger.as_ref()?, "/model"));
        if let Some(model) = model {
            self.model = Some(model.to_string());
        }

        let mut msg = Message {
            key,
            role,
            model,
            ts: self.now,
            usage,
            is_notice: false,
            is_dated: at.is_some(),
        };
        let text;
        let blocks = match &raw["content"] {
            Value::String(s) => {
                text = json!({"type": "text", "text": s});
                std::slice::from_ref(&text)
            }
            other => other.as_array().map(Vec::as_slice).unwrap_or_default(),
        };
        for (n, block) in blocks.iter().enumerate() {
            let part = n.to_string();
            if text_at(block, "/type") != Some("tool_result") {
                self.inner.block(&mut msg, &part, block, block);
            } else if let Some(body) = self.tool_result(block, settled) {
                self.inner.push(&mut msg, &part, body, block);
            } else {
                return false;
            }
        }
        if msg.usage.is_some() {
            let body = Body::text(EventKind::Usage, String::new());
            self.inner.push(&mut msg, "usage", body, raw);
        }
        true
    }

    fn ledger_entry(&self, raw: &Value) -> Option<Value> {
        let id = raw.get("messageId")?;
        let mut mine = self
            .ledger
            .as_array()?
            .iter()
            .filter(|e| e.get("toMessageId") == Some(id));
        let first = mine.next()?;
        let mut sum = [0, 0];
        for entry in std::iter::once(first).chain(mine) {
            for (total, name) in sum.iter_mut().zip(["input", "output"]) {
                *total += token_count(entry["tokens"][name].as_i64());
            }
        }
        Some(json!({
            "model": first["model"],
            "timestamp": first["timestamp"],
            "inputTokens": sum[0],
            "outputTokens": sum[1],
            "cacheReadInputTokens": raw["usage"]["cacheReadInputTokens"],
            "cacheCreationInputTokens": raw["usage"]["cacheCreationInputTokens"],
        }))
    }

    fn tool_result(&self, block: &Value, settled: bool) -> Option<Body> {
        let run = &block["run"];
        let status = text_at(run, "/status");
        let finished = matches!(status, None | Some("done" | "error" | "cancelled"));
        if !finished && !settled {
            return None;
        }
        let result = &run["result"];
        let exit_code = exit_code(&result["exitCode"]);
        let failed = block["is_error"] == true
            || status == Some("error")
            || result["success"] == false
            || exit_code.is_some_and(|n| n != 0);
        let shown = [
            &run["error"]["message"],
            &run["error"],
            &result["output"],
            &result["content"],
            &result["diff"],
            result,
            &block["content"],
        ]
        .into_iter()
        .find(|v| !v.is_null() && v.as_str() != Some(""));
        let content = match (shown, status) {
            (Some(shown), _) => shown.clone(),
            (None, Some("cancelled")) => json!("(cancelled)"),
            (None, _) => Value::Null,
        };
        let id = text_at(block, "/toolUseID").or_else(|| text_at(block, "/tool_use_id"));
        let mut body = self.inner.tool_result(&json!({
            "tool_use_id": id,
            "content": content,
            "is_error": failed,
        }));
        if let Some(call) = &mut body.tool_call {
            call.exit_code = exit_code;
            if !failed && status != Some("done") && run.is_object() {
                call.status = ToolStatus::Unknown;
            }
        }
        Some(body)
    }
}
