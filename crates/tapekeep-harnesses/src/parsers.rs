use std::collections::BTreeMap;
use std::sync::OnceLock;

use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_redact::{RedactionPolicy, Redactor};
use tapekeep_schema::{
    EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, SessionLink, SessionUpsert,
    ToolCallRecord, ToolStatus, UsageRecord, blake3_hex, derive_error_fingerprint,
    derive_event_uid, derive_session_uid, token_count,
};

pub(crate) use crate::codex_exit::codex_exit_code;
use crate::codex_exit::worst_codex_exit_code;
use crate::codex_old::OldLog;

#[derive(Debug, Default)]
pub struct ParsedBatchFragment {
    pub sessions: BTreeMap<String, SessionUpsert>,
    pub events: Vec<EventRecord>,
    pub command_folder: Option<String>,
    pub is_undated: bool,
    // why: a line copied from an older chat can carry the time of the copy
    pub is_copy: bool,
}

// why: Claude Code also writes notices, summaries and command output as lines of type `user`
fn is_claude_codes_own(line: &Value) -> bool {
    let content = &line["message"]["content"];
    let text = content.as_str().or_else(|| content[0]["text"].as_str());
    let text = text.unwrap_or("").trim_start();
    let outputs = ["<local-command-std", "<bash-std"];
    line["isMeta"] == true
        || line["isCompactSummary"] == true
        || line["promptSource"] == "system"
        || line["origin"]["kind"]
            .as_str()
            .is_some_and(|k| k != "human")
        || outputs.iter().any(|tag| text.starts_with(tag))
}

