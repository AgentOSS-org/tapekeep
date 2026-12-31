pub mod parquet_writer;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_store::{SessionDetail, StoredEvent};
use thiserror::Error;

use crate::parquet_writer::{ColumnData, write_parquet_table};

const PRIOR_CONTEXT_MAX_STEPS: usize = 8;
const RECOVERY_MAX_STEPS: usize = 12;
const TASK_COMPLETION_MAX_STEPS: usize = 24;
// why: the readers for Claude Code and Codex keep only this much of a tool's output as text
const READER_KEEPS_CHARS: usize = 512;
// why: one output can stand in the context of 20 cases, so only its own case holds it whole
const STEP_TEXT_MAX_CHARS: usize = 2_000;
const SHORT_OUTPUT_MAX_CHARS: usize = 2_000;
const SHORT_STEP_TEXT_MAX_CHARS: usize = 500;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("unknown export format '{0}'")]
    UnknownFormat(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportFormat {
    Jsonl,
    Parquet,
    ChatOpenAi,
    ChatAnthropic,
    EvalCases,
    RawBundle,
}

impl ExportFormat {
    pub fn parse_str(s: &str) -> Result<Self, ExportError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "jsonl" => Ok(Self::Jsonl),
            "parquet" => Ok(Self::Parquet),
            "chat-openai" | "openai-chat" | "openai" => Ok(Self::ChatOpenAi),
            "chat-anthropic" | "anthropic-chat" | "anthropic" => Ok(Self::ChatAnthropic),
            "eval-cases" | "eval-jsonl" | "evals" => Ok(Self::EvalCases),
            "raw-bundle" | "raw" => Ok(Self::RawBundle),
            other => Err(ExportError::UnknownFormat(other.to_string())),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Parquet => "parquet",
            Self::ChatOpenAi => "chat-openai",
            Self::ChatAnthropic => "chat-anthropic",
            Self::EvalCases => "eval-cases",
            Self::RawBundle => "raw-bundle",
        }
    }

    // why: only these formats give the same file when sessions are exported one by one and joined
    pub fn is_line_based(&self) -> bool {
        !matches!(self, Self::Parquet | Self::RawBundle)
    }

    pub fn content_type(&self) -> &'static str {
        match self {
            Self::Jsonl | Self::ChatOpenAi | Self::ChatAnthropic | Self::EvalCases => {
                "application/x-ndjson; charset=utf-8"
            }
            Self::Parquet => "application/vnd.apache.parquet",
            Self::RawBundle => "application/zstd",
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            Self::Jsonl | Self::ChatOpenAi | Self::ChatAnthropic | Self::EvalCases => "jsonl",
            Self::Parquet => "parquet",
            Self::RawBundle => "tar.zst",
        }
    }

    pub fn filename_stem(&self) -> &'static str {
        match self {
            Self::Jsonl | Self::Parquet => "traces",
            Self::ChatOpenAi => "chat-openai",
            Self::ChatAnthropic => "chat-anthropic",
            Self::EvalCases => "eval-cases",
            Self::RawBundle => "raw-bundle",
        }
    }
}

pub fn export_sessions<W: Write>(
    details: &[SessionDetail],
    format: ExportFormat,
    writer: &mut W,
) -> Result<usize, ExportError> {
    match format {
        ExportFormat::Jsonl => write_jsonl(details, writer),
        ExportFormat::Parquet => write_parquet(details, writer),
        ExportFormat::ChatOpenAi => write_chat_openai(details, writer),
        ExportFormat::ChatAnthropic => write_chat_anthropic(details, writer),
        ExportFormat::EvalCases => {
            write_eval_cases(details, usize::MAX, STEP_TEXT_MAX_CHARS, writer)
        }
        ExportFormat::RawBundle => write_raw_tar_zst(details, writer),
    }
}

fn write_jsonl<W: Write>(details: &[SessionDetail], writer: &mut W) -> Result<usize, ExportError> {
    let mut rows = 0usize;
    for detail in details {
        let vis = detail.session.visibility.as_str();
        for ev in &detail.events {
            let obj = json!({
                "session_uid": detail.session.session_uid,
                "external_session_id": detail.session.external_session_id,
                "parent_session_uid": detail.session.parent_session_uid,
                "parent_link": detail.session.parent_link,
                "title": detail.session.title,
                "harness": detail.session.harness,
                "repo_slug": detail.session.repo_slug,
                "git_branch": detail.session.git_branch,
                "actor_handle": detail.session.actor_handle,
                "visibility": vis,
                "model": ev.model.as_deref().or(detail.session.primary_model.as_deref()),
                "event_uid": ev.event_uid,
                "parent_event_uid": ev.parent_event_uid,
                "seq_num": ev.seq_num,
                "event_kind": ev.event_kind,
                "role": ev.role,
                "occurred_at": ev.occurred_at,
                "text_body": ev.text_body,
                "tool_name": ev.tool_name,
                "tool_status": ev.tool_status,
                "error_summary": ev.error_summary,
                "redaction_count": ev.redaction_count,
                "redactor_version": detail.session.redactor_version,
                "ruleset_sha256": detail.session.ruleset_sha256,
                "raw_verbatim_json": ev.raw_verbatim_json,
            });
            writeln!(writer, "{}", serde_json::to_string(&obj)?)?;
            rows += 1;
        }
    }
    Ok(rows)
}

fn write_parquet<W: Write>(
    details: &[SessionDetail],
    writer: &mut W,
) -> Result<usize, ExportError> {
    let mut session_uids = Vec::new();
    let mut external_ids = Vec::new();
    let mut parent_uids = Vec::new();
    let mut parent_links = Vec::new();
    let mut titles = Vec::new();
    let mut harnesses = Vec::new();
    let mut repos = Vec::new();
    let mut branches = Vec::new();
    let mut actors = Vec::new();
    let mut visibilities = Vec::new();
    let mut models = Vec::new();
    let mut event_uids = Vec::new();
    let mut parent_event_uids = Vec::new();
    let mut seq_nums = Vec::new();
    let mut kinds = Vec::new();
    let mut roles = Vec::new();
    let mut occurred = Vec::new();
    let mut tool_names = Vec::new();
    let mut tool_statuses = Vec::new();
    let mut error_summaries = Vec::new();
    let mut texts = Vec::new();
    let mut redactions = Vec::new();
    let mut input_tokens = Vec::new();
    let mut output_tokens = Vec::new();
    let mut cache_read_tokens = Vec::new();

    for d in details {
        let repo = d.session.repo_slug.as_deref().unwrap_or("");
        let branch = d.session.git_branch.as_deref().unwrap_or("");
        let vis = d.session.visibility.as_str();
        let parent = d.session.parent_session_uid.as_deref().unwrap_or("");
        let link = d.session.parent_link.map_or("", |l| l.as_str());
        for ev in &d.events {
            let model = ev
                .model
                .as_deref()
                .or(d.session.primary_model.as_deref())
                .unwrap_or("");
            session_uids.push(d.session.session_uid.as_str());
            external_ids.push(d.session.external_session_id.as_str());
            parent_uids.push(parent);
            parent_links.push(link);
            titles.push(d.session.title.as_str());
            harnesses.push(d.session.harness.as_str());
            repos.push(repo);
            branches.push(branch);
            actors.push(d.session.actor_handle.as_str());
            visibilities.push(vis);
            models.push(model);
            event_uids.push(ev.event_uid.as_str());
            parent_event_uids.push(ev.parent_event_uid.as_deref().unwrap_or(""));
            seq_nums.push(ev.seq_num);
            kinds.push(ev.event_kind.as_str());
            roles.push(ev.role.as_deref().unwrap_or(""));
            occurred.push(ev.occurred_at.as_str());
            tool_names.push(ev.tool_name.as_deref().unwrap_or(""));
            tool_statuses.push(ev.tool_status.as_deref().unwrap_or(""));
            error_summaries.push(ev.error_summary.as_deref().unwrap_or(""));
            texts.push(ev.text_body.as_str());
            redactions.push(ev.redaction_count);
            input_tokens.push(d.session.input_tokens);
            output_tokens.push(d.session.output_tokens);
            cache_read_tokens.push(d.session.cache_read_tokens);
        }
    }

    let row_count = event_uids.len();
    let cols = [
        ColumnData::Utf8 {
            name: "session_uid",
            values: session_uids,
        },
        ColumnData::Utf8 {
            name: "external_session_id",
            values: external_ids,
        },
        ColumnData::Utf8 {
            name: "parent_session_uid",
            values: parent_uids,
        },
        ColumnData::Utf8 {
            name: "parent_link",
            values: parent_links,
        },
        ColumnData::Utf8 {
            name: "title",
            values: titles,
        },
        ColumnData::Utf8 {
            name: "harness",
            values: harnesses,
        },
        ColumnData::Utf8 {
            name: "repo_slug",
            values: repos,
        },
        ColumnData::Utf8 {
            name: "git_branch",
            values: branches,
        },
        ColumnData::Utf8 {
            name: "actor_handle",
            values: actors,
        },
        ColumnData::Utf8 {
            name: "visibility",
            values: visibilities,
        },
        ColumnData::Utf8 {
            name: "model",
            values: models,
        },
        ColumnData::Utf8 {
            name: "event_uid",
            values: event_uids,
        },
        ColumnData::Utf8 {
            name: "parent_event_uid",
            values: parent_event_uids,
        },
        ColumnData::Int64 {
            name: "seq_num",
            values: seq_nums,
        },
        ColumnData::Utf8 {
            name: "event_kind",
            values: kinds,
        },
        ColumnData::Utf8 {
            name: "role",
            values: roles,
        },
        ColumnData::Utf8 {
            name: "occurred_at",
            values: occurred,
        },
        ColumnData::Utf8 {
            name: "tool_name",
            values: tool_names,
        },
        ColumnData::Utf8 {
            name: "tool_status",
            values: tool_statuses,
        },
        ColumnData::Utf8 {
            name: "error_summary",
            values: error_summaries,
        },
        ColumnData::Utf8 {
            name: "text_body",
            values: texts,
        },
        ColumnData::Int64 {
            name: "redaction_count",
            values: redactions,
        },
        ColumnData::Int64 {
            name: "session_input_tokens",
            values: input_tokens,
        },
        ColumnData::Int64 {
            name: "session_output_tokens",
            values: output_tokens,
        },
        ColumnData::Int64 {
            name: "session_cache_read_tokens",
            values: cache_read_tokens,
        },
    ];
    write_parquet_table(writer, &cols)?;
    Ok(row_count)
}

