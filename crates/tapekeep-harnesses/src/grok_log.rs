use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::{EventKind, HarnessKind, ToolStatus};
use tapekeep_spool::SourceCheckpoint;

use crate::grok::{
    Chat, Origin, PARTS_ARRIVE_WITHIN_SECS, Tokens, Turn, Writer, called, is_plain_id, read_json,
};
use crate::line_log::{Line, tail_jsonl_file};
use crate::parsers::{ParsedBatchFragment, parse_timestamp};
use crate::safe_fs::open_regular_path;
use crate::{DiscoveredSource, HarnessError, PollOutput};

pub(crate) const CHAT_LOG: &str = "updates.jsonl";
const PLACES_PER_LINE: usize = 4;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LogState {
    turn_began_ms: i64,
    lines: usize,
    model: Option<String>,
    helper_of: Option<String>,
    calls: BTreeMap<String, OpenCall>,
    done_helpers: Vec<(String, i64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenCall {
    tool: String,
    began_ms: i64,
}

// why: Grok 1 keeps a chat under sessions/<folder>/<id>, and a fork or helper can be in another folder
struct Chats {
    sessions_dir: PathBuf,
    folder_dir: PathBuf,
    known: HashMap<String, Option<Chat>>,
}

impl Chats {
    fn around(chat_dir: &Path) -> Self {
        let folder_dir = chat_dir.parent().unwrap_or(chat_dir);
        Self {
            sessions_dir: folder_dir.parent().unwrap_or(folder_dir).to_path_buf(),
            folder_dir: folder_dir.to_path_buf(),
            known: HashMap::new(),
        }
    }

    fn folder_dirs(&self) -> impl Iterator<Item = PathBuf> {
        let own = self.folder_dir.clone();
        let others = dirs_in(&self.sessions_dir).filter({
            let own = own.clone();
            move |dir| *dir != own
        });
        std::iter::once(own).chain(others)
    }

    fn chat(&mut self, id: &str, helper_of: Option<&str>) -> Option<Chat> {
        if let Some(known) = self.known.get(id) {
            return known.clone();
        }
        let found = self
            .folder_dirs()
            .map(|dir| dir.join(id))
            .find_map(|dir| self.read(&dir, id, helper_of));
        self.known.insert(id.to_string(), found.clone());
        found
    }

    fn read(&self, dir: &Path, id: &str, helper_of: Option<&str>) -> Option<Chat> {
        let summary = read_json(&dir.join("summary.json"))?;
        let text = |v: &Value| {
            let text = v.as_str().filter(|t| !t.trim().is_empty());
            text.map(str::to_string)
        };
        let parent = text(&summary["parent_session_id"]);
        let kind = summary["session_kind"].as_str().unwrap_or("");
        let is_helper = kind.starts_with("subagent");
        let origin = if is_helper {
            let starter = helper_of.map(str::to_string).or(parent);
            let starter = starter.or_else(|| self.starter_of(id));
            // why: only the main chat's log knows the call, and there the call names the helper
            starter.map(|chat| Origin::HelperOf { chat, call: None })
        } else {
            parent.map(Origin::ForkOf)
        };
        let created_at = parse_timestamp(summary.get("created_at"));
        Some(Chat {
            id: id.to_string(),
            title: text(&summary["generated_title"]).or_else(|| text(&summary["session_summary"])),
            folder: text(&summary["info"]["cwd"]),
            created_at,
            is_start_told: created_at.is_some(),
            is_listed: !is_helper || origin.is_some(),
            origin: origin.unwrap_or(Origin::Own),
        })
    }

    fn helper_tokens(&self, helper: &str, done_ms: i64) -> Option<Tokens> {
        let mut logs = self
            .folder_dirs()
            .map(|dir| dir.join(helper).join(CHAT_LOG));
        let (log, _) = logs.find_map(|log| open_regular_path(&log, u64::MAX).ok())?;
        let mut last = None;
        for line in BufReader::new(log).lines().map_while(Result::ok) {
            if !line.contains("turn_completed") {
                continue;
            }
            let Ok(line) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let (update, meta) = (&line["params"]["update"], &line["params"]["_meta"]);
            let is_before = meta["agentTimestampMs"].as_i64() <= Some(done_ms);
            if update["sessionUpdate"] == "turn_completed" && is_before {
                last = Some(Tokens::from_json(&update["usage"]));
            }
        }
        last
    }

    // why: a helper does not name the chat that started it; only that chat's folder lists the helper
    fn starter_of(&self, helper: &str) -> Option<String> {
        self.folder_dirs().find_map(|folder| {
            dirs_in(&folder).find_map(|chat| {
                let listed = read_json(&chat.join("subagents").join(helper).join("meta.json"))?;
                let named = listed["parent_session_id"].as_str().map(str::to_string);
                named.or_else(|| Some(chat.file_name()?.to_str()?.to_string()))
            })
        })
    }
}

fn dirs_in(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

// why: Grok 2 copies a Grok 1 chat when it is continued, but leaves the first files as they were
pub(crate) fn has_chat_log(grok_dir: &Path, id: &str) -> bool {
    is_plain_id(id)
        && dirs_in(&grok_dir.join("sessions")).any(|dir| dir.join(id).join(CHAT_LOG).is_file())
}

pub(crate) fn chat_in_log(grok_dir: &Path, id: &str) -> Option<Chat> {
    let folder_dir = dirs_in(&grok_dir.join("sessions")).find(|dir| dir.join(id).is_dir())?;
    Chats::around(&folder_dir.join(id)).chat(id, None)
}

pub(crate) fn poll_grok_log(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let dir = source.path.parent().unwrap_or(Path::new(""));
    let Some(id) = dir.file_name().and_then(|n| n.to_str()) else {
        return Ok(PollOutput::default());
    };
    let now = Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    let quiet_secs = (now - crate::mtime_ns(&source.path)) / 1_000_000_000;
    let is_quiet = quiet_secs >= PARTS_ARRIVE_WITHIN_SECS;
    let mut chats = Chats::around(dir);
    if prev.is_none() && !is_quiet && !chats.chat(id, None).is_some_and(|c| c.is_listed) {
        return Ok(PollOutput::default());
    }
    let mut read = tail_jsonl_file(
        &source.path,
        &source.source_id,
        HarnessKind::Grok.as_str(),
        prev,
        |state: &mut LogState, line, repos| {
            let mut out = Writer::new(namespace);
            let is_undated = read_line(&mut out, &mut chats, id, state, line)?;
            for (uid, folder) in &out.folders {
                if let Some(session) = out.sessions.get_mut(uid) {
                    session.repo_slug = repos.slug(folder);
                }
            }
            Some(ParsedBatchFragment {
                sessions: out.sessions,
                events: out.events,
                is_undated,
                ..ParsedBatchFragment::default()
            })
        },
    )?;
    if let (None, Some(prev)) = (&read.next_checkpoint, prev) {
        // why: Grok 1 names a chat after its second turn, and the log may not grow after that
        let named_ns = crate::mtime_ns(&dir.join("summary.json"));
        if named_ns > prev.mtime_ns
            && let Some(own) = chats.chat(id, None)
        {
            let mut out = Writer::new(namespace);
            out.add_session(&own, DateTime::from_timestamp_nanos(prev.mtime_ns), None);
            out.name_repos();
            read.sessions = out.sessions.into_values().collect();
            read.undated = out.undated;
            read.next_checkpoint = Some(SourceCheckpoint {
                mtime_ns: named_ns,
                ..prev.clone()
            });
        }
    }
    Ok(read)
}

fn read_line(
    out: &mut Writer<'_>,
    chats: &mut Chats,
    own_id: &str,
    state: &mut LogState,
    line: &Line<'_>,
) -> Option<bool> {
    let mut raw: Value = serde_json::from_str(line.text).ok()?;
    show_bytes_as_text(&mut raw);
    let (update, meta) = (&raw["params"]["update"], &raw["params"]["_meta"]);
    let kind = update["sessionUpdate"].as_str()?;
    let at = parse_timestamp(meta.get("agentTimestampMs"))
        .or_else(|| parse_timestamp(raw.get("timestamp")));
    let is_undated = at.is_none();
    let at = at.unwrap_or(line.fallback_time);
    let at_ms = at.timestamp_millis();

    let is_asked = kind == "user_message_chunk";
    if is_asked {
        let model = update["_meta"]["modelId"].as_str().map(str::to_string);
        state.model = model.or(state.model.take());
        state.done_helpers.clear();
    }
    if state.turn_began_ms == 0 || is_asked && state.turn_began_ms != at_ms {
        state.turn_began_ms = at_ms;
        state.lines = 0;
    }
    state.lines += 1;

    // why: a fork starts with a copy of the older chat's lines, and they keep that chat's id
    let event_id = meta["eventId"].as_str().unwrap_or("");
    let written_by = event_id.rsplit_once('-').map(|(id, _)| id);
    let owner_id = written_by.filter(|id| is_plain_id(id)).unwrap_or(own_id);
    let is_own = owner_id == own_id;
    let helper_of = state.helper_of.as_deref().filter(|_| is_own);
    let owner = chats.chat(owner_id, helper_of).unwrap_or_else(|| Chat {
        id: owner_id.to_string(),
        title: None,
        folder: None,
        created_at: None,
        is_start_told: false,
        origin: Origin::Own,
        is_listed: true,
    });
    if let (true, Origin::HelperOf { chat, .. }) = (is_own, &owner.origin) {
        state.helper_of = Some(chat.clone());
    }
    let prompt_id = meta["promptId"].as_str().or(update["prompt_id"].as_str());
    let turn = Turn {
        id: prompt_id.map_or_else(|| state.turn_began_ms.to_string(), str::to_string),
        owner,
        began_at: DateTime::from_timestamp_millis(state.turn_began_ms).unwrap_or(at),
        model: state.model.clone(),
    };
    let key = if event_id.is_empty() {
        format!("line:{}", line.num)
    } else {
        format!("{event_id}:{at_ms}")
    };
    let place = (key.as_str(), state.lines * PLACES_PER_LINE);

    let said = update["content"]["text"].as_str();
    match kind {
        "user_message_chunk" => {
            let content = &update["content"];
            // why: a command typed with ! has its own call, and Grok writes notes to itself as prompts
            if content["_meta"]["bash_command"].is_string() {
                return None;
            }
            let is_note = said.is_none() || update["_meta"]["syntheticPrompt"] == true;
            let text = said.map_or_else(|| format!("[{}]", content["type"]), str::to_string);
            let kind = if is_note {
                EventKind::Meta
            } else {
                EventKind::UserMsg
            };
            let event = out.push(&turn, place, kind, at, text, raw);
            event.role = Some(if is_note { "system" } else { "user" }.into());
        }
        "agent_message_chunk" | "agent_thought_chunk" => {
            let text = said.filter(|t| !t.trim().is_empty())?.to_string();
            let kind = if kind == "agent_message_chunk" {
                EventKind::AssistantMsg
            } else {
                EventKind::Thinking
            };
            out.push(&turn, place, kind, at, text, raw);
        }
        "tool_call" => {
            let id = update["toolCallId"].as_str().unwrap_or("");
            let name = update["_meta"]["x.ai/tool"]["name"].as_str();
            let name = name.or(update["title"].as_str()).unwrap_or("unknown");
            let call = OpenCall {
                tool: name.to_string(),
                began_ms: at_ms,
            };
            state.calls.insert(id.to_string(), call);
            let event = out.push_call(&turn, place, at, &update["rawInput"], called(id, name));
            if update["_meta"]["bash_mode"] == true {
                event.role = Some("user".into());
            }
        }
        "tool_call_update" => {
            let status = update["status"].as_str()?;
            if matches!(status, "pending" | "in_progress") {
                return None;
            }
            let id = update["toolCallId"].as_str().unwrap_or("");
            let asked = state.calls.remove(id);
            let mut record = called(id, asked.as_ref().map_or("unknown", |c| &c.tool));
            let output = output_of(update);
            record.started_session_uid = helper_in(update).map(|id| out.uid_of(id));
            (record.status, record.exit_code) = outcome_of(update, &output);
            record.duration_ms = asked.map(|c| (at_ms - c.began_ms).max(0));
            out.push_result(&turn, place, at, output, record, raw);
        }
        "subagent_finished" => {
            let helper = update["child_session_id"]
                .as_str()
                .filter(|id| is_plain_id(id))?;
            state.done_helpers.push((helper.to_string(), at_ms));
            return None;
        }
        "turn_completed" => {
            state.calls.clear();
            let mut tokens = Tokens::from_json(&update["usage"]);
            // why: Grok adds a helper that ends during a turn to that turn, and the helper has its own count too
            let count = |name: &str| update["usage"][name].as_i64().unwrap_or(0);
            let has_helpers = count("modelCalls") > count("numTurns");
            for (helper, done_ms) in std::mem::take(&mut state.done_helpers) {
                if has_helpers && let Some(counted) = chats.helper_tokens(&helper, done_ms) {
                    tokens.subtract(&counted);
                }
            }
            let usage = (&*format!("{key}:usage"), place.1);
            out.push_usage(&turn, usage, at, &tokens);
            let reason = update["stop_reason"].as_str().unwrap_or("end_turn");
            if reason == "end_turn" {
                out.add_session(&turn.owner, at, turn.model.as_deref());
                return Some(is_undated);
            }
            let kind = if reason == "error" {
                EventKind::Error
            } else {
                EventKind::Meta
            };
            let text = update["agent_result"]
                .as_str()
                .unwrap_or(reason)
                .to_string();
            let event = out.push(&turn, place, kind, at, text, raw);
            event.role = Some("system".into());
        }
        "task_completed" => {
            let task = &update["task_snapshot"];
            let text = task["output"].as_str().filter(|t| !t.is_empty())?;
            let text = text.to_string();
            let event = out.push(&turn, place, EventKind::Meta, at, text, raw);
            event.role = Some("tool".into());
        }
        _ => return None,
    }
    Some(is_undated)
}

// why: Grok writes command output as a list of byte values, in which no secret would be recognised
fn show_bytes_as_text(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                let bytes = value.as_array().filter(|_| {
                    let name = name.as_str();
                    matches!(name, "output" | "stdout" | "stderr")
                });
                let bytes = bytes.and_then(|list| {
                    let byte = |v: &Value| v.as_u64().and_then(|n| u8::try_from(n).ok());
                    list.iter().map(byte).collect::<Option<Vec<u8>>>()
                });
                if let Some(bytes) = bytes {
                    *value = json!(String::from_utf8_lossy(&bytes));
                } else {
                    show_bytes_as_text(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(show_bytes_as_text),
        _ => {}
    }
}

fn helper_in(update: &Value) -> Option<&str> {
    let raw = &update["rawOutput"];
    let started = raw["text"]
        .as_str()
        .filter(|t| t.starts_with("Subagent started"));
    let named = started.and_then(|t| t.lines().find_map(|l| l.strip_prefix("subagent_id: ")));
    raw["subagent_id"]
        .as_str()
        .or(named)
        .filter(|id| is_plain_id(id))
}

fn output_of(update: &Value) -> String {
    let raw = &update["rawOutput"];
    if let Some(found) = raw["stdout"].as_str() {
        return found.to_string() + raw["stderr"].as_str().unwrap_or("");
    }
    let parts = update["content"].as_array().into_iter().flatten();
    let shown: Vec<&str> = parts
        .filter_map(|p| p["content"]["text"].as_str())
        .collect();
    if !shown.is_empty() {
        return shown.join("\n");
    }
    match raw {
        Value::Null => String::new(),
        raw => told_to_model(raw).unwrap_or_else(|| raw.to_string()),
    }
}

// why: every tool has its own result type, and only the names of the texts repeat
fn told_to_model(raw: &Value) -> Option<String> {
    let fields = raw.as_object()?;
    let names = [
        "output",
        "output_for_prompt",
        "tool_output_for_prompt",
        "summary_for_prompt",
        "content",
        "message",
        "text",
    ];
    let named = names.iter().find_map(|name| fields.get(*name)?.as_str());
    let named = named.map(str::to_string);
    named.or_else(|| fields.values().find_map(told_to_model))
}

fn outcome_of(update: &Value, output: &str) -> (ToolStatus, Option<i32>) {
    let raw = &update["rawOutput"];
    let code = raw["exit_code"].as_i64();
    let exit_code = code.map(|c| i32::try_from(c).unwrap_or(-1));
    let was_refused = output.starts_with("Tool `") && output.contains("` was not executed: ");
    let status = if raw["timed_out"] == true {
        ToolStatus::Timeout
    } else if was_refused {
        ToolStatus::Denied
    } else if update["status"] != "completed"
        || exit_code.is_some_and(|c| c != 0)
        || raw["signal"].is_string()
    {
        ToolStatus::Error
    } else {
        ToolStatus::Ok
    };
    (status, exit_code)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write as _;

    use tapekeep_schema::{EventRecord, SessionUpsert};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{DiscoveryConfig, GrokAdapter, HarnessAdapter};

    const START: i64 = 1_797_973_000_000;

    struct Home {
        dir: TempDir,
        now: i64,
        checkpoints: HashMap<String, SourceCheckpoint>,
        sessions: BTreeMap<String, SessionUpsert>,
        events: BTreeMap<String, EventRecord>,
    }

    impl Home {
        fn new() -> Self {
            Self {
                dir: tempdir().unwrap(),
                now: START,
                checkpoints: HashMap::new(),
                sessions: BTreeMap::new(),
                events: BTreeMap::new(),
            }
        }

        fn chat(&self, id: &str) -> PathBuf {
            self.dir.path().join(".grok/sessions/%2Fwork").join(id)
        }

        fn starts(&self, id: &str, more: &Value) {
            let mut summary = json!({
                "info": {"id": id, "cwd": "/work"}, "session_summary": "First words",
                "generated_title": format!("Title of {id}"), "current_model_id": "mock",
                "created_at": "2026-12-22T20:56:39Z", "session_kind": "headless",
            });
            for (name, value) in more.as_object().unwrap() {
                summary[name] = value.clone();
            }
            fs::create_dir_all(self.chat(id)).unwrap();
            fs::write(self.chat(id).join("summary.json"), summary.to_string()).unwrap();
        }

        fn line(&mut self, id: &str, update: &Value, prompt_id: Option<&str>) {
            self.now += 100;
            let mut meta = json!({
                "eventId": format!("{id}-{}", self.now % 7), "agentTimestampMs": self.now,
            });
            if let Some(prompt_id) = prompt_id {
                meta["promptId"] = json!(prompt_id);
            }
            let line = json!({"timestamp": self.now / 1000, "method": "session/update",
                "params": {"sessionId": id, "update": update, "_meta": meta}});
            self.append(id, &format!("{line}\n"));
        }

        fn append(&self, id: &str, text: &str) {
            let mut file = fs::OpenOptions::new();
            let file = file.create(true).append(true);
            let mut file = file.open(self.chat(id).join(CHAT_LOG)).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }

        fn asks(&mut self, id: &str, text: &str) {
            let update = json!({"sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": text}, "_meta": {"modelId": "mock-model"}});
            self.line(id, &update, None);
        }

        fn says(&mut self, id: &str, kind: &str, text: &str) {
            let update = json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
            self.line(id, &update, Some("p"));
        }

        fn calls(&mut self, id: &str, call: &str, tool: &str, args: &Value) {
            let update = json!({"sessionUpdate": "tool_call", "toolCallId": call, "title": tool,
                "rawInput": args, "_meta": {"x.ai/tool": {"name": tool}}});
            self.line(id, &update, Some("p"));
            let update = json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
                "rawInput": args});
            self.line(id, &update, Some("p"));
        }

        fn answers(&mut self, id: &str, call: &str, status: &str, text: &str, raw: &Value) {
            let update = json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
                "status": status, "rawOutput": raw,
                "content": [{"type": "content", "content": {"type": "text", "text": text}}]});
            self.line(id, &update, Some("p"));
        }

        fn ends(&mut self, id: &str, prompt_id: &str, reason: &str, tokens: [i64; 5]) {
            let [input, output, cached, written, thought] = tokens;
            let update = json!({"sessionUpdate": "turn_completed", "prompt_id": prompt_id,
                "stop_reason": reason, "usage": {"inputTokens": input, "outputTokens": output,
                "cachedReadTokens": cached, "cacheCreationTokens": written,
                "reasoningTokens": thought}});
            self.line(id, &update, None);
        }

        fn first_turn(&mut self, id: &str) {
            self.asks(id, "look around");
            self.says(id, "agent_thought_chunk", "where to look");
            self.says(id, "agent_message_chunk", "I look");
            self.calls(
                id,
                "c1",
                "run_terminal_command",
                &json!({"command": "ls /none"}),
            );
            let raw = json!({"type": "Bash", "output": [110, 111, 10], "exit_code": 2});
            self.answers(id, "c1", "completed", "no\n", &raw);
            self.says(id, "agent_message_chunk", "nothing there");
            self.ends(id, "first", "end_turn", [100, 20, 30, 5, 7]);
        }

        fn is_old(&self, id: &str) {
            let log = self.chat(id).join(CHAT_LOG);
            let file = fs::File::options().append(true).open(log).unwrap();
            let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            file.set_modified(hour_ago).unwrap();
        }

        fn read(&mut self) -> usize {
            let adapter = GrokAdapter;
            let mut cfg = DiscoveryConfig::from_env();
            cfg.home_dir = self.dir.path().to_path_buf();
            cfg.extra_harness_dirs.clear();
            let mut found = 0;
            for source in adapter.discover(&cfg) {
                loop {
                    let prev = self.checkpoints.get(&source.source_id);
                    let out = adapter.poll_incremental("ns", &source, prev).unwrap();
                    found += out.events.len();
                    for event in out.events {
                        self.events.entry(event.event_uid.clone()).or_insert(event);
                    }
                    for session in out.sessions {
                        let uid = session.session_uid.clone();
                        let known = self.sessions.entry(uid).or_insert(session.clone());
                        known.title = session.title.or(known.title.take());
                    }
                    if let Some(next) = out.next_checkpoint {
                        self.checkpoints.insert(source.source_id.clone(), next);
                    }
                    if !out.more {
                        break;
                    }
                }
            }
            found
        }

        fn session(&self, id: &str) -> &SessionUpsert {
            let mut all = self.sessions.values();
            all.find(|s| s.external_session_id == id).unwrap()
        }

        fn events_of(&self, id: &str) -> Vec<&EventRecord> {
            let uid = &self.session(id).session_uid;
            let mut events: Vec<_> = self.events.values().collect();
            events.retain(|e| e.session_uid == *uid);
            events.sort_by_key(|e| e.seq_num);
            events
        }

        fn shown(&self, id: &str) -> Vec<String> {
            let shown = |e: &&EventRecord| format!("{:?}: {}", e.event_kind, e.text_body);
            self.events_of(id).iter().map(shown).collect()
        }

        fn input_tokens(&self, id: &str) -> Vec<i64> {
            let events = self.events_of(id);
            let usage = events.iter().filter_map(|e| e.usage.as_ref());
            usage.map(|u| u.input_tokens).collect()
        }
    }

    #[test]
    fn a_chat_is_saved_with_its_calls_tokens_and_title() {
        let mut home = Home::new();
        home.starts("a", &json!({}));
        home.first_turn("a");
        home.read();
        let shown = [
            "UserMsg: look around",
            "Thinking: where to look",
            "AssistantMsg: I look",
            r#"ToolCall: run_terminal_command({"command":"ls /none"})"#,
            "Error: no\n",
            "AssistantMsg: nothing there",
            "Usage: ",
        ];
        assert_eq!(home.shown("a"), shown);
        let events = home.events_of("a");
        let result = events[4].tool_call.as_ref().unwrap();
        assert_eq!(
            (&*result.tool_name, result.status, result.exit_code),
            ("run_terminal_command", ToolStatus::Error, Some(2))
        );
        assert_eq!(result.duration_ms, Some(200));
        assert_eq!(events[5].model.as_deref(), Some("mock-model"));
        assert_eq!(events[0].occurred_at.timestamp_millis(), START + 100);
        let usage = events[6].usage.as_ref().unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (65, 20));
        assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens), (30, 5));
        let session = home.session("a");
        assert_eq!(session.title.as_deref(), Some("Title of a"));
        assert!(session.cwd_hash.is_some());
        assert_eq!(home.read(), 0);
    }

    #[test]
    fn command_output_is_kept_as_text_so_that_secrets_in_it_can_be_found() {
        let mut home = Home::new();
        home.starts("a", &json!({}));
        home.asks("a", "print it");
        home.calls("a", "c1", "grep", &json!({"pattern": "key"}));
        let bytes = |text: &str| json!(text.as_bytes());
        let raw = json!({"type": "GrepSearch", "stdout": bytes("key=hunter2"), "stderr": []});
        home.answers("a", "c1", "completed", "found 1 matches", &raw);
        home.read();
        let events = home.events_of("a");
        assert_eq!(events[2].text_body, "key=hunter2");
        assert!(events[2].raw_verbatim_json.contains("key=hunter2"));
        assert!(!events[2].raw_verbatim_json.contains("107,101,121"));
    }

    #[test]
    fn reading_while_a_chat_grows_saves_the_same_as_reading_once() {
        let mut once = Home::new();
        once.starts("a", &json!({}));
        once.first_turn("a");
        once.asks("a", "and now");
        once.says("a", "agent_message_chunk", "done");
        once.ends("a", "second", "end_turn", [50, 5, 0, 0, 0]);
        once.read();

        let mut grown = Home::new();
        grown.starts("a", &json!({}));
        let log = fs::read_to_string(once.chat("a").join(CHAT_LOG)).unwrap();
        for line in log.split_inclusive('\n') {
            let (first, second) = line.split_at(line.len() / 2);
            grown.append("a", first);
            grown.read();
            grown.append("a", second);
            grown.read();
        }
        let all = |home: &Home| format!("{:?}", home.events);
        assert_eq!(all(&grown), all(&once));
        assert_eq!(grown.session("a").title, once.session("a").title);
    }

    #[test]
    fn a_title_that_grok_changes_later_is_sent_once() {
        let mut home = Home::new();
        home.starts("a", &json!({"generated_title": "look around"}));
        home.first_turn("a");
        home.is_old("a");
        home.read();
        assert_eq!(home.session("a").title.as_deref(), Some("look around"));
        home.starts("a", &json!({"generated_title": "A better name"}));
        assert_eq!(home.read(), 0);
        assert_eq!(home.session("a").title.as_deref(), Some("A better name"));
        home.sessions.clear();
        home.read();
        assert!(home.sessions.is_empty());
    }

    #[test]
    fn a_call_that_starts_a_helper_names_it() {
        let mut home = Home::new();
        home.starts("a", &json!({}));
        home.asks("a", "use helpers");
        let ended = json!({"type": "SubagentCompleted", "subagent_id": "kid-1"});
        let text = "Subagent started in background.\nsubagent_id: kid-2\nmore";
        let started = json!({"type": "Text", "text": text});
        let other = json!({"type": "Text", "text": "subagent_id: kid-3"});
        for (call, raw) in [("c1", ended), ("c2", started), ("c3", other)] {
            home.calls("a", call, "task", &json!({}));
            home.answers("a", call, "completed", "ok", &raw);
        }
        home.read();
        let events = home.events_of("a");
        let results = events
            .iter()
            .filter(|e| e.event_kind == EventKind::ToolResult);
        let named = results.map(|e| e.tool_call.as_ref().unwrap().started_session_uid.clone());
        let uid = |id: &str| {
            Some(tapekeep_schema::derive_session_uid(
                "ns",
                HarnessKind::Grok,
                id,
            ))
        };
        assert_eq!(
            named.collect::<Vec<_>>(),
            [uid("kid-1"), uid("kid-2"), None]
        );
    }

    #[test]
    fn a_fork_stores_its_copied_turns_once() {
        let mut home = Home::new();
        home.starts("a", &json!({}));
        home.first_turn("a");
        home.starts(
            "f",
            &json!({"parent_session_id": "a", "session_kind": "fork"}),
        );
        fs::copy(home.chat("a").join(CHAT_LOG), home.chat("f").join(CHAT_LOG)).unwrap();
        home.asks("f", "in the fork");
        home.ends("f", "forked", "end_turn", [70, 5, 0, 0, 0]);
        home.asks("a", "in the first");
        home.ends("a", "again", "end_turn", [80, 5, 0, 0, 0]);
        home.read();
        assert_eq!(home.shown("f"), ["UserMsg: in the fork", "Usage: "]);
        assert_eq!(home.input_tokens("a"), [65, 80]);
        assert_eq!(home.input_tokens("f"), [70]);
        let parent = home.session("f").parent_session_uid.as_deref();
        assert_eq!(parent, Some(&*home.session("a").session_uid));
        assert_eq!(home.session("a").parent_session_uid, None);
    }

    #[test]
    fn a_helper_waits_until_the_chat_that_started_it_lists_it() {
        let mut home = Home::new();
        home.starts("main", &json!({}));
        home.first_turn("main");
        home.starts("kid", &json!({"session_kind": "subagent"}));
        home.first_turn("kid");
        home.read();
        assert!(
            home.sessions
                .values()
                .all(|s| s.external_session_id != "kid")
        );
        let listed = home.chat("main").join("subagents/kid");
        fs::create_dir_all(&listed).unwrap();
        fs::write(listed.join("meta.json"), r#"{"parent_session_id": "main"}"#).unwrap();
        home.read();
        let parent = home.session("kid").parent_session_uid.as_deref();
        assert_eq!(parent, Some(&*home.session("main").session_uid));
        assert_eq!(home.input_tokens("kid"), [65]);

        home.starts("lost", &json!({"session_kind": "subagent"}));
        home.first_turn("lost");
        home.is_old("lost");
        home.read();
        assert_eq!(home.session("lost").parent_session_uid, None);
    }

    #[test]
    fn tokens_of_a_helper_that_ends_during_a_turn_count_only_for_the_helper() {
        let mut home = Home::new();
        home.starts("main", &json!({}));
        home.asks("main", "use a helper");
        home.starts("kid", &json!({"session_kind": "subagent"}));
        home.first_turn("kid");
        let listed = home.chat("main").join("subagents/kid");
        fs::create_dir_all(&listed).unwrap();
        fs::write(listed.join("meta.json"), r#"{"parent_session_id": "main"}"#).unwrap();
        let done = json!({"sessionUpdate": "subagent_finished", "child_session_id": "kid"});
        home.line("main", &done, None);
        home.first_turn("kid");
        let end = |calls: i64, input: i64| {
            json!({"sessionUpdate": "turn_completed", "prompt_id": format!("p{input}"),
            "stop_reason": "end_turn", "usage": {"inputTokens": input, "outputTokens": 50,
            "cachedReadTokens": 40, "cacheCreationTokens": 5, "modelCalls": calls, "numTurns": 2}})
        };
        home.line("main", &end(5, 300), None);
        // why: a helper that ends between two turns is in neither of them
        home.line("main", &done, None);
        home.asks("main", "and now");
        home.line("main", &end(2, 90), None);
        home.read();
        assert_eq!(home.input_tokens("main"), [190, 45]);
        assert_eq!(home.input_tokens("kid"), [65, 65]);
        let events = home.events_of("main");
        let first = events.iter().find_map(|e| e.usage.as_ref()).unwrap();
        assert_eq!((first.output_tokens, first.cache_read_tokens), (30, 10));
        assert_eq!(first.cache_write_tokens, 0);
    }

    #[test]
    fn grok_s_own_notes_are_no_prompts_and_a_typed_command_is_a_call() {
        let mut home = Home::new();
        home.starts("a", &json!({}));
        home.first_turn("a");
        let note = json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text",
            "text": "a helper is done"}, "_meta": {"syntheticPrompt": true}});
        home.line("a", &note, None);
        let typed = json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text",
            "text": "ls", "_meta": {"bash_command": "ls"}}});
        home.line("a", &typed, None);
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "h1", "title": "Execute",
            "status": "in_progress", "rawInput": {"command": "ls"},
            "_meta": {"bash_mode": true, "x.ai/tool": {"name": "run_terminal_command"}}});
        home.line("a", &call, Some("p2"));
        let result = json!({"sessionUpdate": "tool_call_update", "toolCallId": "h1",
            "status": "completed", "rawOutput": {"type": "Bash", "output": [97], "exit_code": 0}});
        home.line("a", &result, Some("p2"));
        home.read();
        let shown = [
            "Meta: a helper is done",
            r#"ToolCall: run_terminal_command({"command":"ls"})"#,
            "ToolResult: a",
        ];
        assert_eq!(home.shown("a")[7..], shown);
        assert_eq!(home.events_of("a")[8].role.as_deref(), Some("user"));
    }

    #[test]
    fn every_ending_of_a_call_or_prompt_has_its_status() {
        let mut home = Home::new();
        home.starts("a", &json!({}));
        home.asks("a", "try all");
        let none = Value::Null;
        let refused = "Tool `x` was not executed: Denied by permission policy";
        for (status, text, raw, want) in [
            ("completed", "", &json!({"exit_code": 0}), ToolStatus::Ok),
            (
                "completed",
                "",
                &json!({"timed_out": true}),
                ToolStatus::Timeout,
            ),
            (
                "completed",
                "",
                &json!({"signal": "killed"}),
                ToolStatus::Error,
            ),
            ("failed", "no such tool", &none, ToolStatus::Error),
            ("failed", refused, &none, ToolStatus::Denied),
        ] {
            home.calls("a", "c", "x", &json!({}));
            home.answers("a", "c", status, text, raw);
            home.read();
            let last = home.events_of("a").pop().unwrap().tool_call.clone();
            assert_eq!(last.unwrap().status, want, "{status} {text} {raw}");
        }
        home.ends("a", "p1", "cancelled", [10, 1, 0, 0, 0]);
        home.asks("a", "once more");
        home.ends("a", "p2", "error", [0; 5]);
        home.read();
        let shown = home.shown("a");
        assert_eq!(
            shown[11..],
            [
                "Meta: cancelled",
                "Usage: ",
                "UserMsg: once more",
                "Error: error"
            ]
        );
    }

    #[test]
    fn an_edit_shows_what_grok_told_the_model() {
        let edited = json!({"type": "SearchReplace", "EditsApplied": {"old_string": "a",
            "tool_output_for_prompt": "The file was updated."}});
        assert_eq!(
            output_of(&json!({"rawOutput": edited})),
            "The file was updated."
        );
        let listed = json!({"type": "ListDir", "Content": {"content": "- a.txt"}});
        assert_eq!(output_of(&json!({"rawOutput": listed})), "- a.txt");
        assert_eq!(output_of(&json!({})), "");
    }
}