pub fn parse_claude_code_line(
    namespace: &str,
    fallback_session_id: &str,
    parent_session_id: Option<&str>,
    line_num: i64,
    raw_line: &str,
    fallback_time: DateTime<Utc>,
    repo_slug: Option<String>,
) -> Option<ParsedBatchFragment> {
    let val: Value = serde_json::from_str(raw_line).ok()?;
    let named = val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    // why: a sub-agent's lines name the session that started it, not their own
    let (ext_session, parent_session_id) = if fallback_session_id.starts_with("agent-") {
        (fallback_session_id, named.or(parent_session_id))
    } else {
        (named.unwrap_or(fallback_session_id), None)
    };

    let session_uid = derive_session_uid(namespace, HarnessKind::ClaudeCode, ext_session);
    let parent_session_uid =
        parent_session_id.map(|p| derive_session_uid(namespace, HarnessKind::ClaudeCode, p));

    let own_time = parse_timestamp(val.get("timestamp"));
    let occurred_at = own_time.unwrap_or(fallback_time);
    let cwd = val.get("cwd").and_then(Value::as_str);
    let git_branch = val
        .get("gitBranch")
        .and_then(Value::as_str)
        .map(str::to_string);
    let line_uuid = val
        .get("uuid")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("line:{line_num}:{}", &blake3_hex(raw_line.as_bytes())[..12]));
    let parent_event_uid = val
        .get("parentUuid")
        .and_then(Value::as_str)
        .map(|p| derive_event_uid(&session_uid, p));

    let line_type = val.get("type").and_then(Value::as_str).unwrap_or("meta");
    // why: other lines can repeat a message, and its calls and failures must count once
    let is_message = matches!(line_type, "user" | "assistant" | "error");
    let msg = val.get("message").filter(|_| is_message);
    let mut role = msg
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some(line_type.to_string()));
    let model = msg
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut text_parts = Vec::new();
    let mut tool_call: Option<ToolCallRecord> = None;
    let mut files_touched = Vec::new();
    let mut event_kind = match line_type {
        "user" if is_claude_codes_own(&val) => EventKind::Meta,
        "user" => EventKind::UserMsg,
        "assistant" => EventKind::AssistantMsg,
        "error" => EventKind::Error,
        _ => EventKind::Meta,
    };

    if let Some(content) = msg.and_then(|m| m.get("content")) {
        match content {
            Value::String(s) => text_parts.push(s.clone()),
            Value::Array(blocks) => {
                for block in blocks {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                text_parts.push(t.to_string());
                            }
                        }
                        "thinking" => {
                            event_kind = EventKind::Thinking;
                            if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                                text_parts.push(t.to_string());
                            }
                        }
                        "tool_use" => {
                            event_kind = EventKind::ToolCall;
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_string();
                            let call_id =
                                block.get("id").and_then(Value::as_str).map(str::to_string);
                            if let Some(inp) = block.get("input") {
                                extract_file_touches(&name, inp, &mut files_touched);
                                text_parts.push(format!("{name}({})", compact_preview(inp, 240)));
                            }
                            tool_call = Some(ToolCallRecord {
                                started_session_uid: None,
                                call_id,
                                tool_name: name,
                                status: ToolStatus::Ok,
                                exit_code: None,
                                duration_ms: None,
                                error_fingerprint: None,
                                error_summary: None,
                            });
                        }
                        "tool_result" => {
                            event_kind = EventKind::ToolResult;
                            let is_err = block
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let call_id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let snippet = block
                                .get("content")
                                .map(|c| compact_preview(c, 512))
                                .unwrap_or_default();
                            if !snippet.is_empty() {
                                text_parts.push(snippet.clone());
                            }
                            if is_err {
                                let summary = truncate_chars(&snippet, 400);
                                tool_call = Some(ToolCallRecord {
                                    started_session_uid: None,
                                    call_id,
                                    tool_name: "tool_result".into(),
                                    status: ToolStatus::Error,
                                    exit_code: Some(1),
                                    duration_ms: None,
                                    error_fingerprint: Some(derive_error_fingerprint(
                                        "tool_result",
                                        &summary,
                                    )),
                                    error_summary: Some(summary),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if is_message && event_kind == EventKind::Meta {
        role = Some("system".to_string());
    }

    let usage = msg.and_then(|m| m.get("usage")).map(|u| {
        let msg_id = m_str(msg, "id").unwrap_or(line_uuid.as_str());
        // why: a fork copies the older chat's lines into a new session, but each request was paid once
        let request = m_str(Some(&val), "requestId").or_else(|| m_str(Some(&val), "requestRef"));
        UsageRecord {
            dedup_key: format!("claude-code:{}:{msg_id}", request.unwrap_or(ext_session)),
            input_tokens: token_count(u["input_tokens"].as_i64()),
            output_tokens: token_count(u["output_tokens"].as_i64()),
            cache_read_tokens: token_count(u["cache_read_input_tokens"].as_i64()),
            cache_write_tokens: token_count(u["cache_creation_input_tokens"].as_i64()),
            reasoning_tokens: 0,
        }
    });

    let result = &val["toolUseResult"];
    let mut frag = ParsedBatchFragment {
        // why: the result of a helper repeats its task, and lists of tasks name the finished ones
        is_undated: own_time.is_none()
            || ["prompt", "tasks", "task", "plan"]
                .iter()
                .any(|key| result.get(key).is_some_and(|v| !v.is_null())),
        ..ParsedBatchFragment::default()
    };
    frag.sessions.insert(
        session_uid.clone(),
        SessionUpsert {
            session_uid: session_uid.clone(),
            harness: HarnessKind::ClaudeCode,
            external_session_id: ext_session.to_string(),
            parent_link: parent_session_uid.as_ref().map(|_| SessionLink::SubAgent),
            parent_session_uid,
            parent_call_id: None,
            title: None,
            repo_slug,
            git_branch,
            cwd_hash: cwd.map(|c| blake3_hex(c.as_bytes())[..16].to_string()),
            primary_model: model.clone(),
            visibility: None,
            title_from_tool: false,
            started_at: occurred_at,
        },
    );

    frag.events.push(EventRecord {
        event_uid: derive_event_uid(&session_uid, &line_uuid),
        session_uid,
        seq_num: line_num,
        parent_event_uid,
        event_kind,
        role,
        model,
        occurred_at,
        text_body: text_parts.join("\n"),
        tool_call,
        usage,
        files_touched,
        redaction_count: 0,
        raw_verbatim_json: raw_line.to_string(),
        duration_ms: None,
        ttft_ms: None,
        cost_usd: None,
        cost_estimated: None,
        span_kind: None,
    });
    Some(frag)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexTokenTotals {
    pub input: i64,
    pub cached_input: i64,
    pub cache_write: i64,
    pub output: i64,
    pub reasoning: i64,
}

impl CodexTokenTotals {
    fn read(usage: &Value) -> Self {
        let count = |key: &str| usage.get(key).and_then(Value::as_i64).unwrap_or(0);
        Self {
            input: count("input_tokens"),
            cached_input: count("cached_input_tokens"),
            cache_write: count("cache_write_input_tokens"),
            output: count("output_tokens"),
            reasoning: count("reasoning_output_tokens"),
        }
    }
}

const COPY_PAUSES_MS: i64 = 250;

// why: only a rollout's first line names its thread, and its token counts are running totals
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CodexRolloutState {
    thread_id: Option<String>,
    model: Option<String>,
    last_message: Option<(String, String)>,
    totals: CodexTokenTotals,
    #[serde(default)]
    forked_at: Option<i64>,
    #[serde(default)]
    first_own_line: Option<i64>,
    #[serde(default)]
    is_in_copied_history: bool,
    #[serde(default)]
    has_copied_turns: bool,
    #[serde(default)]
    continues_older_totals: bool,
    #[serde(default)]
    pub(crate) old_form: Option<OldLog>,
    #[serde(default)]
    copied_at: Option<DateTime<Utc>>,
}

impl CodexRolloutState {
    pub(crate) fn is_new(&self) -> bool {
        self.thread_id.is_none()
    }

    // why: a fork or helper can start with a copy of the older chat, written anew but with the turns' old start times
    fn follow_copied_history(
        &mut self,
        opens_file: bool,
        ordinal: Option<i64>,
        kind: (&str, &str),
        payload: &Value,
    ) {
        if opens_file {
            self.first_own_line = payload["subagent_history_start_ordinal"].as_i64();
        }
        // why: newer versions say where a helper's own part starts; the times are too coarse if it started within a second
        let is_own = self.first_own_line.zip(ordinal).map(|(own, n)| n >= own);
        match kind {
            _ if !opens_file && is_own.is_some() => {
                self.is_in_copied_history = is_own == Some(false);
            }
            ("session_meta", _) if opens_file => {
                self.continues_older_totals = payload["forked_from_id"].is_string();
                if self.continues_older_totals {
                    self.forked_at =
                        parse_timestamp(payload.get("timestamp")).map(|t| t.timestamp());
                }
            }
            ("session_meta", _) if !self.has_copied_turns => {
                self.is_in_copied_history = self.forked_at.is_some();
            }
            ("event_msg", "task_started") if self.is_in_copied_history => {
                let started_at = payload["started_at"].as_i64();
                self.is_in_copied_history = started_at.is_some_and(|t| Some(t) < self.forked_at);
                self.has_copied_turns = true;
            }
            // why: without the turns' start times nothing shows where the copy ends, and twice is better than lost
            ("event_msg", "user_message") if !self.has_copied_turns => {
                self.is_in_copied_history = false;
            }
            _ => {}
        }
    }

    // why: Codex 0.90 names no old times at all, but it writes the whole copy in one go
    fn is_written_with_the_copy(
        &mut self,
        opens_file: bool,
        kind: (&str, &str),
        at: Option<DateTime<Utc>>,
    ) -> bool {
        let is_second_header = !opens_file && kind.0 == "session_meta";
        let is_own_turn = kind == ("event_msg", "task_started") && !self.is_in_copied_history;
        if is_second_header && self.first_own_line.is_none() {
            self.copied_at = at;
        } else if is_own_turn {
            self.copied_at = None;
        }
        let follows = |(copied, at): (DateTime<Utc>, DateTime<Utc>)| {
            (0..COPY_PAUSES_MS).contains(&(at - copied).num_milliseconds())
        };
        self.copied_at = self.copied_at.zip(at).filter(|t| follows(*t)).map(|t| t.1);
        self.copied_at.is_some()
    }

    fn take_token_delta(
        &mut self,
        payload: &Value,
    ) -> Option<(CodexTokenTotals, CodexTokenTotals)> {
        let info = payload.get("info")?;
        let cur = CodexTokenTotals::read(info.get("total_token_usage")?);
        if self.is_in_copied_history {
            self.totals = cur;
            return None;
        }
        if self.continues_older_totals && cur != self.totals {
            self.continues_older_totals = false;
            if let Some(last) = info.get("last_token_usage").filter(|l| l.is_object()) {
                let last = CodexTokenTotals::read(last);
                self.totals = cur.clone();
                return (last != CodexTokenTotals::default()).then_some((last, cur));
            }
        }
        let prev = &self.totals;
        let added = CodexTokenTotals {
            input: cur.input.saturating_sub(prev.input).max(0),
            cached_input: cur.cached_input.saturating_sub(prev.cached_input).max(0),
            cache_write: cur.cache_write.saturating_sub(prev.cache_write).max(0),
            output: cur.output.saturating_sub(prev.output).max(0),
            reasoning: cur.reasoning.saturating_sub(prev.reasoning).max(0),
        };
        if added == CodexTokenTotals::default() {
            return None;
        }
        self.totals = cur.clone();
        Some((added, cur))
    }
}

pub(crate) fn codex_texts<'a>(payload: Option<&'a Value>, key: &str) -> Vec<&'a str> {
    match payload.and_then(|p| p.get(key)) {
        Some(Value::String(s)) => vec![s],
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect(),
        _ => Vec::new(),
    }
}

fn joined(texts: &[&str]) -> String {
    let texts: Vec<&str> = texts.iter().copied().filter(|t| !t.is_empty()).collect();
    texts.join("\n")
}

// why: Codex sends its own setup text in the user's name; newer versions label each part, older ones only use tags
pub(crate) fn codex_typed_texts<'a>(payload: Option<&Value>, texts: &[&'a str]) -> Vec<&'a str> {
    const OWN_TEXT: [&str; 6] = [
        "<environment_context>",
        "<user_instructions>",
        "<recommended_plugins>",
        "<subagent_notification>",
        "<turn_aborted>",
        "# AGENTS.md instructions",
    ];
    let labels = payload
        .and_then(|p| p.pointer("/internal_chat_message_metadata_passthrough/content_item_kinds"))
        .and_then(Value::as_array);
    let typed = |(i, text): (usize, &&'a str)| {
        let own = OWN_TEXT.iter().any(|t| text.trim_start().starts_with(t));
        let label = labels.and_then(|l| l.get(i)).and_then(Value::as_str);
        let is_typed = label.map_or(!own, |l| l == "user.text" || (l == "unknown" && !own));
        is_typed.then_some(*text)
    };
    texts.iter().enumerate().filter_map(typed).collect()
}

