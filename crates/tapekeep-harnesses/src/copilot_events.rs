use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tapekeep_schema::{
    EventKind, EventRecord, SessionLink, SessionUpsert, ToolCallRecord, ToolStatus, UsageRecord,
    blake3_hex, derive_event_uid, derive_session_uid, token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::copilot::{HARNESS, bounded_json, describe_failure, short_model_name, touch_files};
use crate::line_log::{Line, RepoLookup, tail_jsonl_file};
use crate::parsers::{
    ParsedBatchFragment, compact_preview, exit_code, parse_timestamp, truncate_chars,
};
use crate::safe_fs::{is_left_out, open_regular_path};
use crate::{DiscoveredSource, HarnessError, PollOutput};

const MAX_TEXT_CHARS: usize = 256 * 1024;
const TOKEN_FIELDS: [&str; 5] = [
    "inputTokens",
    "outputTokens",
    "cacheReadTokens",
    "cacheWriteTokens",
    "reasoningTokens",
];
type Tokens = [i64; 5];

// why: older versions keep each log beside the folders, as `session-state/<id>.jsonl`
pub(crate) fn is_event_log(path: &Path) -> bool {
    let parent = path.parent().and_then(Path::file_name);
    path.file_name().is_some_and(|n| n == "events.jsonl")
        || parent.is_some_and(|p| p == "session-state")
}

pub(crate) fn poll_event_log(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let mut beside = Some(read_beside(&source.path));
    tail_jsonl_file(
        &source.path,
        &source.source_id,
        HARNESS.as_str(),
        prev,
        |log: &mut EventLog, line, repos| {
            if let Some(beside) = beside.take() {
                log.open(namespace, beside, repos);
            }
            log.read_line(line, repos)
        },
    )
}

struct Beside {
    session_id: String,
    title: Option<String>,
    cwd: Option<String>,
}

fn read_beside(path: &Path) -> Beside {
    let folder = path.parent();
    let named_by = if path.file_name().is_some_and(|n| n == "events.jsonl") {
        folder.and_then(Path::file_name)
    } else {
        path.file_stem()
    };
    let about = folder.map(|f| read_flat_yaml(&f.join("workspace.yaml")));
    let mut about = about.unwrap_or_default();
    Beside {
        session_id: named_by
            .and_then(|n| n.to_str())
            .unwrap_or("copilot-session")
            .to_string(),
        title: about.remove("name"),
        cwd: about.remove("cwd"),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct EventLog {
    #[serde(skip)]
    namespace: String,
    session_id: String,
    // why: checkpoints are not scrubbed, so the title and branch stay out of them
    #[serde(skip)]
    title: Option<String>,
    started_at: Option<DateTime<Utc>>,
    parent: Option<String>,
    #[serde(default)]
    is_fork: bool,
    cwd_hash: Option<String>,
    repo_slug: Option<String>,
    #[serde(skip)]
    branch: Option<String>,
    model: Option<String>,
    open_calls: BTreeMap<String, OpenCall>,
    has_usage_records: bool,
    totals: BTreeMap<String, Tokens>,
    #[serde(default)]
    helpers: BTreeMap<String, Helper>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct OpenCall {
    tool: String,
    started: Option<DateTime<Utc>>,
    helper: Option<String>,
}

// why: a sub-agent writes into the log of the session that started it, under its own agentId
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Helper {
    #[serde(skip)]
    title: Option<String>,
    started_at: Option<DateTime<Utc>>,
    started_by: Option<String>,
    call_id: Option<String>,
    model: Option<String>,
}

// why: some model servers number calls from zero in every conversation
fn call_key(helper: Option<&str>, call: &str) -> String {
    format!("{}:{call}", helper.unwrap_or(""))
}

// why: the log of the older session gets a line about the fork too, but that one says "Forked this session into"
fn forked_from(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("Forked from ")?;
    let ids = rest
        .split(" (")
        .skip(1)
        .filter_map(|p| p.split_once(") as "));
    ids.map(|(id, _)| id)
        .find(|id| id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
}

fn helper_id(event: &Value) -> Option<&str> {
    event["agentId"].as_str().filter(|id| !id.is_empty())
}

impl EventLog {
    fn open(&mut self, namespace: &str, beside: Beside, repos: &mut RepoLookup) {
        self.namespace = namespace.to_string();
        if self.session_id.is_empty() {
            self.session_id = beside.session_id;
        }
        self.title = beside.title;
        if let Some(cwd) = beside.cwd {
            self.enter_folder(&cwd, repos);
        }
    }

    fn enter_folder(&mut self, cwd: &str, repos: &mut RepoLookup) {
        self.cwd_hash
            .get_or_insert_with(|| blake3_hex(cwd.as_bytes())[..16].to_string());
        let here = repos.slug(cwd);
        // why: the starting repo names the session, but entering an excluded one holds it all back
        if self.repo_slug.is_none() || is_left_out(here.as_deref()) {
            self.repo_slug = here;
        }
    }

    fn observe(&mut self, event: &Value, repos: &mut RepoLookup) {
        let data = &event["data"];
        let text = |key: &str| data[key].as_str().map(str::to_string);
        let helper = helper_id(event);
        if let Some(id) = helper {
            self.observe_helper(id, event);
        }
        match event["type"].as_str().unwrap_or("") {
            "session.model_change" | "session.title_changed" if helper.is_some() => {}
            "session.start" => {
                if let Some(id) = text("sessionId").filter(|s| !s.is_empty()) {
                    self.session_id = id;
                }
                self.started_at = parse_timestamp(data.get("startTime"));
                self.parent = text("detachedFromSpawningParentSessionId");
                self.observe_folder(&data["context"], repos);
                self.observe_model(&data["selectedModel"]);
            }
            "session.resume" => {
                self.observe_folder(&data["context"], repos);
                self.observe_model(&data["selectedModel"]);
            }
            "session.context_changed" => self.observe_folder(data, repos),
            "session.model_change" => self.observe_model(&data["newModel"]),
            "session.title_changed" => self.title = text("title"),
            "session.usage_record" => self.has_usage_records = true,
            "session.info" if data["infoType"] == "fork" => {
                if let Some(from) = forked_from(data["message"].as_str().unwrap_or("")) {
                    self.is_fork = true;
                    self.parent = Some(from.to_string());
                }
            }
            "tool.execution_start" | "tool.user_requested" => {
                if let (Some(id), Some(tool)) = (text("toolCallId"), text("toolName")) {
                    let call = OpenCall {
                        tool,
                        started: parse_timestamp(event.get("timestamp")),
                        helper: helper.map(str::to_string),
                    };
                    self.open_calls.insert(call_key(helper, &id), call);
                }
            }
            _ => {}
        }
    }

    fn observe_helper(&mut self, id: &str, event: &Value) {
        let data = &event["data"];
        let kind = event["type"].as_str().unwrap_or("");
        let started_by = data["toolCallId"].as_str().and_then(|id| {
            let mut open = self.open_calls.iter();
            let (_, call) =
                open.find(|(key, call)| **key == call_key(call.helper.as_deref(), id))?;
            call.helper.clone()
        });
        let helper = self.helpers.entry(id.to_string()).or_default();
        if helper.started_at.is_none() {
            helper.started_at = parse_timestamp(event.get("timestamp"));
        }
        if kind == "subagent.started" {
            helper.started_by = started_by.filter(|by| by != id);
            helper.call_id = data["toolCallId"].as_str().map(str::to_string);
            helper.title = ["agentDescription", "agentDisplayName", "agentName"]
                .iter()
                .filter_map(|key| data[key].as_str())
                .find(|t| !t.trim().is_empty())
                .map(str::to_string);
        }
        let model = match kind {
            "subagent.started" => &data["model"],
            "session.model_change" => &data["newModel"],
            _ => &Value::Null,
        };
        if let Some(model) = model.as_str() {
            helper.model = Some(short_model_name(model));
        }
    }

    fn session_of(&self, helper: Option<&str>) -> String {
        let id = helper.unwrap_or(&self.session_id);
        derive_session_uid(&self.namespace, HARNESS, id)
    }

    fn observe_folder(&mut self, context: &Value, repos: &mut RepoLookup) {
        if let Some(cwd) = context["cwd"].as_str() {
            self.enter_folder(cwd, repos);
        }
        if let Some(branch) = context["branch"].as_str() {
            self.branch = Some(branch.to_string());
        }
    }

    fn observe_model(&mut self, model: &Value) {
        if let Some(model) = model.as_str() {
            self.model = Some(short_model_name(model));
        }
    }

    fn finish_call(&mut self, event: &Value) -> Option<OpenCall> {
        if event["type"] != "tool.execution_complete" {
            return None;
        }
        let id = event["data"]["toolCallId"].as_str()?;
        self.open_calls.remove(&call_key(helper_id(event), id))
    }

    // why: a fork starts with a copy of the old log, whose tokens are already counted there
    fn is_copied_usage(&self, event: &Value) -> bool {
        let spent_in = event["data"]["usage"]["accounting"]["sourceSessionId"].as_str();
        helper_id(event).is_none() && spent_in.is_some_and(|id| id != self.session_id)
    }

    // why: versions without per-call records only give running totals when the session closes
    fn take_tokens(&mut self, event: &Value) -> Vec<(String, Tokens)> {
        let read = |usage: &Value| TOKEN_FIELDS.map(|k| token_count(usage[k].as_i64()));
        let data = &event["data"];
        match event["type"].as_str() {
            Some("session.usage_record") if self.is_copied_usage(event) => vec![],
            Some("session.usage_record") => {
                let model = data["usage"]["model"].as_str().unwrap_or("unknown");
                vec![(short_model_name(model), read(&data["usage"]))]
            }
            Some("session.shutdown") if !self.has_usage_records => {
                let mut added = Vec::new();
                for (model, metrics) in data["modelMetrics"].as_object().into_iter().flatten() {
                    let now = read(&metrics["usage"]);
                    let before = self.totals.insert(model.clone(), now).unwrap_or_default();
                    let has_grown = now.iter().zip(&before).all(|(n, b)| n >= b);
                    let before = if has_grown { before } else { Tokens::default() };
                    let mut new = now;
                    new.iter_mut().zip(before).for_each(|(n, b)| *n -= b);
                    added.push((short_model_name(model), new));
                }
                added
            }
            _ => vec![],
        }
    }

    fn read_line(
        &mut self,
        line: &Line<'_>,
        repos: &mut RepoLookup,
    ) -> Option<ParsedBatchFragment> {
        let event: Value = serde_json::from_str(line.text).ok()?;
        self.observe(&event, repos);
        let own_time = parse_timestamp(event.get("timestamp"));
        let at = own_time.unwrap_or(line.fallback_time);
        // why: this one gives the tokens of the whole run, which may have begun long before
        let is_total = event["type"] == "session.shutdown";
        let helper_id = helper_id(&event).map(str::to_string);
        let session_uid = self.session_of(helper_id.as_deref());
        let events = self.line_events(&session_uid, line.num, at, event);
        if events.is_empty() {
            return None;
        }
        let mut session = SessionUpsert {
            session_uid: session_uid.clone(),
            harness: HARNESS,
            external_session_id: self.session_id.clone(),
            parent_session_uid: self
                .parent
                .as_deref()
                .map(|p| derive_session_uid(&self.namespace, HARNESS, p)),
            parent_link: self.parent.as_ref().map(|_| match self.is_fork {
                true => SessionLink::Fork,
                false => SessionLink::SubAgent,
            }),
            parent_call_id: None,
            title: self.title.clone(),
            repo_slug: self.repo_slug.clone(),
            git_branch: self.branch.clone(),
            cwd_hash: self.cwd_hash.clone(),
            primary_model: self.model.clone(),
            visibility: None,
            title_from_tool: false,
            started_at: self.started_at.unwrap_or(at),
        };
        if let Some(id) = helper_id {
            let helper = self.helpers.get(&id).cloned().unwrap_or_default();
            session.external_session_id = id;
            // why: a fork begins with a copy of the older log, and the helpers in it belong to that one
            let is_copy = helper
                .started_at
                .zip(self.started_at)
                .is_some_and(|(helper, log)| helper < log);
            session.parent_session_uid = (!is_copy || helper.started_by.is_some())
                .then(|| self.session_of(helper.started_by.as_deref()));
            session.parent_link = Some(SessionLink::SubAgent);
            session.parent_call_id = helper.call_id;
            session.title = helper.title;
            session.primary_model = helper.model.or(session.primary_model);
            session.started_at = helper.started_at.unwrap_or(at);
        }
        Some(ParsedBatchFragment {
            sessions: BTreeMap::from([(session_uid, session)]),
            events,
            is_undated: own_time.is_none() || is_total,
            ..ParsedBatchFragment::default()
        })
    }

    fn line_events(
        &mut self,
        session_uid: &str,
        line_num: i64,
        at: DateTime<Utc>,
        event: Value,
    ) -> Vec<EventRecord> {
        let data = &event["data"];
        let kind = event["type"].as_str().unwrap_or("");
        let id = event["id"].as_str().map_or_else(
            || {
                format!(
                    "{line_num}:{}",
                    &blake3_hex(event.to_string().as_bytes())[..12]
                )
            },
            str::to_string,
        );
        let text = |key: &str| data[key].as_str().unwrap_or("");
        let helper = helper_id(&event);
        let model = data["model"]
            .as_str()
            .map(short_model_name)
            .or_else(|| self.helpers.get(helper?)?.model.clone())
            .or_else(|| self.model.clone());
        let new = |part: i64, event_kind, role: &str, text: &str| EventRecord {
            event_uid: derive_event_uid(session_uid, &format!("copilot:{id}:{part}")),
            session_uid: session_uid.to_string(),
            seq_num: line_num * 8 + part.min(7),
            parent_event_uid: None,
            event_kind,
            role: Some(role.into()),
            model: (role != "user").then(|| model.clone()).flatten(),
            occurred_at: at,
            text_body: truncate_chars(text, MAX_TEXT_CHARS),
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: String::new(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        };

        let mut events = match kind {
            "user.message" => {
                let is_typed = match data["source"].as_str() {
                    None | Some("user") => data["isAutopilotContinuation"] != true,
                    Some(source) => helper.is_some() && source.starts_with("agent-"),
                };
                let (kind, role) = if is_typed {
                    (EventKind::UserMsg, "user")
                } else {
                    (EventKind::Meta, "system")
                };
                vec![new(0, kind, role, text("content"))]
            }
            "assistant.message" => {
                let mut said = Vec::new();
                for (part, kind, field) in [
                    (0, EventKind::Thinking, "reasoningText"),
                    (1, EventKind::AssistantMsg, "content"),
                ] {
                    if !text(field).trim().is_empty() {
                        said.push(new(part, kind, "assistant", text(field)));
                    }
                }
                said
            }
            "assistant.reasoning" => {
                vec![new(0, EventKind::Thinking, "assistant", text("content"))]
            }
            "tool.execution_start" => {
                let name = text("toolName");
                let args = &data["arguments"];
                let shown = format!("{name}({})", compact_preview(args, 512));
                let mut call = new(0, EventKind::ToolCall, "assistant", &shown);
                touch_files(name, args, &mut call.files_touched);
                call.tool_call = Some(tool_record(data, name, ToolStatus::Ok));
                vec![call]
            }
            "tool.execution_complete" => {
                let call = self.finish_call(&event).unwrap_or_else(|| OpenCall {
                    tool: "unknown".to_string(),
                    ..OpenCall::default()
                });
                let exit_code = exit_code(&data["shellExecution"]["exitCode"]);
                let error = &data["error"];
                let status = match error["code"].as_str() {
                    Some("denied" | "rejected") => ToolStatus::Denied,
                    Some("timeout") => ToolStatus::Timeout,
                    _ if data["success"] == false || exit_code.is_some_and(|c| c != 0) => {
                        ToolStatus::Error
                    }
                    _ => ToolStatus::Ok,
                };
                let output = data["result"]["content"]
                    .as_str()
                    .or_else(|| error["message"].as_str())
                    .or_else(|| error.as_str())
                    .unwrap_or("");
                let mut record = tool_record(data, &call.tool, status);
                record.exit_code = exit_code;
                record.duration_ms = call
                    .started
                    .map(|from| (at - from).num_milliseconds().max(0));
                let kind = describe_failure(&mut record, output);
                let mut result = new(0, kind, "tool", output);
                result.tool_call = Some(record);
                vec![result]
            }
            "session.usage_record" | "session.shutdown" => {
                let mut used = Vec::new();
                for (part, (model, tokens)) in (0..).zip(self.take_tokens(&event)) {
                    let [input, output, cache_read, cache_write, reasoning] = tokens;
                    if tokens.iter().sum::<i64>() == 0 {
                        continue;
                    }
                    let mut ev = new(part, EventKind::Usage, "assistant", "");
                    ev.model = Some(model);
                    ev.usage = Some(UsageRecord {
                        dedup_key: format!("copilot:{}:{id}:{part}", self.session_id),
                        input_tokens: (input - cache_read - cache_write).max(0),
                        output_tokens: output,
                        cache_read_tokens: cache_read,
                        cache_write_tokens: cache_write,
                        reasoning_tokens: reasoning,
                    });
                    used.push(ev);
                }
                used
            }
            "session.error" => vec![new(0, EventKind::Error, "system", text("message"))],
            "session.warning" | "session.info" | "system.notification" => {
                let said = [text("message"), text("content")].join("");
                vec![new(0, EventKind::Meta, "system", &said)]
            }
            "session.compaction_complete" => {
                let said = format!("Conversation summarised.\n{}", text("summaryContent"));
                vec![new(0, EventKind::Meta, "system", said.trim_end())]
            }
            "session.start"
            | "session.resume"
            | "session.model_change"
            | "session.handoff"
            | "session.snapshot_rewind"
            | "session.task_complete"
            | "session.plan_changed"
            | "subagent.started"
            | "subagent.completed"
            | "subagent.failed"
            | "skill.invoked"
            | "abort" => vec![new(0, EventKind::Meta, "system", kind)],
            _ => vec![],
        };
        if let Some(first) = events.first_mut() {
            first.raw_verbatim_json = bounded_json(event);
        }
        for rest in events.iter_mut().skip(1) {
            rest.raw_verbatim_json = serde_json::json!({"part_of": id}).to_string();
        }
        events
    }
}

fn tool_record(data: &Value, name: &str, status: ToolStatus) -> ToolCallRecord {
    ToolCallRecord {
        started_session_uid: None,
        call_id: data["toolCallId"].as_str().map(str::to_string),
        tool_name: name.to_string(),
        status,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    }
}

fn read_flat_yaml(path: &Path) -> BTreeMap<String, String> {
    let mut raw = String::new();
    if let Ok((mut file, _)) = open_regular_path(path, 256 * 1024) {
        let _ = file.read_to_string(&mut raw);
    }
    raw.lines()
        .filter_map(|line| line.split_once(": "))
        .filter_map(|(key, value)| {
            let value = value.trim();
            let value = match value.chars().next()? {
                '"' => serde_json::from_str(value).ok()?,
                '\'' => value.trim_matches('\'').replace("''", "'"),
                '|' | '>' | '{' | '[' => return None,
                _ => value.to_string(),
            };
            Some((key.to_string(), value))
        })
        .collect()
}
