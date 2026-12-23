use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map, Value, json};
use tapekeep_schema::{
    EventKind, HarnessKind, SessionLink, SessionUpsert, ToolStatus, UsageRecord, blake3_hex,
    derive_error_fingerprint, derive_session_uid,
};
use tapekeep_spool::SourceCheckpoint;

use crate::cline::{Body, Message, MessageReader, only_new, read_json_beside, text_at};
use crate::parsers::{exit_code_in, parse_timestamp, truncate_chars};
use crate::safe_fs::{
    MAX_SAFE_FILE_BYTES, normalize_git_remote_url, open_regular_path, resolve_repo_context,
};
use crate::{DiscoveredSource, HarnessError, PollOutput};

const TYPED_TAGS: [&str; 4] = ["task", "feedback", "user_message", "answer"];
const NOT_TYPED: [&str; 7] = [
    "<environment_details>",
    "# task_progress",
    "[ERROR]",
    "[TASK RESUMPTION]",
    "[SYSTEM]",
    "The user has provided feedback",
    "# TODO LIST",
];
const LISTED_AFTER_SECS: i64 = 30;
const FAILED: [&str; 2] = ["The tool execution failed", "Error executing"];
const XML_TOOLS: [&str; 26] = [
    "execute_command",
    "read_file",
    "write_to_file",
    "replace_in_file",
    "apply_diff",
    "insert_content",
    "search_and_replace",
    "edit_file",
    "search_files",
    "list_files",
    "list_code_definition_names",
    "codebase_search",
    "browser_action",
    "use_mcp_tool",
    "access_mcp_resource",
    "load_mcp_documentation",
    "ask_followup_question",
    "attempt_completion",
    "plan_mode_respond",
    "act_mode_respond",
    "new_task",
    "use_subagents",
    "switch_mode",
    "update_todo_list",
    "fetch_instructions",
    "web_fetch",
];

pub(crate) fn poll_task(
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
    // why: older versions rewrite the file in place, so half a file means "read it again next time"
    let Ok(messages) = serde_json::from_str::<Vec<Value>>(&raw) else {
        return Ok(PollOutput::default());
    };
    let Some(task) = Task::load(&source.path, &messages) else {
        return Ok(PollOutput::default());
    };
    let task_id = source
        .path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("cline-task");
    let session_uid = derive_session_uid(namespace, HarnessKind::Cline, task_id);
    let mut reader = TaskReader {
        namespace,
        inner: MessageReader {
            session_uid: &session_uid,
            session_id: task_id,
            tool_names: HashMap::new(),
            events: Vec::new(),
            undated: HashSet::new(),
        },
        task: &task,
        model: None,
        last_xml_call: None,
        seen_keys: HashMap::new(),
        previous_reply: DateTime::UNIX_EPOCH,
        message_start: 0,
    };
    for (idx, msg) in messages.iter().enumerate() {
        reader.message(idx, msg);
    }
    let model = reader.model.clone();
    let events = reader.inner.events;
    let mut undated = reader.inner.undated;
    if !task.is_start_told {
        undated.insert(session_uid.clone());
    }

    let cwd = task.folder(&messages);
    let title = events
        .iter()
        .find(|e| e.event_kind == EventKind::UserMsg)
        .and_then(|e| e.text_body.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(|line| truncate_chars(line, 120));
    let session = SessionUpsert {
        harness: HarnessKind::Cline,
        external_session_id: task_id.to_string(),
        parent_session_uid: text_at(&task.history_item, "/parentTaskId")
            .map(|p| derive_session_uid(namespace, HarnessKind::Cline, p)),
        parent_link: text_at(&task.history_item, "/parentTaskId").map(|_| SessionLink::SubAgent),
        parent_call_id: None,
        title,
        repo_slug: cwd
            .and_then(|c| resolve_repo_context(Path::new(c)))
            .and_then(|r| r.repo_slug)
            .or_else(|| remote_url(&messages).and_then(normalize_git_remote_url))
            .or_else(|| source.repo_slug.clone()),
        git_branch: None,
        cwd_hash: cwd.map(|c| blake3_hex(c.as_bytes())[..16].to_string()),
        primary_model: model,
        visibility: None,
        title_from_tool: false,
        started_at: task.started_at,
        session_uid,
    };
    let out = only_new(source, prev, &ident, &raw, vec![session], events);
    Ok(PollOutput { undated, ..out }.mark_retelling())
}

struct Task {
    history_item: Value,
    requests: Vec<Request>,
    saved_at: Vec<(DateTime<Utc>, bool)>,
    started_at: DateTime<Utc>,
    is_start_told: bool,
}

enum Listed {
    Yes(Value),
    NotYet,
    Nowhere,
}

// why: the Kilo extension keeps its list of tasks only in VS Code's own database
fn listed_task(path: &Path) -> Listed {
    let mut folders = path.ancestors().skip(1);
    let task = folders.next().and_then(Path::file_name);
    let extension = folders.nth(1);
    let (Some(task), Some(extension)) = (task.and_then(|t| t.to_str()), extension) else {
        return Listed::Nowhere;
    };
    let db = extension.with_file_name("state.vscdb");
    let Some(name) = extension.file_name().and_then(|n| n.to_str()) else {
        return Listed::Nowhere;
    };
    if open_regular_path(&db, u64::MAX).is_err() {
        return Listed::Nowhere;
    }
    let Ok(stored) = stored_state(&db, name) else {
        return Listed::NotYet;
    };
    let stored: Value = stored
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let Some(tasks) = stored["taskHistory"].as_array() else {
        return Listed::Nowhere;
    };
    let found = tasks.iter().find(|t| t["id"] == task);
    found.map_or(Listed::NotYet, |t| Listed::Yes(t.clone()))
}

fn finished_subtask(result: &str) -> Option<&str> {
    let (id, _) = result
        .trim_start()
        .strip_prefix("Subtask ")?
        .split_once(" completed.")?;
    Some(id).filter(|id| !id.is_empty() && !id.contains(char::is_whitespace))
}

fn stored_state(db: &Path, extension: &str) -> rusqlite::Result<Option<String>> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 100;")?;
    conn.query_row(
        "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key = ?1 COLLATE NOCASE",
        [extension],
        |r| r.get(0),
    )
    .optional()
}