fn codex_call(call_id: Option<&str>, name: &str) -> ToolCallRecord {
    ToolCallRecord {
        started_session_uid: None,
        call_id: call_id.map(str::to_string),
        tool_name: name.to_string(),
        status: ToolStatus::Ok,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    }
}

fn patched_files(patch: &str, out: &mut Vec<FileTouchRecord>) {
    for (mark, op) in [
        ("*** Add File: ", FileOp::Write),
        ("*** Update File: ", FileOp::Edit),
        ("*** Delete File: ", FileOp::Delete),
    ] {
        let paths = patch.lines().filter_map(|l| l.strip_prefix(mark));
        out.extend(paths.map(|p| FileTouchRecord {
            path_rel: p.trim().to_string(),
            op,
        }));
    }
}

// why: a helper can start with a copy of the chat, so `forked_from_id` alone does not make a fork
fn codex_parent(meta: &Value) -> Option<(&str, SessionLink)> {
    [
        ("/parent_thread_id", SessionLink::SubAgent),
        (
            "/source/subagent/thread_spawn/parent_thread_id",
            SessionLink::SubAgent,
        ),
        ("/forked_from_id", SessionLink::Fork),
        ("/session_id", SessionLink::SubAgent),
    ]
    .into_iter()
    .find_map(|(field, link)| {
        let id = meta.pointer(field)?.as_str().filter(|id| !id.is_empty())?;
        Some((id, link))
    })
}

fn codex_agent_in(output: &str) -> Option<String> {
    let answer: Value = output
        .trim_start()
        .starts_with("{\"agent_id\"")
        .then(|| serde_json::from_str(output).ok())??;
    let id = answer["agent_id"].as_str()?;
    Some(id.to_string()).filter(|id| !id.is_empty())
}

fn codex_started_thread(payload: &Value) -> Option<(&str, &str)> {
    let item = payload.get("item")?;
    let thread = match item["type"].as_str()? {
        "CollabAgentToolCall" if item["tool"] == "spawn_agent" => {
            item["receiver_thread_ids"].get(0)?
        }
        "SubAgentActivity" if item["kind"] == "started" => &item["agent_thread_id"],
        _ => return None,
    };
    Some((item["id"].as_str()?, thread.as_str()?))
}