fn parse_raw_json(ev: &StoredEvent) -> Option<Value> {
    ev.raw_verbatim_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
}

const COMMAND_KEYS: [&str; 7] = [
    "command",
    "cmd",
    "path",
    "file_path",
    "query",
    "pattern",
    "input",
];

#[derive(Debug, Clone, PartialEq)]
struct RawToolCall {
    id: Option<String>,
    name: Option<String>,
    input: Value,
}

#[derive(Debug, Clone, PartialEq)]
struct RawToolResult {
    call_id: Option<String>,
    text: String,
    is_error: bool,
}

fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn object_input(v: &Value) -> Value {
    match v {
        Value::Object(_) => v.clone(),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) if parsed.is_object() => parsed,
            _ => json!({ "input": s }),
        },
        other => json!({ "input": other }),
    }
}

fn content_blocks(raw: &Value) -> &[Value] {
    raw.get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn block_type(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or("")
}

fn text_blocks(raw: Option<&Value>) -> Vec<String> {
    raw.map(content_blocks)
        .unwrap_or_default()
        .iter()
        .filter(|b| block_type(b) == "text")
        .filter_map(|b| str_field(b, &["text"]))
        .collect()
}

fn plain_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p.get("text").and_then(Value::as_str) {
                Some(t) => t.to_string(),
                None => format!("[{}]", block_type(p)),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn raw_tool_calls(raw: &Value) -> Vec<RawToolCall> {
    let from_blocks: Vec<RawToolCall> = content_blocks(raw)
        .iter()
        .filter(|b| matches!(block_type(b), "tool_use" | "toolCall"))
        .map(|b| RawToolCall {
            id: str_field(b, &["id"]),
            name: str_field(b, &["name"]),
            input: b
                .get("input")
                .or_else(|| b.get("arguments"))
                .map_or_else(|| json!({}), object_input),
        })
        .collect();
    if !from_blocks.is_empty() {
        return from_blocks;
    }
    raw.get("payload")
        .filter(|p| matches!(block_type(p), "function_call" | "custom_tool_call"))
        .map(|p| RawToolCall {
            id: str_field(p, &["call_id"]),
            name: str_field(p, &["name"]),
            input: p
                .get("arguments")
                .or_else(|| p.get("input"))
                .map_or_else(|| json!({}), object_input),
        })
        .or_else(|| imported_call(raw))
        .into_iter()
        .collect()
}

fn imported_call(raw: &Value) -> Option<RawToolCall> {
    let is_call = |b: &&Value| matches!(block_type(b), "tool_use" | "tool_call");
    let in_content = raw
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| blocks.iter().find(is_call));
    // why: a line with several calls is stored with its first call only, and each other call has an event of its own
    let in_list = || {
        [Some(raw), raw.get("message")]
            .into_iter()
            .flatten()
            .find_map(|m| m.get("tool_calls")?.as_array()?.first())
    };
    if let Some(call) = in_content.or_else(in_list) {
        return one_call(call);
    }
    let has = |key: &str| raw.get(key).is_some();
    let is_itself_a_call = is_call(&raw)
        || raw.get("function").is_some_and(Value::is_object)
        || (has("name") && (has("input") || has("arguments")));
    is_itself_a_call.then(|| one_call(raw)).flatten()
}

fn one_call(call: &Value) -> Option<RawToolCall> {
    let inner = call
        .get("function")
        .filter(|f| f.is_object())
        .unwrap_or(call);
    let input = inner.get("arguments").or_else(|| inner.get("input"));
    if input.is_none() && inner.get("args").is_some() {
        return None;
    }
    Some(RawToolCall {
        id: str_field(call, &["id"]),
        name: str_field(inner, &["name"]),
        input: input
            .filter(|v| !v.is_null())
            .map_or_else(|| json!({}), object_input),
    })
}

fn raw_tool_results(raw: &Value) -> Vec<RawToolResult> {
    let from_blocks: Vec<RawToolResult> = content_blocks(raw)
        .iter()
        .filter(|b| block_type(b) == "tool_result")
        .map(|b| RawToolResult {
            call_id: str_field(b, &["tool_use_id"]),
            text: b.get("content").map(plain_text).unwrap_or_default(),
            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        })
        .collect();
    if !from_blocks.is_empty() {
        return from_blocks;
    }
    raw.get("payload")
        .filter(|p| {
            matches!(
                block_type(p),
                "function_call_output" | "custom_tool_call_output"
            )
        })
        .map(|p| RawToolResult {
            call_id: str_field(p, &["call_id"]),
            text: p.get("output").map(plain_text).unwrap_or_default(),
            is_error: false,
        })
        .into_iter()
        .collect()
}

fn command_from_input(input: &Value) -> Option<String> {
    let obj = input.as_object()?;
    COMMAND_KEYS.iter().find_map(|key| {
        let text = match obj.get(*key)? {
            Value::String(s) => s.trim().to_string(),
            Value::Array(parts) => parts
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()?
                .join(" "),
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    })
}

fn raw_exit_code(raw: Option<&Value>, output: &str) -> Option<i64> {
    raw.and_then(|r| r.get("exit_code").or_else(|| r.get("exitCode")))
        .and_then(Value::as_i64)
        .or_else(|| {
            output
                .strip_prefix("Exit code ")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

fn tool_arguments_value(ev: &StoredEvent, raw: Option<&Value>) -> Value {
    if let Some(obj) = raw.and_then(Value::as_object) {
        if let Some(args) = obj.get("arguments").or_else(|| obj.get("input"))
            && args.is_object()
        {
            return args.clone();
        }
        let mut extracted = serde_json::Map::new();
        for key in ["command", "cmd", "path", "query", "pattern", "lines"] {
            if let Some(v) = obj.get(key) {
                extracted.insert(key.to_string(), v.clone());
            }
        }
        if !extracted.is_empty() {
            return Value::Object(extracted);
        }
    }
    json!({ "summary": ev.text_body })
}

fn tool_label(ev: &StoredEvent) -> String {
    match ev.tool_name.as_deref() {
        None | Some("" | "tool_result" | "function_call_output") => "tool".into(),
        Some(name) => name.to_string(),
    }
}

fn is_tool_result(ev: &StoredEvent) -> bool {
    ev.event_kind == "tool_result" || (ev.event_kind == "error" && ev.tool_name.is_some())
}

#[derive(Debug, Clone, PartialEq)]
enum ChatStep {
    User(String),
    Assistant(String),
    Call {
        id: String,
        name: String,
        input: Value,
    },
    Result {
        id: String,
        text: String,
        is_error: bool,
    },
}

fn chat_steps(events: &[StoredEvent]) -> Vec<ChatStep> {
    let mut steps = Vec::with_capacity(events.len());
    let mut open_calls: Vec<String> = Vec::new();
    for ev in events {
        match ev.event_kind.as_str() {
            "user_msg" => steps.push(ChatStep::User(ev.text_body.clone())),
            "assistant_msg" => steps.push(ChatStep::Assistant(ev.text_body.clone())),
            "tool_call" => {
                let raw = parse_raw_json(ev);
                let mut calls = raw.as_ref().map(raw_tool_calls).unwrap_or_default();
                if calls.is_empty() {
                    calls.push(RawToolCall {
                        id: None,
                        name: None,
                        input: tool_arguments_value(ev, raw.as_ref()),
                    });
                }
                steps.extend(
                    text_blocks(raw.as_ref())
                        .into_iter()
                        .map(ChatStep::Assistant),
                );
                for (i, call) in calls.into_iter().enumerate() {
                    let id = call
                        .id
                        .unwrap_or_else(|| format!("call_{}_{i}", ev.seq_num));
                    open_calls.push(id.clone());
                    steps.push(ChatStep::Call {
                        id,
                        name: call.name.unwrap_or_else(|| tool_label(ev)),
                        input: call.input,
                    });
                }
            }
            _ if is_tool_result(ev) => {
                let raw = parse_raw_json(ev);
                let mut results = raw.as_ref().map(raw_tool_results).unwrap_or_default();
                let notes = if results.is_empty() {
                    Vec::new()
                } else {
                    text_blocks(raw.as_ref())
                };
                let failed = is_error_event(ev);
                if let [only] = results.as_mut_slice() {
                    only.is_error |= failed;
                }
                if results.is_empty() {
                    results.push(RawToolResult {
                        call_id: None,
                        text: ev.text_body.clone(),
                        is_error: failed,
                    });
                }
                for (i, result) in results.into_iter().enumerate() {
                    let place_of = |id: &str| open_calls.iter().position(|o| o == id);
                    let open = match &result.call_id {
                        Some(id) => place_of(id),
                        None => raw
                            .as_ref()
                            .and_then(|r| str_field(r, &["tool_call_id", "tool_use_id"]))
                            .and_then(|id| place_of(&id))
                            .or_else(|| (!open_calls.is_empty()).then_some(0)),
                    };
                    let id = match open {
                        Some(pos) => open_calls.remove(pos),
                        None => {
                            let id = result
                                .call_id
                                .unwrap_or_else(|| format!("call_{}_{i}", ev.seq_num));
                            steps.push(ChatStep::Call {
                                id: id.clone(),
                                name: tool_label(ev),
                                input: tool_arguments_value(ev, raw.as_ref()),
                            });
                            id
                        }
                    };
                    steps.push(ChatStep::Result {
                        id,
                        text: result.text,
                        is_error: result.is_error,
                    });
                }
                steps.extend(notes.into_iter().map(ChatStep::User));
            }
            _ => {}
        }
    }
    steps
}

fn unique_file_paths(files_touched: &[(String, String)]) -> Vec<&str> {
    let mut out = Vec::with_capacity(files_touched.len());
    for (p, _) in files_touched {
        if !out.contains(&p.as_str()) {
            out.push(p.as_str());
        }
    }
    out
}

fn write_chat_openai<W: Write>(
    details: &[SessionDetail],
    writer: &mut W,
) -> Result<usize, ExportError> {
    let mut count = 0usize;
    for d in details {
        let mut messages: Vec<Value> = Vec::new();
        let mut last_was_call = false;

        for step in chat_steps(&d.events) {
            let is_call = matches!(step, ChatStep::Call { .. });
            match step {
                ChatStep::User(text) => {
                    messages.push(json!({ "role": "user", "content": text }));
                }
                ChatStep::Assistant(text) => {
                    messages.push(json!({ "role": "assistant", "content": text }));
                }
                ChatStep::Call { id, name, input } => {
                    let call = json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&input)?,
                        }
                    });
                    if last_was_call
                        && let Some(calls) = messages
                            .last_mut()
                            .and_then(|m| m.get_mut("tool_calls"))
                            .and_then(Value::as_array_mut)
                    {
                        calls.push(call);
                    } else {
                        messages.push(json!({
                            "role": "assistant",
                            "content": Value::Null,
                            "tool_calls": [call],
                        }));
                    }
                }
                ChatStep::Result { id, text, .. } => {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": text,
                    }));
                }
            }
            last_was_call = is_call;
        }

        if messages.is_empty() {
            continue;
        }
        let files = unique_file_paths(&d.files_touched);
        let line = json!({
            "messages": messages,
            "metadata": {
                "session_uid": d.session.session_uid,
                "parent_session_uid": d.session.parent_session_uid,
                "parent_link": d.session.parent_link,
                "external_session_id": d.session.external_session_id,
                "title": d.session.title,
                "actor_handle": d.session.actor_handle,
                "harness": d.session.harness,
                "repo_slug": d.session.repo_slug,
                "git_branch": d.session.git_branch,
                "model": d.session.primary_model,
                "files_touched": files,
                "redactor_version": d.session.redactor_version,
                "ruleset_sha256": d.session.ruleset_sha256,
            }
        });
        writeln!(writer, "{}", serde_json::to_string(&line)?)?;
        count += 1;
    }
    Ok(count)
}