fn is_new(started_at: DateTime<Utc>) -> bool {
    let age = Utc::now().signed_duration_since(started_at).num_seconds();
    (0..LISTED_AFTER_SECS).contains(&age)
}

struct Request {
    ts: DateTime<Utc>,
    tokens: [i64; 4],
}

impl Task {
    fn load(path: &Path, messages: &[Value]) -> Option<Self> {
        let ui = read_json_beside(path, "ui_messages.json");
        let ui: &[Value] = ui
            .as_ref()
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let first_ui = ui.iter().find_map(|m| parse_timestamp(m.get("ts")));
        let time_of = |m: &Value| parse_timestamp(m.get("ts").or_else(|| m.get("timestamp")));
        let first_api = messages.iter().find_map(time_of);
        let folder_time = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|n| *n > 1_000_000_000_000)
            .and_then(DateTime::from_timestamp_millis);
        let begins_with_a_time = [ui.first(), messages.first()]
            .into_iter()
            .flatten()
            .any(|m| time_of(m).is_some());
        let told_start = [first_ui, first_api]
            .into_iter()
            .flatten()
            .min()
            .or(folder_time);
        let started_at = told_start
            .or_else(|| {
                let changed = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
                Some(changed.into())
            })
            .unwrap_or_else(Utc::now);

        let history_item = match read_json_beside(path, "history_item.json") {
            Some(item) => item,
            None => match listed_task(path) {
                Listed::Yes(item) => item,
                // why: the archive takes the parent only with the first copy of a session
                Listed::NotYet if is_new(started_at) => return None,
                Listed::NotYet | Listed::Nowhere => Value::Null,
            },
        };