pub fn parse_codex_line(
    namespace: &str,
    fallback_session_id: &str,
    line_num: i64,
    raw_line: &str,
    fallback_time: DateTime<Utc>,
    state: &mut CodexRolloutState,
    repo_of: impl FnOnce(&str) -> Option<String>,
) -> Option<ParsedBatchFragment> {
    let mut val: Value = serde_json::from_str(raw_line).ok()?;
    if let Some(old) = &mut state.old_form {
        val = old.modernise(val);
    }
    let own_time = parse_timestamp(val.get("timestamp"));
    let occurred_at = own_time.unwrap_or(fallback_time);
    let top_type = val.get("type").and_then(Value::as_str).unwrap_or("meta");
    let payload = val.get("payload");
    let subtype = payload
        .and_then(|p| p.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let field = |key: &str| {
        payload
            .and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let opens_file = state.thread_id.is_none();
    let ext_session = state
        .thread_id
        .get_or_insert_with(|| {
            // why: `session_id` is the root thread that subagents share, and elsewhere `id` is an item
            field("id")
                .filter(|_| top_type == "session_meta")
                .or_else(|| field("session_id"))
                .unwrap_or(fallback_session_id)
                .to_string()
        })
        .clone();
    let session_uid = derive_session_uid(namespace, HarnessKind::Codex, &ext_session);

    let parent = payload
        .filter(|_| opens_file && top_type == "session_meta")
        .and_then(codex_parent)
        .filter(|(parent, _)| *parent != ext_session);

    // why: a helper with a name got its task in encrypted form, so no message of its log can be the title
    let task_name = field("agent_path")
        .filter(|_| opens_file && top_type == "session_meta")
        .and_then(|path| path.rsplit('/').next())
        .filter(|name| !name.is_empty());

    if let Some(payload) = payload {
        let ordinal = val.get("ordinal").and_then(Value::as_i64);
        state.follow_copied_history(opens_file, ordinal, (top_type, subtype), payload);
    }
    let mut why_left_out = None;
    if let Some(old) = &state.old_form {
        state.is_in_copied_history = old.is_in_copy();
        why_left_out = old.why_left_out();
    }

    let is_copy = state.is_written_with_the_copy(opens_file, (top_type, subtype), own_time)
        || state.is_in_copied_history;

    // why: other lines carry the folder a single command ran in, which may be another repo
    let cwd = field("cwd")
        .filter(|_| opens_file || top_type == "turn_context" || state.old_form.is_some());
    let mut model = field("model").map(str::to_string);
    if model.is_some() {
        state.model.clone_from(&model);
    }

    let mut event_kind = EventKind::Meta;
    let mut role = None;
    let mut text_body = String::new();
    let mut tool_call = None;
    let mut usage = None;
    let mut files_touched = Vec::new();
    let mut is_repeated = false;

    let previous = state.last_message.take();
    let said = |role: &str, text: &str, state: &mut CodexRolloutState| {
        let this = (
            top_type.to_string(),
            format!("{role}:{}", blake3_hex(text.trim().as_bytes())),
        );
        let copy = previous
            .as_ref()
            .is_some_and(|(from, what)| *from != this.0 && *what == this.1);
        if !copy && !text.trim().is_empty() {
            state.last_message = Some(this);
        }
        copy
    };

    match (top_type, subtype) {
        ("event_msg", "user_message") => {
            event_kind = EventKind::UserMsg;
            role = Some("user".into());
            text_body = payload
                .and_then(|p| p.get("message").or_else(|| p.get("text")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            is_repeated = said("user", &text_body, state);
        }
        ("event_msg", "agent_message") => {
            event_kind = EventKind::AssistantMsg;
            role = Some("assistant".into());
            text_body = payload
                .and_then(|p| p.get("message").or_else(|| p.get("text")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            is_repeated = said("assistant", &text_body, state);
        }
        ("event_msg", "token_count") => {
            event_kind = EventKind::Usage;
            model = model.or_else(|| state.model.clone());
            if let Some((added, total)) = payload.and_then(|p| state.take_token_delta(p)) {
                let count = |n| token_count(Some(n));
                usage = Some(UsageRecord {
                    dedup_key: format!(
                        "codex:{ext_session}:tot:{}:{}:{}",
                        total.input, total.output, total.reasoning
                    ),
                    // why: Codex counts tokens read from and written to a cache as input too, other tools keep them apart
                    input_tokens: (count(added.input)
                        - count(added.cached_input)
                        - count(added.cache_write))
                    .max(0),
                    output_tokens: count(added.output),
                    cache_read_tokens: count(added.cached_input),
                    cache_write_tokens: count(added.cache_write),
                    reasoning_tokens: count(added.reasoning),
                });
            }
        }
        ("response_item", "reasoning") => {
            event_kind = EventKind::Thinking;
            role = Some("assistant".into());
            text_body = joined(&codex_texts(payload, "summary"));
        }
        ("response_item", "function_call") => {
            event_kind = EventKind::ToolCall;
            role = Some("assistant".into());
            let name = payload
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("function_call")
                .to_string();
            let call_id = payload
                .and_then(|p| p.get("call_id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let args = payload
                .and_then(|p| p.get("arguments"))
                .map(|a| compact_preview(a, 240))
                .unwrap_or_default();
            if let Some(arg_val) = payload
                .and_then(|p| p.get("arguments"))
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            {
                extract_file_touches(&name, &arg_val, &mut files_touched);
            }
            text_body = format!("{name}({args})");
            tool_call = Some(ToolCallRecord {
                started_session_uid: None,
                call_id,
                tool_name: name,
                status: ToolStatus::Ok,
                exit_code: None,
                duration_ms: None,
                error_fingerprint: None,
                error_summary: None,
            });
        }
        ("response_item", "custom_tool_call") => {
            event_kind = EventKind::ToolCall;
            role = Some("assistant".into());
            let name = field("name").unwrap_or("custom_tool_call");
            let input = field("input").unwrap_or("");
            patched_files(input, &mut files_touched);
            text_body = format!("{name}({})", truncate_chars(input, 240));
            tool_call = Some(codex_call(field("call_id"), name));
        }
        ("response_item", "local_shell_call") => {
            event_kind = EventKind::ToolCall;
            role = Some("assistant".into());
            let action = payload.and_then(|p| p.get("action"));
            let action = action.map(|a| compact_preview(a, 240)).unwrap_or_default();
            text_body = format!("local_shell({action})");
            tool_call = Some(codex_call(field("call_id"), "local_shell"));
        }
        ("response_item", "web_search_call") => {
            event_kind = EventKind::ToolCall;
            role = Some("assistant".into());
            let action = payload.and_then(|p| p.get("action"));
            let action = action.map(|a| compact_preview(a, 240)).unwrap_or_default();
            text_body = format!("web_search({action})");
            tool_call = Some(codex_call(field("call_id"), "web_search"));
        }
        ("response_item", "function_call_output" | "custom_tool_call_output") => {
            event_kind = EventKind::ToolResult;
            role = Some("tool".into());
            let texts = codex_texts(payload, "output");
            let output = joined(&texts);
            text_body = truncate_chars(&output, 512);
            let exit_code = worst_codex_exit_code(&texts);
            let failed = output.starts_with("failed in sandbox ")
                || output
                    .get(..6)
                    .is_some_and(|start| start.eq_ignore_ascii_case("error:"));
            if exit_code.is_some_and(|c| c != 0) || failed {
                let summary = truncate_chars(&output, 400);
                tool_call = Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: field("call_id").map(str::to_string),
                    tool_name: "function_call_output".into(),
                    status: ToolStatus::Error,
                    exit_code: exit_code.or(Some(1)),
                    duration_ms: None,
                    error_fingerprint: Some(derive_error_fingerprint(
                        "function_call_output",
                        &summary,
                    )),
                    error_summary: Some(summary),
                });
            } else if let Some(thread) = codex_agent_in(&output) {
                // why: older versions name the new helper only in the answer to the call
                tool_call = Some(ToolCallRecord {
                    started_session_uid: Some(derive_session_uid(
                        namespace,
                        HarnessKind::Codex,
                        &thread,
                    )),
                    ..codex_call(field("call_id"), "function_call_output")
                });
            }
        }
        ("response_item", "message") => {
            let r = field("role").unwrap_or("assistant");
            role = Some(r.to_string());
            let texts = codex_texts(payload, "content");
            let typed = codex_typed_texts(payload, &texts);
            (event_kind, text_body) = match r {
                "user" if !typed.is_empty() => (EventKind::UserMsg, joined(&typed)),
                "assistant" => (EventKind::AssistantMsg, joined(&texts)),
                _ => (EventKind::Meta, joined(&texts)),
            };
            if event_kind != EventKind::Meta {
                is_repeated = said(r, &text_body, state);
            }
        }
        ("event_msg", "item_completed") => {
            text_body = format!("{top_type}:{subtype}");
            tool_call = payload
                .and_then(codex_started_thread)
                .map(|(call, thread)| {
                    let started = derive_session_uid(namespace, HarnessKind::Codex, thread);
                    ToolCallRecord {
                        started_session_uid: Some(started),
                        ..codex_call(Some(call), "spawn_agent")
                    }
                });
        }
        _ => {
            text_body = format!("{top_type}:{subtype}");
        }
    }

    // why: some versions log a message twice in a row, as an event and as an item
    if is_repeated || state.is_in_copied_history {
        event_kind = EventKind::Meta;
        text_body = format!("{top_type}:{subtype}");
        tool_call = None;
        files_touched.clear();
    }

    let source_key = format!(
        "{top_type}:{subtype}:{line_num}:{}",
        &blake3_hex(raw_line.as_bytes())[..12]
    );

    let folder_of = |v: &Value| Some(v.get("cwd")?.as_str()?.to_string());
    let mut frag = ParsedBatchFragment {
        command_folder: match subtype {
            "function_call" => field("arguments")
                .and_then(|a| serde_json::from_str::<Value>(a).ok())
                .and_then(|a| Some(a.get("workdir")?.as_str()?.to_string())),
            "local_shell_call" => payload
                .and_then(|p| p.pointer("/action/working_directory")?.as_str())
                .map(str::to_string),
            "item_completed" => payload.and_then(|p| folder_of(p.get("item")?)),
            "exec_command_begin" | "exec_command_end" => payload.and_then(folder_of),
            _ => None,
        },
        is_undated: own_time.is_none(),
        is_copy,
        ..ParsedBatchFragment::default()
    };
    frag.sessions.insert(
        session_uid.clone(),
        SessionUpsert {
            session_uid: session_uid.clone(),
            harness: HarnessKind::Codex,
            external_session_id: ext_session,
            parent_session_uid: parent
                .map(|(id, _)| derive_session_uid(namespace, HarnessKind::Codex, id)),
            parent_link: parent.map(|(_, link)| link),
            parent_call_id: None,
            title: task_name.map(str::to_string),
            repo_slug: cwd
                .and_then(repo_of)
                .filter(|_| why_left_out.is_none())
                .or(why_left_out.map(str::to_string)),
            git_branch: None,
            cwd_hash: cwd.map(|c| blake3_hex(c.as_bytes())[..16].to_string()),
            primary_model: model.clone(),
            visibility: None,
            title_from_tool: false,
            started_at: occurred_at,
        },
    );
    frag.events.push(EventRecord {
        event_uid: derive_event_uid(&session_uid, &source_key),
        session_uid,
        seq_num: line_num,
        parent_event_uid: None,
        event_kind,
        role,
        model,
        occurred_at,
        text_body,
        tool_call,
        usage,
        files_touched,
        redaction_count: 0,
        raw_verbatim_json: raw_line.to_string(),
        duration_ms: None,
        ttft_ms: None,
        cost_usd: None,
        cost_estimated: None,
        span_kind: None,
    });
    Some(frag)
}

fn m_str<'a>(val: Option<&'a Value>, key: &str) -> Option<&'a str> {
    val.and_then(|v| v.get(key)).and_then(Value::as_str)
}

// why: Pi names a parent by its file, `<timestamp>_<session id>.jsonl`
fn pi_session_id_in(parent: &str) -> &str {
    let name = parent.rsplit(['/', '\\']).next().unwrap_or(parent);
    let stem = name.strip_suffix(".jsonl").unwrap_or(name);
    stem.split_once('_').map_or(stem, |(_, id)| id)
}

fn pi_text(content: &Value) -> String {
    let blocks = content.as_array().into_iter().flatten();
    let texts = blocks.filter_map(|b| b.get("text")?.as_str());
    content
        .as_str()
        .into_iter()
        .chain(texts)
        .collect::<Vec<_>>()
        .join("\n")
}

struct PiPart {
    kind: EventKind,
    text: String,
    tool_call: Option<ToolCallRecord>,
    files: Vec<FileTouchRecord>,
    raw: Vec<Value>,
}

// why: one Pi message can hold thoughts, a reply and several tool calls
fn pi_parts(kind: EventKind, content: Option<&Value>) -> Vec<PiPart> {
    let part = |kind, text: &str| PiPart {
        kind,
        text: text.to_string(),
        tool_call: None,
        files: Vec::new(),
        raw: Vec::new(),
    };
    let mut parts: Vec<PiPart> = Vec::new();
    let text = content.and_then(Value::as_str);
    parts.extend(text.map(|t| part(kind, t)));
    for block in content.and_then(Value::as_array).into_iter().flatten() {
        let (kind, text) = match block["type"].as_str().unwrap_or("text") {
            "text" => (kind, block["text"].as_str()),
            "thinking" => (EventKind::Thinking, block["thinking"].as_str()),
            "toolCall" | "tool_use" => {
                let name = block["name"].as_str().unwrap_or("unknown");
                let args = block.get("arguments").or_else(|| block.get("input"));
                let args = args.unwrap_or(&Value::Null);
                let text = format!("{name}({})", compact_preview(args, 1024));
                let mut call = part(EventKind::ToolCall, &text);
                extract_file_touches(name, args, &mut call.files);
                call.tool_call = Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: block["id"].as_str().map(str::to_string),
                    tool_name: name.to_string(),
                    status: ToolStatus::Unknown,
                    exit_code: None,
                    duration_ms: None,
                    error_fingerprint: None,
                    error_summary: None,
                });
                call.raw.push(block.clone());
                parts.push(call);
                continue;
            }
            _ => continue,
        };
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        match parts.last_mut().filter(|p| p.kind == kind) {
            Some(last) => {
                last.text.push('\n');
                last.text.push_str(text);
            }
            None => parts.push(part(kind, text)),
        }
        if let Some(last) = parts.last_mut() {
            last.raw.push(block.clone());
        }
    }
    if parts.is_empty() {
        parts.push(part(kind, ""));
    }
    parts
}

fn pi_failure(msg: &Value) -> Option<PiPart> {
    let reason = msg["stopReason"].as_str()?;
    let kind = match reason {
        "error" => EventKind::Error,
        // why: the user stopped this turn, so it is not a failure to list or export
        "aborted" => EventKind::Meta,
        _ => return None,
    };
    let said = msg["errorMessage"]
        .as_str()
        .filter(|t| !t.trim().is_empty());
    Some(PiPart {
        kind,
        text: said.unwrap_or(reason).to_string(),
        tool_call: None,
        files: Vec::new(),
        raw: vec![json!({"stopReason": reason, "errorMessage": said})],
    })
}

pub fn parse_pi_line(
    namespace: &str,
    session_id: &str,
    line_num: i64,
    raw_line: &str,
    fallback_time: DateTime<Utc>,
    repo_slug: Option<String>,
) -> Option<ParsedBatchFragment> {
    let val: Value = serde_json::from_str(raw_line).ok()?;
    let rec_type = val.get("type").and_then(Value::as_str).unwrap_or("");
    let ext_session = val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(session_id);
    let session_uid = derive_session_uid(namespace, HarnessKind::Pi, ext_session);
    let own_time = parse_timestamp(val.get("timestamp"));
    let ts = own_time.unwrap_or(fallback_time);

    let mut frag = ParsedBatchFragment {
        is_undated: own_time.is_none(),
        ..ParsedBatchFragment::default()
    };
    let msg = val.get("message");
    let model = msg
        .and_then(|m| m.get("model"))
        .or_else(|| val.get("model"))
        .or_else(|| val.get("modelId"))
        .and_then(Value::as_str)
        .map(str::to_string);

    frag.sessions.insert(
        session_uid.clone(),
        SessionUpsert {
            session_uid: session_uid.clone(),
            harness: HarnessKind::Pi,
            external_session_id: ext_session.to_string(),
            parent_session_uid: val
                .get("parentSession")
                .and_then(Value::as_str)
                .map(|p| derive_session_uid(namespace, HarnessKind::Pi, pi_session_id_in(p))),
            parent_link: val
                .get("parentSession")
                .and_then(Value::as_str)
                .map(|_| SessionLink::Fork),
            parent_call_id: None,
            title: None,
            repo_slug,
            git_branch: None,
            cwd_hash: val
                .get("cwd")
                .and_then(Value::as_str)
                .map(|c| blake3_hex(c.as_bytes())),
            primary_model: model.clone(),
            visibility: None,
            title_from_tool: false,
            started_at: ts,
        },
    );

    let entry_id = val
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("line:{line_num}"));
    let event_uid = derive_event_uid(&session_uid, &format!("pi:{entry_id}"));
    let parent_event_uid = val
        .get("parentId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|pid| derive_event_uid(&session_uid, &format!("pi:{pid}")));

    let first_seq = line_num.saturating_mul(1000);
    if msg.is_none() || msg.and_then(|m| m.get("role")?.as_str()) == Some("system") {
        let note = val.get("summary").or_else(|| val.get("content"));
        let note = note.map(pi_text).unwrap_or_default();
        frag.events.push(EventRecord {
            event_uid,
            session_uid,
            seq_num: first_seq,
            parent_event_uid,
            event_kind: EventKind::Meta,
            role: Some("system".into()),
            model,
            occurred_at: ts,
            text_body: format!("pi:{rec_type}\n{note}").trim_end().to_string(),
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: raw_line.to_string(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
        return Some(frag);
    }

    let role = msg
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("assistant");

    let kind = match role {
        "user" => EventKind::UserMsg,
        "toolResult" | "tool" => EventKind::ToolResult,
        _ => EventKind::AssistantMsg,
    };
    let mut parts = pi_parts(kind, msg.and_then(|m| m.get("content")));
    if let Some(failure) = msg.filter(|_| role == "assistant").and_then(pi_failure) {
        parts.retain(|p| !p.text.is_empty());
        parts.push(failure);
    }

    if role == "toolResult" || role == "tool" {
        let is_err = msg
            .and_then(|m| m.get("isError"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tname = msg
            .and_then(|m| m.get("toolName"))
            .and_then(Value::as_str)
            .unwrap_or("pi_tool")
            .to_string();
        let body = parts[0].text.clone();
        if is_err {
            parts[0].kind = EventKind::Error;
        }
        parts[0].tool_call = Some(ToolCallRecord {
            started_session_uid: None,
            call_id: msg
                .and_then(|m| m.get("toolCallId"))
                .and_then(Value::as_str)
                .map(str::to_string),
            tool_name: tname.clone(),
            status: if is_err {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            },
            exit_code: None,
            duration_ms: None,
            error_fingerprint: if is_err {
                Some(derive_error_fingerprint(&tname, &body))
            } else {
                None
            },
            error_summary: if is_err {
                Some(truncate_chars(&body, 512))
            } else {
                None
            },
        });
    }

    let mut usage = msg.and_then(|m| m.get("usage")).and_then(|u| {
        let input = token_count(
            u.get("input")
                .or_else(|| u.get("input_tokens"))
                .and_then(Value::as_i64),
        );
        let output = token_count(
            u.get("output")
                .or_else(|| u.get("output_tokens"))
                .and_then(Value::as_i64),
        );
        let cache_read = token_count(
            u.get("cacheRead")
                .or_else(|| u.get("cache_read_input_tokens"))
                .and_then(Value::as_i64),
        );
        let cache_write = token_count(
            u.get("cacheWrite")
                .or_else(|| u.get("cache_creation_input_tokens"))
                .and_then(Value::as_i64),
        );
        if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
            return None;
        }
        Some(UsageRecord {
            // why: a fork copies its parent's entries, ids and times included, into a new session
            dedup_key: format!("pi:{entry_id}:{}", ts.timestamp_millis()),
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            reasoning_tokens: 0,
        })
    });

    for (n, part) in (0i64..).zip(parts) {
        let is_first = n == 0;
        frag.events.push(EventRecord {
            event_uid: if is_first {
                event_uid.clone()
            } else {
                derive_event_uid(&session_uid, &format!("pi:{entry_id}:{n}"))
            },
            session_uid: session_uid.clone(),
            seq_num: first_seq + n.min(999),
            parent_event_uid: if is_first {
                parent_event_uid.clone()
            } else {
                Some(event_uid.clone())
            },
            event_kind: part.kind,
            role: Some(role.to_string()),
            model: model.clone(),
            occurred_at: ts,
            text_body: part.text,
            tool_call: part.tool_call,
            usage: usage.take(),
            files_touched: part.files,
            redaction_count: 0,
            raw_verbatim_json: if is_first {
                raw_line.to_string()
            } else {
                json!({"id": entry_id, "content": part.raw}).to_string()
            },
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
    }
    Some(frag)
}

pub(crate) fn extract_generic_usage(u: &Value, dedup_key: &str) -> Option<UsageRecord> {
    let input = token_count(
        u.get("input_tokens")
            .or_else(|| u.get("inputTokens"))
            .or_else(|| u.get("promptTokens"))
            .or_else(|| u.get("prompt_tokens"))
            .and_then(Value::as_i64),
    );
    let output = token_count(
        u.get("output_tokens")
            .or_else(|| u.get("outputTokens"))
            .or_else(|| u.get("completionTokens"))
            .or_else(|| u.get("completion_tokens"))
            .and_then(Value::as_i64),
    );
    let cache_read = token_count(
        u.get("cache_read_input_tokens")
            .or_else(|| u.get("cacheReadInputTokens"))
            .or_else(|| u.get("cachedTokens"))
            .or_else(|| u.get("cached_tokens"))
            .and_then(Value::as_i64),
    );
    let cache_write = token_count(
        u.get("cache_creation_input_tokens")
            .or_else(|| u.get("cacheCreationInputTokens"))
            .and_then(Value::as_i64),
    );
    let reasoning = token_count(
        u.get("reasoning_tokens")
            .or_else(|| u.get("reasoningTokens"))
            .and_then(Value::as_i64),
    );
    if [input, output, cache_read, cache_write, reasoning] == [0; 5] {
        return None;
    }
    Some(UsageRecord {
        dedup_key: dedup_key.to_string(),
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: reasoning,
    })
}

pub(crate) fn parse_timestamp(val: Option<&Value>) -> Option<DateTime<Utc>> {
    let v = val?;
    if let Some(s) = v.as_str() {
        return DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
    }
    if let Some(n) = v.as_i64() {
        if n > 100_000_000_000 {
            return Utc.timestamp_millis_opt(n).single();
        }
        return Utc.timestamp_opt(n, 0).single();
    }
    None
}

pub(crate) fn extract_file_touches(tool_name: &str, input: &Value, out: &mut Vec<FileTouchRecord>) {
    let op = match tool_name.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "read_file_v2" | "view_file" | "view" | "read_text_file" => {
            FileOp::Read
        }
        "write" | "write_file" | "create_file" => FileOp::Write,
        "edit"
        | "edit_file"
        | "edit_file_v2"
        | "search_replace"
        | "multiedit"
        | "apply_patch"
        | "replace_string_in_file"
        | "edit_text_file"
        | "str_replace"
        | "strreplace"
        | "replace" => FileOp::Edit,
        "delete" | "remove_file" => FileOp::Delete,
        "grep" | "glob" | "ripgrep" => FileOp::Grep,
        _ => return,
    };
    for field in [
        "file_path",
        "path",
        "Path",
        "TargetFile",
        "filename",
        "filePath",
        "target_file",
        "targetFile",
        "relativeWorkspacePath",
        "uri",
    ] {
        if let Some(p) = input.get(field).and_then(Value::as_str)
            && !p.is_empty()
        {
            out.push(FileTouchRecord {
                path_rel: p.to_string(),
                op,
            });
            break;
        }
    }
}

static PREVIEW_REDACTOR: OnceLock<Redactor> = OnceLock::new();

pub fn set_preview_redactor(redactor: Redactor) {
    let _ = PREVIEW_REDACTOR.set(redactor);
}

pub(crate) fn exit_code(code: &Value) -> Option<i32> {
    same_bits(code.as_i64()?)
}

pub(crate) fn exit_code_in(text: &str) -> Option<i32> {
    same_bits(text.trim().parse().ok()?)
}

// why: Windows codes take all 32 bits without a sign, such as 3221225786 for Ctrl+C
pub(crate) fn same_bits(code: i64) -> Option<i32> {
    i32::try_from(code)
        .or_else(|_| u32::try_from(code).map(u32::cast_signed))
        .ok()
}

pub(crate) fn compact_preview(v: &Value, max_chars: usize) -> String {
    match v {
        Value::String(st) => truncate_chars(st, max_chars),
        other => truncate_chars(&serde_json::to_string(other).unwrap_or_default(), max_chars),
    }
}

// why: a secret cut in half no longer matches its rule, so scrub the whole text before cutting it
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let redactor = PREVIEW_REDACTOR.get_or_init(|| {
        Redactor::compile(&RedactionPolicy::default(), [0x5a; 32])
            .unwrap_or_else(|e| panic!("built-in redaction rules: {e}"))
    });
    let clean = redactor
        .scrub_json_str(s, false)
        .map_or_else(|_| redactor.scrub_text(s, false).text, |r| r.text);
    let mut out: String = clean.chars().take(max_chars).collect();
    if clean.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod fuzz_tests {
    use super::*;

    #[test]
    fn deterministic_parser_fuzz_1000_hostile_inputs_never_panic() {
        let mut seed: u64 = 0x5EED_CAFE_BAAD_F00D;
        let corpus = [
            "{}",
            "[]",
            "null",
            "\"raw-string\"",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Edit\",\"input\":{\"file_path\":\"\u{202e}evil.rs\"}}]}}",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":-999999999,\"output_tokens\":9999999999999}}}}",
            "{\"resourceLogs\":[{\"scopeLogs\":[{\"logRecords\":[{\"timeUnixNano\":\"not-a-num\",\"body\":{\"stringValue\":\"hi\"}}]}]}]}",
            "{\"resourceSpans\":[{\"scopeSpans\":[{\"spans\":[{\"startTimeUnixNano\":123,\"name\":null}]}]}]}",
            "[{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":1,\"name\":\"Read\",\"input\":\"not-obj\"}]}]",
            "{\"type\":\"message\",\"id\":\"m1\",\"parentId\":42,\"message\":{\"role\":\"user\",\"content\":null}}",
            "# aider chat started at not-a-date\n\n#### prompt\n\0\u{202e}body",
            "{\"messages\":[{\"type\":\"gemini\",\"content\":[1,2,3],\"tokens\":{\"input\":-1}}]}",
            "{\"text\":\"a\\u0000b\",\"timestamp\":99999999999999999999999}",
        ];
        let t = DateTime::UNIX_EPOCH;
        let mut codex_state = CodexRolloutState::default();
        for i in 0..1000usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let base = corpus[i % corpus.len()];
            let cut = ((seed >> 16) as usize) % (base.len() + 1);
            let mut safe_cut = cut.min(base.len());
            while safe_cut > 0 && !base.is_char_boundary(safe_cut) {
                safe_cut -= 1;
            }
            let mutated = if (seed & 1) == 0 {
                base[..safe_cut].to_string()
            } else {
                format!("{}{}\u{feff}", &base[..safe_cut], (seed % 97))
            };
            let _ = parse_claude_code_line("fuzz", "s1", None, i as i64, &mutated, t, None);
            let _ = parse_codex_line(
                "fuzz",
                "s1",
                i as i64,
                &mutated,
                t,
                &mut codex_state,
                |_| None,
            );
            crate::cursor::tests::parse_anything(&mutated);
            crate::gemini::tests::parse_anything(&mutated);
            crate::json_lines::JsonLines::new("fuzz", None).add_line(mutated.as_bytes());
            let _ = parse_pi_line("fuzz", "s1", i as i64, &mutated, t, None);
            crate::goose::tests::parse_anything(&mutated);
        }
    }

    // why: every input here once stopped a reader; `bash fuzz/run.sh <target>` looks for more
    #[test]
    fn inputs_that_stopped_a_reader_are_read() {
        const MOST: i64 = i64::MAX;
        const LEAST: i64 = i64::MIN;
        let codex = |counts: Value| {
            let info = json!({"total_token_usage": counts});
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": info}})
                .to_string()
        };
        let t = DateTime::UNIX_EPOCH;
        let mut state = CodexRolloutState::default();
        let mut used = |line: &str| {
            let read = parse_codex_line("fuzz", "s1", 1, line, t, &mut state, |_| None);
            read.unwrap().events[0].usage.clone()
        };
        used(&codex(json!({"input_tokens": LEAST, "output_tokens": 1})));
        let most = used(&codex(json!({"input_tokens": MOST, "output_tokens": 1})));
        assert_eq!(most.unwrap().input_tokens, 0);
        used(&codex(json!({
            "input_tokens": MOST, "cached_input_tokens": MOST, "cache_write_input_tokens": MOST,
        })));

        let all = json!({"input_tokens": MOST, "output_tokens": 5, "cached_tokens": MOST,
            "input_tokens_details": {"cached_tokens": MOST}});
        let line = json!({"role": "assistant", "content": "x", "usage": all});
        let mut generic = crate::json_lines::JsonLines::new("fuzz", None);
        generic.add_line(line.to_string().as_bytes());
        let usage = generic.take().1.remove(0).usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (0, 5));
        assert_eq!(usage.cache_read_tokens, 0);

        let mut old = CodexRolloutState {
            old_form: Some(OldLog::default()),
            ..CodexRolloutState::default()
        };
        for line in ["\"x\"", "[1]", "7", "true", "null"] {
            let read = parse_codex_line("fuzz", "s1", 1, line, t, &mut old, |_| None);
            assert_eq!(read.unwrap().events[0].event_kind, EventKind::Meta);
        }

        for raw in [
            json!({"workspaceIdentifier": {"uri": {"scheme": "file", "path": "\u{e9}:"}}}),
            json!({"tokenCount": {"inputTokens": MOST, "outputTokens": MOST}}),
        ] {
            crate::cursor::tests::parse_anything(&raw.to_string());
        }
        let tokens = json!({"input": MOST, "tool": MOST});
        let chat = json!({"messages": [{"type": "gemini", "content": "x", "tokens": tokens}]});
        crate::gemini::tests::parse_anything(&chat.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_exit_codes_keep_their_bits() {
        let codes = [
            json!(3_221_225_786_u32),
            json!(-1),
            json!(0),
            json!(1_i64 << 40),
            json!("1"),
        ];
        let kept = codes.map(|c| exit_code(&c));
        assert_eq!(kept, [Some(-1_073_741_510), Some(-1), Some(0), None, None]);
        let told = codex_exit_code("Process exited with code 3221225786\nOutput:\n^C");
        assert_eq!(told, Some(-1_073_741_510));
    }
}