fn push_anthropic_block(messages: &mut Vec<Value>, role: &str, block: Value) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        arr.push(block);
        return;
    }
    messages.push(json!({
        "role": role,
        "content": [block],
    }));
}

fn write_chat_anthropic<W: Write>(
    details: &[SessionDetail],
    writer: &mut W,
) -> Result<usize, ExportError> {
    let mut count = 0usize;
    for d in details {
        let mut messages: Vec<Value> = Vec::new();

        for step in chat_steps(&d.events) {
            let (role, block) = match step {
                ChatStep::User(text) => ("user", json!({ "type": "text", "text": text })),
                ChatStep::Assistant(text) => ("assistant", json!({ "type": "text", "text": text })),
                ChatStep::Call { id, name, input } => (
                    "assistant",
                    json!({ "type": "tool_use", "id": id, "name": name, "input": input }),
                ),
                ChatStep::Result { id, text, is_error } => (
                    "user",
                    json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": text,
                        "is_error": is_error,
                    }),
                ),
            };
            push_anthropic_block(&mut messages, role, block);
        }

        if messages.is_empty() {
            continue;
        }
        let files = unique_file_paths(&d.files_touched);
        let line = json!({
            "model": d.session.primary_model,
            "messages": messages,
            "metadata": {
                "source_session_uid": d.session.session_uid,
                "parent_session_uid": d.session.parent_session_uid,
                "parent_link": d.session.parent_link,
                "external_session_id": d.session.external_session_id,
                "title": d.session.title,
                "actor_handle": d.session.actor_handle,
                "harness": d.session.harness,
                "repo_slug": d.session.repo_slug,
                "git_branch": d.session.git_branch,
                "files_touched": files,
                "ruleset_sha256": d.session.ruleset_sha256,
            }
        });
        writeln!(writer, "{}", serde_json::to_string(&line)?)?;
        count += 1;
    }
    Ok(count)
}

fn is_error_event(ev: &StoredEvent) -> bool {
    ev.tool_status.as_deref().is_some_and(|s| s != "ok") || ev.event_kind == "error"
}

fn reader_cuts(ev: &StoredEvent, harness: &str) -> bool {
    matches!(harness, "claude-code" | "codex") && is_tool_result(ev)
}

fn whole_text<'a>(ev: &'a StoredEvent, harness: &str, raw: Option<&Value>) -> Cow<'a, str> {
    let may_be_cut =
        reader_cuts(ev, harness) && ev.text_body.chars().nth(READER_KEEPS_CHARS).is_some();
    let Some(raw) = raw.filter(|_| may_be_cut) else {
        return Cow::Borrowed(&ev.text_body);
    };
    let mut parts: Vec<String> = content_blocks(raw)
        .iter()
        .filter_map(|b| match block_type(b) {
            "tool_result" => b.get("content").map(plain_text),
            "text" => str_field(b, &["text"]),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        parts.extend(raw_tool_results(raw).into_iter().map(|r| r.text));
    }
    let whole = parts.join("\n");
    if whole.is_empty() {
        Cow::Borrowed(&ev.text_body)
    } else {
        Cow::Owned(whole)
    }
}