        let mut last_ui_before = HashMap::new();
        for m in ui {
            if let (Some(index), Some(ts)) = (
                m.get("conversationHistoryIndex").and_then(Value::as_i64),
                parse_timestamp(m.get("ts")),
            ) {
                last_ui_before.insert(index + 1, ts);
            }
        }
        let mut last = started_at;
        let saved_at = messages
            .iter()
            .enumerate()
            .map(|(idx, m)| {
                let told = parse_timestamp(m.get("ts").or_else(|| m.get("timestamp")))
                    // why: Cline writes a message after the lines it showed for the one before
                    .or_else(|| last_ui_before.get(&(idx as i64)).copied());
                last = told.unwrap_or(last);
                (last, told.is_some())
            })
            .collect();
        let requests = ui
            .iter()
            .filter(|m| text_at(m, "/say") == Some("api_req_started"))
            .filter_map(|m| {
                let info: Value = serde_json::from_str(text_at(m, "/text")?).ok()?;
                let count = |k: &str| info.get(k).and_then(Value::as_i64).unwrap_or(0).max(0);
                let mut tokens = ["tokensIn", "tokensOut", "cacheReads", "cacheWrites"].map(count);
                // why: only Roo and Kilo name the protocol, and their input includes the cached part
                if info.get("apiProtocol").is_some() {
                    tokens[0] = (tokens[0] - tokens[2] - tokens[3]).max(0);
                }
                Some(Request {
                    ts: parse_timestamp(m.get("ts"))?,
                    tokens,
                })
            })
            .collect();
        Some(Self {
            history_item,
            requests,
            saved_at,
            started_at,
            is_start_told: begins_with_a_time
                || (first_ui.or(first_api).is_none() && folder_time.is_some()),
        })
    }

    fn folder<'a>(&'a self, messages: &'a [Value]) -> Option<&'a str> {
        environment(messages)
            .find_map(|env| {
                [
                    "# Current Working Directory (",
                    "# Current Workspace Directory (",
                ]
                .iter()
                .find_map(|heading| {
                    let line = env.split_once(heading)?.1.lines().next()?;
                    let path = line
                        .rsplit_once(") Files")
                        .or_else(|| line.rsplit_once(')'))?
                        .0;
                    Some(path.strip_prefix("Primary: ").unwrap_or(path).trim())
                })
            })
            .filter(|p| !p.is_empty())
            .or_else(|| text_at(&self.history_item, "/workspace"))
    }

    fn tokens_between(&self, after: DateTime<Utc>, until: DateTime<Utc>) -> [i64; 4] {
        let mut sum = [0; 4];
        for r in &self.requests {
            if r.ts > after && r.ts <= until {
                for (total, n) in sum.iter_mut().zip(r.tokens) {
                    *total += n;
                }
            }
        }
        sum
    }
}