fn both_ends(text: Cow<'_, str>, max_chars: usize) -> Cow<'_, str> {
    // why: borrowed text is what the archive itself holds, and tools may keep more than the limit there
    let Cow::Owned(whole) = &text else {
        return text;
    };
    let count = whole.chars().count();
    if count <= max_chars {
        return text;
    }
    let half = max_chars / 2;
    let byte_at = |n: usize| {
        whole
            .char_indices()
            .nth(n)
            .map_or(whole.len(), |(at, _)| at)
    };
    let (start, end) = (&whole[..byte_at(half)], &whole[byte_at(count - half)..]);
    let left_out = count - 2 * half;
    Cow::Owned(format!(
        "{start}\n[Tapekeep: {left_out} characters left out here]\n{end}"
    ))
}

// why: a summary that ends in … or in a hidden secret was cut there, and the error usually stands at the end
fn observed_error<'a>(ev: &'a StoredEvent, harness: &str, text: &'a str) -> &'a str {
    let is_start_of_text = |summary: &str| {
        let before_mark = || {
            let (start, mark) = summary.rsplit_once("[REDACTED:")?;
            mark.ends_with(']').then_some(start)
        };
        let start = summary.strip_suffix('…').or_else(before_mark);
        reader_cuts(ev, harness) || start.is_some_and(|s| text.starts_with(s))
    };
    match ev.error_summary.as_deref() {
        Some(summary) if !is_start_of_text(summary) => summary,
        _ => text,
    }
}

struct ToolFacts<'a> {
    name: Option<String>,
    command: Option<String>,
    exit_code: Option<i64>,
    text: Cow<'a, str>,
}

fn tool_facts(detail: &SessionDetail, text_max_chars: usize) -> Vec<ToolFacts<'_>> {
    let mut calls: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    detail
        .events
        .iter()
        .map(|ev| {
            let raw = parse_raw_json(ev);
            let whole = whole_text(ev, &detail.session.harness, raw.as_ref());
            let mut facts = ToolFacts {
                name: ev.tool_name.clone(),
                command: raw.as_ref().and_then(command_from_input),
                exit_code: raw_exit_code(raw.as_ref(), &ev.text_body),
                text: both_ends(whole, text_max_chars),
            };
            let Some(raw) = raw else {
                return facts;
            };
            for (i, call) in raw_tool_calls(&raw).into_iter().enumerate() {
                let command = command_from_input(&call.input);
                // why: an imported line can say something and call a tool, and what it says is no tool step
                if i == 0 && !matches!(ev.event_kind.as_str(), "assistant_msg" | "thinking") {
                    facts.name = call.name.clone().or(facts.name);
                    facts.command = command.clone();
                }
                if let Some(id) = call.id {
                    calls.insert(id, (call.name, command));
                }
            }
            let results = raw_tool_results(&raw);
            if let Some((name, command)) = results
                .iter()
                .find(|r| r.is_error)
                .or_else(|| results.first())
                .and_then(|r| calls.get(r.call_id.as_deref()?))
            {
                facts.name = name.clone().or(facts.name);
                facts.command.clone_from(command);
            }
            facts
        })
        .collect()
}

fn compact_step(ev: &StoredEvent, facts: &ToolFacts<'_>) -> Value {
    json!({
        "seq_num": ev.seq_num,
        "event_kind": ev.event_kind,
        "role": ev.role,
        "tool_name": facts.name,
        "tool_status": ev.tool_status,
        "command": facts.command,
        "exit_code": facts.exit_code,
        "error_summary": ev.error_summary,
        "text": facts.text,
        "redaction_count": ev.redaction_count,
    })
}

// why: an MCP answer has limited room, so of a long output it gets the start and the end
pub fn export_short_eval_cases<W: Write>(
    details: &[SessionDetail],
    writer: &mut W,
) -> Result<usize, ExportError> {
    write_eval_cases(
        details,
        SHORT_OUTPUT_MAX_CHARS,
        SHORT_STEP_TEXT_MAX_CHARS,
        writer,
    )
}