fn environment(messages: &[Value]) -> impl Iterator<Item = &str> {
    messages
        .iter()
        .filter(|m| text_at(m, "/role") == Some("user"))
        .flat_map(|m| {
            m.get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .flat_map(|block| {
            let inner = block.get("content").and_then(Value::as_array);
            std::iter::once(block).chain(inner.into_iter().flatten())
        })
        .filter_map(|block| text_at(block, "/text"))
        .filter(|text| text.trim_start().starts_with("<environment_details>"))
}

fn remote_url(messages: &[Value]) -> Option<&str> {
    let env = environment(messages).next()?;
    env.split_once("\"origin: ")?.1.split('"').next()
}

fn typed(text: &str) -> Option<String> {
    let text = text.trim();
    let wrapped = NOT_TYPED.iter().any(|p| text.starts_with(p)) || text.starts_with("The user ");
    TYPED_TAGS.iter().find_map(|tag| {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        let start = text.find(&open).filter(|at| *at == 0 || wrapped)? + open.len();
        let end = text.rfind(&close).filter(|end| *end >= start)?;
        Some(text[start..end].trim().to_string())
    })
}

fn is_environment(text: &str) -> bool {
    text.trim_start().starts_with("<environment_details>")
}

struct TaskReader<'a> {
    namespace: &'a str,
    inner: MessageReader<'a>,
    task: &'a Task,
    model: Option<String>,
    last_xml_call: Option<(String, String)>,
    seen_keys: HashMap<String, usize>,
    previous_reply: DateTime<Utc>,
    message_start: usize,
}

impl TaskReader<'_> {
    fn message(&mut self, idx: usize, raw: &Value) {
        self.message_start = self.inner.events.len();
        let (ts, is_dated) = self.task.saved_at[idx];
        let role = text_at(raw, "/role").unwrap_or("assistant");
        let has_time = raw.get("ts").or_else(|| raw.get("timestamp")).is_some();
        let mut key = if has_time {
            format!("{role}:{}", ts.timestamp_millis())
        } else {
            format!("{role}:#{idx}")
        };
        let repeats = self.seen_keys.entry(key.clone()).or_default();
        *repeats += 1;
        if *repeats > 1 {
            key = format!("{key}:{repeats}");
        }
        let named = ["/modelInfo/modelId", "/model"]
            .iter()
            .find_map(|p| text_at(raw, p))
            .or_else(|| {
                environment(std::slice::from_ref(raw))
                    .find_map(|env| env.split_once("<model>")?.1.split("</model>").next())
            });
        if let Some(name) = named {
            self.model = Some(name.to_string());
        }
        let usage = if role == "assistant" {
            self.usage(raw, ts, &key)
        } else {
            None
        };
        let model = self.model.clone().filter(|_| role == "assistant");
        let mut msg = Message {
            key,
            role,
            model: model.as_deref(),
            ts,
            usage,
            is_notice: raw.get("isSummary").and_then(Value::as_bool) == Some(true),
            is_dated: is_dated && raw.get("isSummary").and_then(Value::as_bool) != Some(true),
        };
        if let Some(thought) = text_at(raw, "/reasoning_content") {
            let body = Body::text(EventKind::Thinking, thought.to_string());
            self.inner.push(&mut msg, "reasoning", body, raw);
        }
        match raw.get("content") {
            Some(Value::String(text)) => {
                self.block(&mut msg, "0", &json!({"type": "text", "text": text}), raw);
            }
            Some(Value::Array(blocks)) => {
                let mut skip = false;
                for (n, block) in blocks.iter().enumerate() {
                    if std::mem::take(&mut skip) {
                        continue;
                    }
                    skip = self.xml_result(&mut msg, n, block, blocks.get(n + 1))
                        || self.block(&mut msg, &n.to_string(), block, block);
                }
            }
            _ => {}
        }
        if msg.usage.is_some() {
            let body = Body::text(EventKind::Usage, String::new());
            self.inner.push(&mut msg, "usage", body, raw);
        }
    }

    fn usage(&mut self, raw: &Value, ts: DateTime<Utc>, key: &str) -> Option<UsageRecord> {
        let from_ui = self.task.tokens_between(self.previous_reply, ts);
        self.previous_reply = ts;
        let own = raw.pointer("/metrics/tokens").map(|t| {
            let count = |k: &str| t.get(k).and_then(Value::as_i64).unwrap_or(0).max(0);
            [
                count("prompt"),
                count("completion"),
                count("cached"),
                from_ui[3],
            ]
        });
        let [
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
        ] = own.unwrap_or(from_ui);
        // why: most Cline 3 providers leave the cached part out of the input, these two do not
        let input_tokens = match text_at(raw, "/modelInfo/providerId") {
            Some("openai" | "litellm") => {
                (input_tokens - cache_read_tokens - cache_write_tokens).max(0)
            }
            _ => input_tokens,
        };
        let any = input_tokens + output_tokens + cache_read_tokens + cache_write_tokens > 0;
        any.then(|| UsageRecord {
            dedup_key: format!("cline:{}:{key}", self.inner.session_id),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens: 0,
        })
    }

    fn block(&mut self, msg: &mut Message<'_>, part: &str, block: &Value, raw: &Value) -> bool {
        match text_at(block, "/type").unwrap_or("text") {
            "tool_use" => self.call(msg, part, block, raw),
            "tool_result" => self.tool_result(msg, part, block, raw),
            "thinking" | "reasoning" => {
                let text = text_at(block, "/thinking").or_else(|| text_at(block, "/text"));
                if let Some(text) = text {
                    let body = Body::text(EventKind::Thinking, text.to_string());
                    self.inner.push(msg, part, body, raw);
                }
            }
            "text" => {
                let text = text_at(block, "/text").unwrap_or("");
                if msg.role == "user" {
                    self.user_text(msg, part, text, raw);
                } else {
                    self.reply(msg, part, text, raw);
                }
            }
            other => {
                let kind = match msg.role {
                    "user" => EventKind::UserMsg,
                    _ => EventKind::AssistantMsg,
                };
                let body = Body::text(kind, format!("[{other}]"));
                self.inner.push(msg, part, body, raw);
            }
        }
        false
    }

    fn user_text(&mut self, msg: &mut Message<'_>, part: &str, text: &str, raw: &Value) {
        let trimmed = text.trim();
        let body = if let Some(words) = typed(trimmed) {
            Body::text(EventKind::UserMsg, words)
        } else if msg.is_notice || NOT_TYPED.iter().any(|p| trimmed.starts_with(p)) {
            Body::text(EventKind::Meta, trimmed.to_string())
        } else {
            Body::text(EventKind::UserMsg, trimmed.to_string())
        };
        if !body.text.is_empty() {
            self.inner.push(msg, part, body, raw);
        }
    }

    fn reply(&mut self, msg: &mut Message<'_>, part: &str, text: &str, raw: &Value) {
        for (n, piece) in split_xml_calls(text).into_iter().enumerate() {
            let part = if n == 0 {
                part.to_string()
            } else {
                format!("{part}.{n}")
            };
            match piece {
                Piece::Text(text) => {
                    let body = Body::text(EventKind::AssistantMsg, text.to_string());
                    self.inner.push(msg, &part, body, raw);
                }
                Piece::Call(name, input) => {
                    let id = format!("{}:{part}", msg.key);
                    let call = json!({"id": id, "name": name, "input": input});
                    self.last_xml_call = Some((id, name.to_string()));
                    self.call(msg, &part, &call, raw);
                }
            }
        }
    }

    fn call(&mut self, msg: &mut Message<'_>, part: &str, block: &Value, raw: &Value) {
        let body = self.inner.tool_call(block);
        self.inner.push(msg, part, body, raw);
        let Some((words, choices)) = said_to_the_person(block) else {
            return;
        };
        let already_said = self.inner.events[self.message_start..]
            .iter()
            .any(|e| e.event_kind == EventKind::AssistantMsg && same_words(&e.text_body, words));
        let said = match (already_said, choices.is_empty()) {
            (true, true) => return,
            (true, false) => choices,
            (false, true) => words.to_string(),
            (false, false) => format!("{words}\n\n{choices}"),
        };
        let body = Body::text(EventKind::AssistantMsg, said);
        self.inner.push(msg, &format!("{part}:said"), body, raw);
    }

    fn xml_result(
        &mut self,
        msg: &mut Message<'_>,
        n: usize,
        block: &Value,
        next: Option<&Value>,
    ) -> bool {
        let Some(text) = text_at(block, "/text").filter(|_| msg.role == "user") else {
            return false;
        };
        let Some((heading, rest)) = text.trim_start().split_once("] Result:") else {
            return false;
        };
        let Some(name) = heading
            .strip_prefix('[')
            .and_then(|h| h.split(' ').next())
            .map(|h| if h == "subagents" { "use_subagents" } else { h })
            .filter(|h| XML_TOOLS.contains(h) && !heading.contains('\n'))
        else {
            return false;
        };
        let next_text = next
            .and_then(|b| text_at(b, "/text"))
            .filter(|t| typed(t).is_none() && !NOT_TYPED.iter().any(|p| t.trim().starts_with(p)));
        let (content, used_next) = match (rest.trim(), next_text) {
            ("", Some(next)) => (next, true),
            (own, _) => (own, false),
        };
        let id = self
            .last_xml_call
            .take_if(|(_, called)| called == name)
            .map(|(id, _)| id);
        let result =
            json!({"type": "tool_result", "tool_use_id": id, "name": name, "content": content});
        self.tool_result(msg, &n.to_string(), &result, block);
        used_next
    }

    fn tool_result(&mut self, msg: &mut Message<'_>, part: &str, block: &Value, raw: &Value) {
        let texts: Vec<&str> = match block.get("content") {
            Some(Value::String(text)) => vec![text],
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| text_at(p, "/text"))
                .filter(|t| !is_environment(t))
                .collect(),
            _ => Vec::new(),
        };
        let text = texts.join("\n");
        let words = typed(&text);
        let mut clean = block.clone();
        clean["content"] = match &words {
            Some(_) if text.trim().starts_with('<') => "(the user replied)".into(),
            _ => Value::String(text.trim().to_string()),
        };
        let mut body = self.inner.tool_result(&clean);
        if let Some(call) = &mut body.tool_call {
            // why: Roo and Kilo name the subtask only here, when it has finished
            call.started_session_uid = finished_subtask(&text)
                .filter(|_| call.tool_name == "new_task")
                .map(|id| derive_session_uid(self.namespace, HarnessKind::Cline, id));
            let exit_code =
                command_exit_code(&text).filter(|_| call.tool_name == "execute_command");
            let denied = text.starts_with("The user denied");
            let reported = serde_json::from_str::<Map<String, Value>>(&text)
                .is_ok_and(|m| m.get("status").and_then(Value::as_str) == Some("error"));
            let failed = reported
                || exit_code.is_some_and(|c| c != 0)
                || FAILED.iter().any(|p| text.starts_with(p));
            call.exit_code = exit_code;
            if denied {
                call.status = ToolStatus::Denied;
            } else if failed && call.status == ToolStatus::Ok {
                call.status = ToolStatus::Error;
                call.error_fingerprint = Some(derive_error_fingerprint(&call.tool_name, &text));
                call.error_summary = Some(truncate_chars(&text, 512));
                body.kind = EventKind::Error;
            }
        }
        self.inner.push(msg, part, body, raw);
        if let Some(words) = words.filter(|w| !w.is_empty()) {
            let body = Body::text(EventKind::UserMsg, words);
            self.inner.push(msg, &format!("{part}:typed"), body, raw);
        }
    }
}

fn said_to_the_person(call: &Value) -> Option<(&str, String)> {
    let field = match text_at(call, "/name")? {
        "attempt_completion" => "/input/result",
        "plan_mode_respond" | "act_mode_respond" => "/input/response",
        "ask_followup_question" => "/input/question",
        _ => return None,
    };
    let words = text_at(call, field)?.trim();
    let offered = ["options", "follow_up"]
        .iter()
        .find_map(|k| call["input"].get(k).filter(|v| !v.is_null()));
    Some((words, offered.map(choices).unwrap_or_default()))
}

fn choices(offered: &Value) -> String {
    let parsed = offered
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let lines: Vec<&str> = match (parsed.as_ref().unwrap_or(offered), offered) {
        (Value::Array(list), _) => list
            .iter()
            .filter_map(|c| c.as_str().or_else(|| text_at(c, "/text")))
            .collect(),
        (_, Value::String(tags)) => tags
            .split("</suggest>")
            .filter_map(|c| c.split_once("<suggest")?.1.split_once('>'))
            .map(|(_, text)| text)
            .collect(),
        _ => Vec::new(),
    };
    let lines: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| format!("- {l}"))
        .collect();
    lines.join("\n")
}

fn same_words(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

fn command_exit_code(text: &str) -> Option<i32> {
    let heading = text.split("\nOutput:").next()?;
    let after = heading.rsplit_once("Exit code: ")?.1;
    exit_code_in(after.split_whitespace().next()?)
}

enum Piece<'a> {
    Text(&'a str),
    Call(&'static str, Value),
}

fn split_xml_calls(text: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some((start, name, end)) = next_xml_call(rest) {
        let before = rest[..start].trim();
        if !before.is_empty() {
            pieces.push(Piece::Text(before));
        }
        let inner = &rest[start + name.len() + 2..end];
        pieces.push(Piece::Call(name, xml_parameters(inner)));
        rest = &rest[end + name.len() + 3..];
    }
    if !rest.trim().is_empty() {
        pieces.push(Piece::Text(rest.trim()));
    }
    pieces
}

fn next_xml_call(text: &str) -> Option<(usize, &'static str, usize)> {
    XML_TOOLS
        .iter()
        .filter_map(|name| {
            let open = format!("<{name}>");
            let start = text.match_indices(&open).map(|(at, _)| at).find(|at| {
                text[..*at].trim_end_matches(' ').is_empty()
                    || text[..*at].trim_end_matches(' ').ends_with('\n')
            })?;
            let end = start + text[start..].find(&format!("</{name}>"))?;
            Some((start, *name, end))
        })
        .min_by_key(|(start, ..)| *start)
}

fn xml_parameters(inner: &str) -> Value {
    let mut out = Map::new();
    let mut rest = inner;
    while let Some((_, after)) = rest.split_once('<') {
        let Some((name, body)) = after.split_once('>') else {
            break;
        };
        let is_name = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        let close = format!("</{name}>");
        let end = match name {
            "content" | "diff" | "result" | "response" | "question" => body.rfind(&close),
            _ => body.find(&close),
        };
        let Some(end) = end.filter(|_| is_name) else {
            rest = after;
            continue;
        };
        let value = body[..end].strip_prefix('\n').unwrap_or(&body[..end]);
        let value = value.strip_suffix('\n').unwrap_or(value);
        out.insert(name.to_string(), value.into());
        rest = &body[end + close.len()..];
    }
    Value::Object(out)
}