fn write_eval_cases<W: Write>(
    details: &[SessionDetail],
    output_max_chars: usize,
    step_text_max_chars: usize,
    writer: &mut W,
) -> Result<usize, ExportError> {
    let mut cases = 0usize;
    for d in details {
        if d.events.is_empty() {
            continue;
        }
        let initial_prompt = d
            .events
            .iter()
            .find(|e| e.event_kind == "user_msg")
            .map(|e| e.text_body.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(d.session.title.as_str());
        let files = unique_file_paths(&d.files_touched);
        let file_ops: Vec<Value> = d
            .files_touched
            .iter()
            .map(|(path, op)| json!({ "path": path, "op": op }))
            .collect();
        let hidden = d.events.iter().map(|e| e.redaction_count);
        let total_redactions = hidden.fold(0, i64::saturating_add);
        let session_metrics = json!({
            "event_count": d.session.event_count,
            "tool_call_count": d.session.tool_call_count,
            "error_count": d.session.error_count,
            "input_tokens": d.session.input_tokens,
            "output_tokens": d.session.output_tokens,
            "cache_read_tokens": d.session.cache_read_tokens,
            "redaction_count": total_redactions,
        });
        let redaction_proof = json!({
            "redactor_version": d.session.redactor_version,
            "ruleset_sha256": d.session.ruleset_sha256,
            "client_redacted": true,
        });

        let facts = tool_facts(d, step_text_max_chars);
        let error_indices: Vec<usize> = d
            .events
            .iter()
            .enumerate()
            .filter_map(|(i, ev)| is_error_event(ev).then_some(i))
            .collect();

        if error_indices.is_empty() {
            let final_resolution = d
                .events
                .iter()
                .rev()
                .find(|e| e.event_kind == "assistant_msg")
                .map(|e| e.text_body.as_str());
            let tool_steps: Vec<Value> = d
                .events
                .iter()
                .zip(&facts)
                .take(TASK_COMPLETION_MAX_STEPS)
                .map(|(e, f)| compact_step(e, f))
                .collect();
            let eval_case = json!({
                "schema": "tapekeep.eval_case.v1",
                "case_id": format!("tkeval_{}_task", d.session.session_uid),
                "case_type": "task_completion",
                "session_uid": d.session.session_uid,
                "external_session_id": d.session.external_session_id,
                "title": d.session.title,
                "actor_handle": d.session.actor_handle,
                "harness": d.session.harness,
                "model": d.session.primary_model,
                "repo_slug": d.session.repo_slug,
                "git_branch": d.session.git_branch,
                "input": initial_prompt,
                "observed_tool": Value::Null,
                "observed_error": Value::Null,
                "tool_steps": tool_steps,
                "final_resolution": final_resolution,
                "outcome": "completed",
                "files_touched": files,
                "file_operations": file_ops,
                "session_metrics": session_metrics,
                "redaction_proof": redaction_proof,
            });
            writeln!(writer, "{}", serde_json::to_string(&eval_case)?)?;
            cases += 1;
            continue;
        }

        for idx in error_indices {
            let ev = &d.events[idx];
            let prior_start = idx.saturating_sub(PRIOR_CONTEXT_MAX_STEPS);
            let prior_context: Vec<Value> = d.events[prior_start..idx]
                .iter()
                .zip(&facts[prior_start..idx])
                .map(|(e, f)| compact_step(e, f))
                .collect();
            let after = &d.events[(idx + 1)..];
            let after_facts = &facts[(idx + 1)..];
            let recovery_steps: Vec<Value> = after
                .iter()
                .zip(after_facts)
                .take(RECOVERY_MAX_STEPS)
                .map(|(e, f)| compact_step(e, f))
                .collect();
            let final_resolution = after
                .iter()
                .rev()
                .find(|e| e.event_kind == "assistant_msg")
                .map(|e| e.text_body.as_str());
            let recovered = after.iter().any(|e| e.tool_status.as_deref() == Some("ok"))
                || (final_resolution.is_some()
                    && !after
                        .iter()
                        .zip(after_facts)
                        .any(|(e, f)| is_error_event(e) && f.name == facts[idx].name));
            let outcome = if recovered { "recovered" } else { "unresolved" };
            let raw = parse_raw_json(ev);
            let output = whole_text(ev, &d.session.harness, raw.as_ref());

            let eval_case = json!({
                "schema": "tapekeep.eval_case.v1",
                "case_id": format!("tkeval_{}", ev.event_uid),
                "case_type": "failure_recovery",
                "session_uid": d.session.session_uid,
                "external_session_id": d.session.external_session_id,
                "title": d.session.title,
                "actor_handle": d.session.actor_handle,
                "harness": d.session.harness,
                "model": ev.model.as_deref().or(d.session.primary_model.as_deref()),
                "repo_slug": d.session.repo_slug,
                "git_branch": d.session.git_branch,
                "input": initial_prompt,
                "prior_context": prior_context,
                "failing_seq_num": ev.seq_num,
                "observed_tool": facts[idx].name,
                "observed_command": facts[idx].command,
                "observed_exit_code": facts[idx].exit_code,
                "observed_error": observed_error(ev, &d.session.harness, &facts[idx].text),
                "failing_output": both_ends(output, output_max_chars),
                "recovery_steps": recovery_steps,
                "final_resolution": final_resolution,
                "outcome": outcome,
                "files_touched": files,
                "file_operations": file_ops,
                "session_metrics": session_metrics,
                "redaction_proof": redaction_proof,
            });
            writeln!(writer, "{}", serde_json::to_string(&eval_case)?)?;
            cases += 1;
        }
    }
    Ok(cases)
}

// why: the uploader chooses this id, and as a file name it must not lead out of the folder or be cut to the name of another
fn name_in_bundle(d: &SessionDetail) -> String {
    let uid = d.session.session_uid.as_str();
    let is_plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    let harness = &d.session.harness;
    if uid.starts_with("ses") && uid.len() <= 64 && uid.bytes().all(is_plain) {
        format!("{harness}/{uid}.jsonl")
    } else {
        let hash = tapekeep_schema::blake3_hex(uid.as_bytes());
        format!("{harness}/id-{}.jsonl", &hash[..32])
    }
}

fn write_raw_tar_zst<W: Write>(
    details: &[SessionDetail],
    writer: &mut W,
) -> Result<usize, ExportError> {
    let mut encoder = zstd::stream::write::Encoder::new(writer, 3)?;
    let manifest_sessions: Vec<Value> = details
        .iter()
        .map(|d| {
            json!({
                "session_uid": d.session.session_uid,
                "external_session_id": d.session.external_session_id,
                "path": name_in_bundle(d),
                "title": d.session.title,
                "actor_handle": d.session.actor_handle,
                "harness": d.session.harness,
                "repo_slug": d.session.repo_slug,
                "git_branch": d.session.git_branch,
                "primary_model": d.session.primary_model,
                "event_count": d.events.len(),
                "error_count": d.session.error_count,
                "redactor_version": d.session.redactor_version,
                "ruleset_sha256": d.session.ruleset_sha256,
            })
        })
        .collect();
    let manifest = serde_json::to_vec_pretty(&json!({
        "schema": "tapekeep.raw_bundle.v1",
        "session_count": details.len(),
        "sessions": manifest_sessions,
    }))?;
    write_ustar_entry(&mut encoder, "manifest.json", &manifest)?;

    let mut files_written = 0usize;
    for d in details {
        let mut content = String::new();
        for ev in &d.events {
            if let Some(raw) = &ev.raw_verbatim_json {
                content.push_str(raw);
                content.push('\n');
            } else {
                let fallback = serde_json::to_string(&json!({
                    "event_uid": ev.event_uid,
                    "seq_num": ev.seq_num,
                    "event_kind": ev.event_kind,
                    "role": ev.role,
                    "occurred_at": ev.occurred_at,
                    "tool_name": ev.tool_name,
                    "tool_status": ev.tool_status,
                    "text_body": ev.text_body,
                    "error_summary": ev.error_summary,
                }))?;
                content.push_str(&fallback);
                content.push('\n');
            }
        }
        write_ustar_entry(&mut encoder, &name_in_bundle(d), content.as_bytes())?;
        files_written += 1;
    }
    encoder.write_all(&[0u8; 1024])?;
    encoder.finish()?;
    Ok(files_written)
}

fn write_ustar_entry<W: Write>(writer: &mut W, name: &str, data: &[u8]) -> std::io::Result<()> {
    let mut hdr = [0u8; 512];
    let name_bytes = name.as_bytes();
    let nlen = name_bytes.len().min(100);
    hdr[..nlen].copy_from_slice(&name_bytes[..nlen]);
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{:011o}\0", data.len());
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let ck_oct = format!("{cksum:06o}\0 ");
    hdr[148..156].copy_from_slice(ck_oct.as_bytes());

    writer.write_all(&hdr)?;
    writer.write_all(data)?;
    let rem = data.len() % 512;
    if rem != 0 {
        writer.write_all(&vec![0u8; 512 - rem])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tapekeep_harnesses::json_lines::JsonLines;
    use tapekeep_harnesses::parsers::parse_claude_code_line;
    use tapekeep_schema::{EventRecord, Visibility};
    use tapekeep_store::SessionSummary;

    fn fixture_detail() -> SessionDetail {
        SessionDetail {
            session: SessionSummary {
                session_uid: "ses_abc".into(),
                team_id: "tm_1".into(),
                actor_handle: "dev".into(),
                visibility: Visibility::Team,
                harness: "claude-code".into(),
                external_session_id: "ext-1".into(),
                parent_session_uid: None,
                parent_link: None,
                parent_call_id: None,
                title: "Debug spool drain".into(),
                repo_slug: Some("github.com/acme-ai/tapekeep".into()),
                git_branch: Some("develop".into()),
                primary_model: Some("claude-opus-4-6".into()),
                started_at: "2026-12-17T10:00:00Z".into(),
                ended_at: "2026-12-17T10:05:00Z".into(),
                event_count: 4,
                tool_call_count: 2,
                error_count: 1,
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 240,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                redactor_version: "0.1.0".into(),
                ruleset_sha256: "a".repeat(64),
                signals: Vec::new(),
                avg_score: None,
                duration_ms: None,
                cost_usd: None,
                cost_estimated: false,
            },
            events: vec![
                StoredEvent {
                    started_session_uid: None,
                    event_uid: "evt_1".into(),
                    session_uid: "ses_abc".into(),
                    seq_num: 1,
                    parent_event_uid: None,
                    event_kind: "user_msg".into(),
                    role: Some("user".into()),
                    model: None,
                    occurred_at: "2026-12-17T10:00:00Z".into(),
                    text_body: "Run cargo test and fix compile errors".into(),
                    redaction_count: 0,
                    raw_verbatim_json: Some(
                        r#"{"type":"user","text":"Run cargo test and fix compile errors"}"#.into(),
                    ),
                    is_unreadable: false,
                    tool_name: None,
                    tool_status: None,
                    error_summary: None,
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: false,
                    span_kind: None,
                },
                StoredEvent {
                    started_session_uid: None,
                    event_uid: "evt_2".into(),
                    session_uid: "ses_abc".into(),
                    seq_num: 2,
                    parent_event_uid: Some("evt_1".into()),
                    event_kind: "tool_result".into(),
                    role: Some("tool".into()),
                    model: Some("claude-opus-4-6".into()),
                    occurred_at: "2026-12-17T10:01:00Z".into(),
                    text_body: "error: missing semicolon at src/lib.rs:42".into(),
                    redaction_count: 1,
                    raw_verbatim_json: Some(
                        r#"{"type":"tool_result","command":"cargo test","exit_code":101,"is_error":true}"#
                            .into(),
                    ),
                    is_unreadable: false,
                    tool_name: Some("Bash".into()),
                    tool_status: Some("error".into()),
                    error_summary: Some("error: missing semicolon".into()),
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: false,
                    span_kind: None,
                },
                StoredEvent {
                    started_session_uid: None,
                    event_uid: "evt_3".into(),
                    session_uid: "ses_abc".into(),
                    seq_num: 3,
                    parent_event_uid: Some("evt_2".into()),
                    event_kind: "tool_result".into(),
                    role: Some("tool".into()),
                    model: Some("claude-opus-4-6".into()),
                    occurred_at: "2026-12-17T10:02:00Z".into(),
                    text_body: "test result: ok. 12 passed; 0 failed".into(),
                    redaction_count: 0,
                    raw_verbatim_json: Some(
                        r#"{"type":"tool_result","command":"cargo test","exit_code":0}"#.into(),
                    ),
                    is_unreadable: false,
                    tool_name: Some("Bash".into()),
                    tool_status: Some("ok".into()),
                    error_summary: None,
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: false,
                    span_kind: None,
                },
                StoredEvent {
                    started_session_uid: None,
                    event_uid: "evt_4".into(),
                    session_uid: "ses_abc".into(),
                    seq_num: 4,
                    parent_event_uid: Some("evt_3".into()),
                    event_kind: "assistant_msg".into(),
                    role: Some("assistant".into()),
                    model: Some("claude-opus-4-6".into()),
                    occurred_at: "2026-12-17T10:03:00Z".into(),
                    text_body: "Added the missing semicolon in src/lib.rs:42; all 12 tests pass."
                        .into(),
                    redaction_count: 0,
                    raw_verbatim_json: Some(
                        r#"{"type":"assistant","text":"Added the missing semicolon"}"#.into(),
                    ),
                    is_unreadable: false,
                    tool_name: None,
                    tool_status: None,
                    error_summary: None,
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: false,
                    span_kind: None,
                },
            ],
            files_touched: vec![("src/lib.rs".into(), "edit".into())],
        }
    }

    fn clean_session_detail() -> SessionDetail {
        let mut d = fixture_detail();
        d.session.session_uid = "ses_clean".into();
        d.session.error_count = 0;
        d.events.retain(|e| e.event_uid != "evt_2");
        d
    }

    #[test]
    fn exports_all_six_formats_cleanly() {
        let details = [fixture_detail()];

        let mut jsonl = Vec::new();
        assert_eq!(
            export_sessions(&details, ExportFormat::Jsonl, &mut jsonl).unwrap(),
            4
        );
        let jsonl_str = String::from_utf8(jsonl).unwrap();
        let first_line: Value = serde_json::from_str(jsonl_str.lines().next().unwrap()).unwrap();
        assert_eq!(first_line["external_session_id"], "ext-1");
        assert_eq!(first_line["visibility"], "team");

        let mut pq = Vec::new();
        assert_eq!(
            export_sessions(&details, ExportFormat::Parquet, &mut pq).unwrap(),
            4
        );
        assert_eq!(&pq[..4], b"PAR1");
        assert_eq!(&pq[pq.len() - 4..], b"PAR1");
        let pq_text = String::from_utf8_lossy(&pq);
        for col in [
            "session_uid",
            "model",
            "tool_name",
            "tool_status",
            "error_summary",
            "session_cache_read_tokens",
        ] {
            assert!(pq_text.contains(col), "missing parquet column {col}");
        }

        let mut empty_pq = Vec::new();
        assert_eq!(
            export_sessions(&[], ExportFormat::Parquet, &mut empty_pq).unwrap(),
            0
        );
        assert_eq!(&empty_pq[..4], b"PAR1");
        assert_eq!(&empty_pq[empty_pq.len() - 4..], b"PAR1");

        let mut openai = Vec::new();
        assert_eq!(
            export_sessions(&details, ExportFormat::ChatOpenAi, &mut openai).unwrap(),
            1
        );
        let openai_val: Value =
            serde_json::from_str(String::from_utf8(openai).unwrap().trim()).unwrap();
        let msgs = openai_val["messages"].as_array().unwrap();
        assert!(
            msgs.iter().any(|m| m["role"] == "tool"
                && m["tool_call_id"].as_str().is_some_and(|s| !s.is_empty()))
        );
        assert!(msgs.iter().any(|m| m.get("tool_calls").is_some()));

        let mut anthropic = Vec::new();
        assert_eq!(
            export_sessions(&details, ExportFormat::ChatAnthropic, &mut anthropic).unwrap(),
            1
        );
        let anth_val: Value =
            serde_json::from_str(String::from_utf8(anthropic).unwrap().trim()).unwrap();
        let anth_msgs = anth_val["messages"].as_array().unwrap();
        for pair in anth_msgs.windows(2) {
            assert_ne!(pair[0]["role"], pair[1]["role"]);
        }

        let mut cases = Vec::new();
        assert_eq!(
            export_sessions(&details, ExportFormat::EvalCases, &mut cases).unwrap(),
            1
        );
        let case_val: Value =
            serde_json::from_str(String::from_utf8(cases).unwrap().trim()).unwrap();
        assert_eq!(case_val["schema"], "tapekeep.eval_case.v1");
        assert_eq!(case_val["case_type"], "failure_recovery");
        assert_eq!(case_val["outcome"], "recovered");
        assert_eq!(case_val["observed_command"], "cargo test");
        assert_eq!(case_val["observed_exit_code"], 101);
        assert_eq!(case_val["prior_context"].as_array().unwrap().len(), 1);
        assert_eq!(case_val["recovery_steps"].as_array().unwrap().len(), 2);
        assert!(
            case_val["final_resolution"]
                .as_str()
                .unwrap()
                .contains("all 12 tests pass")
        );

        let mut clean_cases = Vec::new();
        assert_eq!(
            export_sessions(
                &[clean_session_detail()],
                ExportFormat::EvalCases,
                &mut clean_cases
            )
            .unwrap(),
            1
        );
        let clean_val: Value =
            serde_json::from_str(String::from_utf8(clean_cases).unwrap().trim()).unwrap();
        assert_eq!(clean_val["case_type"], "task_completion");
        assert_eq!(clean_val["outcome"], "completed");

        let mut bundle = Vec::new();
        assert_eq!(
            export_sessions(&details, ExportFormat::RawBundle, &mut bundle).unwrap(),
            1
        );
        let tar = zstd::bulk::decompress(&bundle, 1024 * 1024).unwrap();
        let tar_str = String::from_utf8_lossy(&tar);
        assert!(tar_str.contains("manifest.json"));
        assert!(tar_str.contains("tapekeep.raw_bundle.v1"));
        assert!(tar_str.contains("claude-code/ses_abc.jsonl"));
    }

    fn names_in_bundle(uids: &[&str]) -> (Vec<String>, Value) {
        let details: Vec<_> = uids
            .iter()
            .map(|uid| {
                let mut d = fixture_detail();
                d.session.session_uid = (*uid).into();
                d
            })
            .collect();
        let mut bundle = Vec::new();
        export_sessions(&details, ExportFormat::RawBundle, &mut bundle).unwrap();
        let tar = zstd::bulk::decompress(&bundle, 1024 * 1024).unwrap();
        let mut names = Vec::new();
        let mut manifest = Value::Null;
        let mut at = 0;
        while tar[at] != 0 {
            let text = |from: usize, len: usize| {
                let field = &tar[at + from..at + from + len];
                let end = field.iter().position(|b| *b == 0).unwrap_or(len);
                String::from_utf8(field[..end].to_vec()).unwrap()
            };
            let size = usize::from_str_radix(&text(124, 12), 8).unwrap();
            if text(0, 100) == "manifest.json" {
                manifest = serde_json::from_slice(&tar[at + 512..at + 512 + size]).unwrap();
            } else {
                names.push(text(0, 100));
            }
            at += 512 + size.next_multiple_of(512);
        }
        (names, manifest)
    }

    #[test]
    fn every_session_in_a_bundle_has_a_plain_file_name_of_its_own() {
        let long = "ses_".to_string() + &"a".repeat(100);
        let longer = long.clone() + "b";
        let own = "ses_0123456789abcdef0123456789abcdef";
        let odd = [
            "../../../../tmp/x",
            "/etc/x",
            "ses_/../../x",
            r"ses_\..\x",
            "C:x",
            "..",
            "",
            "ses_a\nb",
            "ses_é",
            "ses_A",
            "con",
            &long,
            &longer,
        ];
        let uids = [&[own][..], &odd].concat();
        let (names, manifest) = names_in_bundle(&uids);
        assert_eq!(names[0], format!("claude-code/{own}.jsonl"));
        assert_eq!(names.len(), uids.len());
        let different: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(different.len(), uids.len(), "{names:?}");
        for (n, name) in names.iter().enumerate() {
            let own_part = name.strip_prefix("claude-code/").unwrap();
            let own_part = own_part.strip_suffix(".jsonl").unwrap();
            assert!(!own_part.is_empty(), "{name}");
            let is_plain =
                |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
            assert!(own_part.bytes().all(is_plain), "{name}");
            assert_eq!(manifest["sessions"][n]["path"], name.as_str());
            assert_eq!(manifest["sessions"][n]["session_uid"], uids[n]);
        }
    }

    const REAL_CLAUDE_CODE_SESSION: &str =
        include_str!("../tests/fixtures/claude-code-2.1-tools.jsonl");

    fn stored_session(lines: &str) -> SessionDetail {
        let parsed = lines.lines().enumerate().filter_map(|(i, line)| {
            let n = i64::try_from(i).unwrap() + 1;
            parse_claude_code_line("default", "ext-1", None, n, line, Utc::now(), None)
        });
        stored_events(parsed.flat_map(|frag| frag.events).collect())
    }

    fn imported_session(lines: &[Value]) -> SessionDetail {
        let mut reader = JsonLines::new("default", None);
        for line in lines {
            reader.add_line(line.to_string().as_bytes());
        }
        reader.add_waiting(std::time::Duration::ZERO);
        assert!(reader.skipped.is_empty());
        stored_events(reader.take().1)
    }

    fn stored_events(events: Vec<EventRecord>) -> SessionDetail {
        let mut d = fixture_detail();
        d.events = events
            .into_iter()
            .map(|ev| StoredEvent {
                started_session_uid: None,
                event_uid: ev.event_uid,
                session_uid: ev.session_uid,
                seq_num: ev.seq_num,
                parent_event_uid: ev.parent_event_uid,
                event_kind: ev.event_kind.as_str().into(),
                role: ev.role,
                model: ev.model,
                occurred_at: ev.occurred_at.to_rfc3339(),
                text_body: ev.text_body,
                redaction_count: i64::try_from(ev.redaction_count).unwrap(),
                raw_verbatim_json: Some(ev.raw_verbatim_json),
                is_unreadable: false,
                tool_name: ev.tool_call.as_ref().map(|t| t.tool_name.clone()),
                tool_status: ev.tool_call.as_ref().map(|t| t.status.as_str().into()),
                error_summary: ev.tool_call.and_then(|t| t.error_summary),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: false,
                span_kind: None,
            })
            .collect();
        d
    }

    fn export_one(detail: SessionDetail, format: ExportFormat) -> Value {
        let mut out = Vec::new();
        assert_eq!(export_sessions(&[detail], format, &mut out).unwrap(), 1);
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn exports_say_which_chat_a_sub_agent_belongs_to() {
        let mut agent = fixture_detail();
        agent.session.parent_session_uid = Some("ses_chat".into());
        agent.session.parent_link = Some(tapekeep_schema::SessionLink::SubAgent);
        for detail in [agent, fixture_detail()] {
            let parent = json!(detail.session.parent_session_uid);
            let link = json!(detail.session.parent_link);
            let mut jsonl = Vec::new();
            let mut parquet = Vec::new();
            for (format, out) in [
                (ExportFormat::Jsonl, &mut jsonl),
                (ExportFormat::Parquet, &mut parquet),
            ] {
                export_sessions(std::slice::from_ref(&detail), format, out).unwrap();
            }
            let row: Value =
                serde_json::from_slice(jsonl.split(|b| *b == b'\n').next().unwrap()).unwrap();
            assert_eq!(
                (&row["parent_session_uid"], &row["parent_link"]),
                (&parent, &link)
            );
            let parquet = String::from_utf8_lossy(&parquet);
            assert_eq!(parquet.contains("ses_chat"), !parent.is_null());
            assert!(parquet.contains("parent_link"));
            for format in [ExportFormat::ChatOpenAi, ExportFormat::ChatAnthropic] {
                let about = export_one(detail.clone(), format)["metadata"].clone();
                assert_eq!(about["parent_session_uid"], parent);
                assert_eq!(about["parent_link"], link);
            }
        }
    }

    #[test]
    fn anthropic_chat_keeps_real_claude_code_calls_and_matches_parallel_results() {
        let chat = export_one(
            stored_session(REAL_CLAUDE_CODE_SESSION),
            ExportFormat::ChatAnthropic,
        );
        let messages = chat["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            [
                "user",
                "assistant",
                "user",
                "assistant",
                "user",
                "assistant"
            ]
        );

        let calls = &messages[1]["content"];
        assert_eq!(calls[0]["text"], "I will check the project.");
        assert_eq!(calls[1]["id"], "toolu_a1");
        assert_eq!(calls[1]["name"], "Bash");
        assert_eq!(calls[1]["input"]["command"], "echo alpha-ok");
        assert_eq!(calls[2]["id"], "toolu_b2");
        assert_eq!(calls[2]["input"]["command"], "ls /missing-dir-qa");

        let results = &messages[2]["content"];
        assert_eq!(results.as_array().unwrap().len(), 2);
        assert_eq!(results[0]["tool_use_id"], "toolu_a1");
        assert_eq!(results[0]["content"], "alpha-ok");
        assert_eq!(results[0]["is_error"], false);
        assert_eq!(results[1]["tool_use_id"], "toolu_b2");
        assert_eq!(results[1]["is_error"], true);
        assert_eq!(messages[3]["content"][0]["name"], "Read");
    }

    #[test]
    fn openai_chat_puts_parallel_claude_code_calls_in_one_message() {
        let chat = export_one(
            stored_session(REAL_CLAUDE_CODE_SESSION),
            ExportFormat::ChatOpenAi,
        );
        let messages = chat["messages"].as_array().unwrap();
        let calls = messages[2]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        let args: Value =
            serde_json::from_str(calls[1]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["command"], "ls /missing-dir-qa");
        assert_eq!(messages[3]["tool_call_id"], "toolu_a1");
        assert_eq!(messages[4]["tool_call_id"], "toolu_b2");
        assert!(
            messages[4]["content"]
                .as_str()
                .unwrap()
                .contains("No such file")
        );
    }

    // why: the id, the name and the arguments of one call, then what its result says
    type CallInChat = (String, String, Value, String);

    fn calls_in_both_chats(lines: &[Value]) -> [Vec<CallInChat>; 2] {
        let text = |v: &Value| v.as_str().unwrap().to_string();
        let openai = export_one(imported_session(lines), ExportFormat::ChatOpenAi);
        let messages = openai["messages"].as_array().unwrap();
        let answer = |id: &Value| {
            let found = messages.iter().find(|m| &m["tool_call_id"] == id);
            found.map_or_else(String::new, |m| text(&m["content"]))
        };
        let calls = messages.iter().filter_map(|m| m["tool_calls"].as_array());
        let openai = calls.flatten().map(|c| {
            let input = serde_json::from_str(c["function"]["arguments"].as_str().unwrap());
            let name = text(&c["function"]["name"]);
            (text(&c["id"]), name, input.unwrap(), answer(&c["id"]))
        });
        let openai = openai.collect();

        let anthropic = export_one(imported_session(lines), ExportFormat::ChatAnthropic);
        let messages = anthropic["messages"].as_array().unwrap();
        let blocks = messages
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap());
        let blocks: Vec<&Value> = blocks.collect();
        let answer = |id: &Value| {
            let found = blocks.iter().find(|b| &b["tool_use_id"] == id);
            found.map_or_else(String::new, |b| text(&b["content"]))
        };
        let calls = blocks.iter().filter(|b| b["type"] == "tool_use");
        let anthropic = calls.map(|b| {
            let name = text(&b["name"]);
            (text(&b["id"]), name, b["input"].clone(), answer(&b["id"]))
        });
        [openai, anthropic.collect()]
    }

    #[test]
    fn both_chats_keep_the_arguments_of_an_imported_call() {
        let input = json!({ "cmd": "git status", "limits": { "seconds": 5 }, "paths": ["a", "b"] });
        let as_text = input.to_string();
        let block = json!({ "type": "tool_use", "id": "c1", "name": "shell", "input": input });
        for (shape, message) in [
            (
                "input",
                json!({ "tool_calls": [{ "id": "c1", "name": "shell", "input": input }] }),
            ),
            (
                "function",
                json!({ "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "shell", "arguments": input } }] }),
            ),
            (
                "function text",
                json!({ "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "shell", "arguments": as_text } }] }),
            ),
            (
                "said first",
                json!({ "content": "Looking.", "tool_calls": [{ "id": "c1", "function": { "name": "shell", "arguments": as_text } }] }),
            ),
            ("block", json!({ "content": [block] })),
            (
                "wrapped",
                json!({ "message": { "role": "assistant", "tool_calls": [{ "id": "c1", "name": "shell", "input": input }] } }),
            ),
        ] {
            let mut line =
                json!({ "session_id": "s", "timestamp": 1_797_768_000, "role": "assistant" });
            line.as_object_mut()
                .unwrap()
                .extend(message.as_object().unwrap().clone());
            let expected: CallInChat = ("c1".into(), "shell".into(), input.clone(), String::new());
            for calls in calls_in_both_chats(&[line]) {
                assert_eq!(calls, std::slice::from_ref(&expected), "{shape}");
            }
        }
    }

    #[test]
    fn an_imported_call_without_an_id_gets_one_that_its_result_names() {
        let line = |role: &str, more: Value| {
            let mut line = json!({ "session_id": "s", "timestamp": 1_797_768_000, "role": role });
            line.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            line
        };
        let lines = [
            line(
                "assistant",
                json!({ "tool_calls": [{ "name": "shell", "input": { "cmd": "ls" } }] }),
            ),
            line("tool", json!({ "name": "shell", "content": "a.txt" })),
        ];
        for calls in calls_in_both_chats(&lines) {
            let [(id, name, input, answer)] = &calls[..] else {
                panic!("{calls:?}");
            };
            assert!(!id.is_empty());
            assert_eq!((name.as_str(), answer.as_str()), ("shell", "a.txt"));
            assert_eq!(input, &json!({ "cmd": "ls" }));
        }
    }

    #[test]
    fn several_imported_calls_in_one_line_appear_once_each_with_their_own_result() {
        let lines = [
            json!({ "session_id": "s", "timestamp": 1_797_768_000, "role": "assistant", "tool_calls": [
                { "id": "c1", "name": "shell", "input": { "cmd": "ls" } },
                { "id": "c2", "function": { "name": "Read", "arguments": "{\"path\":\"a.txt\"}" } },
            ] }),
            json!({ "session_id": "s", "timestamp": 1_797_768_001, "role": "tool", "tool_call_id": "c2", "content": "text of a" }),
            json!({ "session_id": "s", "timestamp": 1_797_768_002, "role": "tool", "tool_call_id": "c1", "content": "a.txt" }),
        ];
        let expected: [CallInChat; 2] = [
            (
                "c1".into(),
                "shell".into(),
                json!({ "cmd": "ls" }),
                "a.txt".into(),
            ),
            (
                "c2".into(),
                "Read".into(),
                json!({ "path": "a.txt" }),
                "text of a".into(),
            ),
        ];
        for calls in calls_in_both_chats(&lines) {
            assert_eq!(calls, expected);
        }
    }

    #[test]
    fn eval_case_names_the_claude_code_command_that_failed() {
        let case = export_one(
            stored_session(REAL_CLAUDE_CODE_SESSION),
            ExportFormat::EvalCases,
        );
        assert_eq!(case["case_type"], "failure_recovery");
        assert_eq!(case["observed_tool"], "Bash");
        assert_eq!(case["observed_command"], "ls /missing-dir-qa");
        assert_eq!(case["observed_exit_code"], 2);
        assert_eq!(case["recovery_steps"][0]["tool_name"], "Read");
        assert!(
            case["recovery_steps"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("/hello.txt")
        );
    }

    fn long_output() -> String {
        let steps: String = (0..3000).map(|n| format!("Compiling part {n}\n")).collect();
        format!("Build started\n{steps}error[E0308]: mismatched types")
    }

    fn eval_cases(detail: SessionDetail) -> Vec<Value> {
        let mut out = Vec::new();
        export_sessions(&[detail], ExportFormat::EvalCases, &mut out).unwrap();
        let lines = String::from_utf8(out).unwrap();
        lines
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn assert_shows_both_ends(text: &Value, whole: &str) {
        let text = text.as_str().unwrap();
        assert!(text.starts_with("Build started"), "{text}");
        assert!(text.ends_with("mismatched types"), "{text}");
        let left_out = whole.chars().count() - STEP_TEXT_MAX_CHARS;
        assert!(
            text.contains(&format!("{left_out} characters left out")),
            "{text}"
        );
    }

    #[test]
    fn eval_case_holds_the_whole_failing_output_of_claude_code() {
        let whole = long_output();
        let line = |id: &str, content: Value| {
            let failed = json!({ "type": "tool_result", "tool_use_id": id, "content": content, "is_error": true });
            let message = json!({ "role": "user", "content": [failed] });
            json!({ "type": "user", "sessionId": "s", "uuid": id, "message": message }).to_string()
        };
        let log = [
            line("t1", json!(whole)),
            line("t2", json!([{ "type": "text", "text": whole }])),
        ];
        let cases = eval_cases(stored_session(&log.join("\n")));
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0]["failing_output"], whole);
        assert_eq!(cases[1]["failing_output"], whole);
        assert_shows_both_ends(&cases[0]["observed_error"], &whole);
        assert_shows_both_ends(&cases[1]["observed_error"], &whole);
        assert_shows_both_ends(&cases[0]["recovery_steps"][0]["text"], &whole);
        assert_shows_both_ends(&cases[1]["prior_context"][0]["text"], &whole);
    }

    #[test]
    fn eval_case_holds_the_whole_failing_output_of_codex() {
        let whole = long_output();
        let mut detail = fixture_detail();
        detail.session.harness = "codex".into();
        let failed = &mut detail.events[1];
        failed.text_body = format!("{}…", &whole[..512]);
        failed.error_summary = None;
        let output = json!({ "type": "function_call_output", "call_id": "c1", "output": whole });
        failed.raw_verbatim_json = Some(json!({ "payload": output }).to_string());
        let case = &eval_cases(detail)[0];
        assert_eq!(case["failing_output"], whole);
        assert_shows_both_ends(&case["observed_error"], &whole);
    }

    #[test]
    fn eval_case_shows_the_end_of_an_error_whose_short_form_ends_in_a_hidden_secret() {
        let key = "[REDACTED:npm_token:0011aabb]";
        let short = format!("{}{key}", "x".repeat(390));
        for rest in [" is wrong".into(), long_output()] {
            let whole = format!("{short}{rest}");
            let mut detail = fixture_detail();
            detail.session.harness = "codex".into();
            let failed = &mut detail.events[1];
            failed.text_body = whole.chars().take(512).collect();
            if whole.chars().count() > 512 {
                failed.text_body.push('…');
            }
            failed.error_summary = Some(short.clone());
            let output =
                json!({ "type": "function_call_output", "call_id": "c1", "output": whole });
            failed.raw_verbatim_json = Some(json!({ "payload": output }).to_string());
            let error = eval_cases(detail)[0]["observed_error"].clone();
            let end = &rest[rest.len() - 9..];
            assert!(error.as_str().unwrap().ends_with(end), "{error}");
        }
    }

    #[test]
    fn eval_case_keeps_the_text_of_a_step_whose_line_holds_other_steps_too() {
        let own = "first output ".repeat(60);
        let mut detail = fixture_detail();
        detail.session.harness = "generic-jsonl".into();
        let both =
            [&own, "second output"].map(|text| json!({ "type": "tool_result", "content": text }));
        detail.events[1].text_body.clone_from(&own);
        detail.events[1].raw_verbatim_json =
            Some(json!({ "message": { "content": both } }).to_string());
        assert_eq!(eval_cases(detail)[0]["failing_output"], own);
    }

    #[test]
    fn chat_steps_keep_text_that_shares_a_line_with_a_call_or_result() {
        let lines = [
            r#"{"type":"assistant","sessionId":"s","uuid":"1","message":{"role":"assistant","content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","sessionId":"s","uuid":"2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"a.txt"},{"type":"text","text":"Now stop."}]}}"#,
        ];
        let steps = chat_steps(&stored_session(&lines.join("\n")).events);
        assert_eq!(
            steps,
            [
                ChatStep::Assistant("Looking.".into()),
                ChatStep::Call {
                    id: "t1".into(),
                    name: "Bash".into(),
                    input: json!({ "command": "ls" }),
                },
                ChatStep::Result {
                    id: "t1".into(),
                    text: "a.txt".into(),
                    is_error: false,
                },
                ChatStep::User("Now stop.".into()),
            ]
        );
    }

    #[test]
    fn chat_steps_read_codex_calls_and_keep_failed_results() {
        let event = |seq_num: i64, kind: &str, raw: &str| StoredEvent {
            started_session_uid: None,
            event_kind: kind.into(),
            seq_num,
            is_unreadable: false,
            tool_name: Some("shell".into()),
            tool_status: Some(if kind == "error" { "error" } else { "ok" }.into()),
            raw_verbatim_json: Some(raw.into()),
            ..fixture_detail().events.remove(1)
        };
        let events = [
            event(
                1,
                "tool_call",
                r#"{"payload":{"type":"function_call","name":"shell","call_id":"c1","arguments":"{\"command\":[\"ls\",\"/x\"]}"}}"#,
            ),
            event(
                2,
                "error",
                r#"{"payload":{"type":"function_call_output","call_id":"c1","output":"boom"}}"#,
            ),
        ];
        assert_eq!(
            chat_steps(&events),
            [
                ChatStep::Call {
                    id: "c1".into(),
                    name: "shell".into(),
                    input: json!({ "command": ["ls", "/x"] }),
                },
                ChatStep::Result {
                    id: "c1".into(),
                    text: "boom".into(),
                    is_error: true,
                },
            ]
        );
        let mut detail = fixture_detail();
        detail.events = events.into();
        let facts = tool_facts(&detail, STEP_TEXT_MAX_CHARS);
        assert_eq!(facts[1].command.as_deref(), Some("ls /x"));
    }
}
