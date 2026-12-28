use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tapekeep_schema::{
    EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, SessionLink, SessionUpsert,
    ToolCallRecord, ToolStatus, UsageRecord, blake3_hex, derive_event_uid, derive_session_uid,
    token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::copilot::{bounded_json, describe_failure};
use crate::line_log::{Line, RepoLookup, tail_jsonl_file};
use crate::parsers::{
    ParsedBatchFragment, compact_preview, exit_code, extract_file_touches, parse_timestamp,
    truncate_chars,
};
use crate::proto::proto_fields;
use crate::safe_fs::is_left_out;
use crate::{
    AdapterTier, AntigravityAdapter, DiscoveredSource, DiscoveryConfig, HarnessAdapter,
    HarnessError, PollOutput, canonical_or_clone, closed, decode_file_uri_to_path, dedup_paths,
    resolve_subpath_or_self,
};

const HARNESS: HarnessKind = HarnessKind::Antigravity;
const MAX_TEXT_CHARS: usize = 256 * 1024;
const MAX_METADATA_BYTES: i64 = 4 * 1024 * 1024;
const WAIT_FOR_FOLDER: Duration = Duration::from_mins(10);

impl HarnessAdapter for AntigravityAdapter {
    fn kind(&self) -> HarnessKind {
        HARNESS
    }

    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }

    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut roots: Vec<PathBuf> = cfg.gemini_dir.iter().cloned().collect();
        roots.extend(cfg.extra_dirs_for(HARNESS).iter().cloned());

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for brain in dedup_paths(roots).iter().flat_map(|r| brain_folders(r)) {
            for chat in closed::list(&brain) {
                let logs = chat.join(".system_generated/logs");
                let full = logs.join("transcript_full.jsonl");
                let compact = logs.join("transcript.jsonl");
                let path = if closed::is_file(&full) {
                    full
                } else {
                    compact
                };
                if let Ok(meta) = closed::look_at(&path)
                    && meta.file_type().is_file()
                    && seen.insert(canonical_or_clone(&path))
                {
                    let id = blake3_hex(path.to_string_lossy().as_bytes());
                    out.push(DiscoveredSource {
                        source_id: format!("antigravity:{id}"),
                        harness: HARNESS,
                        tier: AdapterTier::Tier1Verified,
                        path,
                        size_bytes: meta.len(),
                        note: "append-only transcript JSONL".into(),
                        repo_slug: None,
                    });
                }
            }
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        let mut about = About::read(&source.path);
        if about.folders.is_empty() && about.is_being_written {
            // why: the first upload settles the repo, so wait until the folder is known
            return Ok(PollOutput::default());
        }
        let mut entered = false;
        tail_jsonl_file(
            &source.path,
            &source.source_id,
            HARNESS.as_str(),
            prev,
            |calls: &mut OpenCalls, line, repos| {
                if !entered {
                    about.find_repo(repos);
                    entered = true;
                }
                read_step(namespace, &about, calls, line)
            },
        )
    }
}

// why: the command line tool and the desktop app keep the same layout in two folders
pub(crate) fn brain_folders(root: &Path) -> Vec<PathBuf> {
    let cli = root.join("antigravity-cli/brain");
    let mut found = vec![
        cli.clone(),
        root.join("antigravity/brain"),
        resolve_subpath_or_self(root, "brain"),
    ];
    found.retain(|p| closed::is_dir(p));
    if found.is_empty() {
        found.push(cli);
    }
    found
}

#[derive(Debug, Default, PartialEq)]
struct About {
    id: String,
    title: Option<String>,
    folders: Vec<String>,
    parent: Option<String>,
    repo_slug: Option<String>,
    is_being_written: bool,
}

impl About {
    fn read(transcript: &Path) -> Self {
        let conversation = transcript.ancestors().nth(3);
        let id = conversation
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("antigravity-session");
        let mut about = Self {
            id: id.to_string(),
            ..Self::default()
        };
        let Some(home) = transcript.ancestors().nth(5) else {
            return about;
        };
        let store = home.join(format!("conversations/{id}.db"));
        if let Some(blob) = read_metadata(&store) {
            about.take_metadata(&blob);
        }
        let list = home.join("conversation_summaries.db");
        if let Some((title, folders, parent)) = read_summary(&list, id) {
            let title = Some(title).filter(|t| !t.trim().is_empty());
            about.title = title.or(about.title.take());
            if about.folders.is_empty() {
                let uris: Vec<String> = serde_json::from_str(&folders).unwrap_or_default();
                about.folders = uris.iter().filter_map(|u| folder_in(u)).collect();
            }
            about.parent = about.parent.or(Some(parent).filter(|p| !p.is_empty()));
        }
        let changed = std::fs::metadata(transcript).and_then(|m| m.modified());
        let age = changed.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
        about.is_being_written = store.exists() && age.is_ok_and(|age| age < WAIT_FOR_FOLDER);
        about
    }

    // why: these are numbered fields without names, checked against files Antigravity 1.6.2 wrote
    fn take_metadata(&mut self, blob: &[u8]) {
        const WORKSPACE: u64 = 1;
        const PARENT: u64 = 5;
        const FOLDER: u64 = 7;
        const SUBAGENT: u64 = 8;
        let text = |b: &[u8]| std::str::from_utf8(b).ok().map(str::to_string);
        for (field, value) in proto_fields(blob) {
            let folder = match field {
                WORKSPACE => proto_fields(value)
                    .into_iter()
                    .find(|(f, _)| *f == 1)
                    .and_then(|(_, uri)| text(uri)),
                FOLDER => text(value),
                PARENT => {
                    self.parent = text(value).filter(|p| !p.is_empty() && *p != self.id);
                    None
                }
                SUBAGENT => {
                    // why: field 1 is the kind of subagent, field 2 the role it was given
                    let mut names = proto_fields(value);
                    names.retain(|(f, name)| matches!(f, 1 | 2) && !name.is_empty());
                    names.sort_by_key(|(f, _)| *f);
                    self.title = names.last().and_then(|(_, name)| text(name));
                    None
                }
                _ => None,
            };
            if let Some(folder) = folder.and_then(|uri| folder_in(&uri))
                && !self.folders.contains(&folder)
            {
                self.folders.push(folder);
            }
        }
    }

    fn find_repo(&mut self, repos: &mut RepoLookup) {
        let slugs: Vec<_> = self.folders.iter().map(|f| repos.slug(f)).collect();
        let reason = slugs.iter().find(|s| is_left_out(s.as_deref())).cloned();
        self.repo_slug = reason.or_else(|| slugs.into_iter().next()).flatten();
    }

    fn session(&self, namespace: &str, model: Option<String>, at: DateTime<Utc>) -> SessionUpsert {
        let uid = |id: &str| derive_session_uid(namespace, HARNESS, id);
        SessionUpsert {
            session_uid: uid(&self.id),
            harness: HARNESS,
            external_session_id: self.id.clone(),
            parent_session_uid: self.parent.as_deref().map(uid),
            parent_link: self.parent.as_ref().map(|_| SessionLink::SubAgent),
            parent_call_id: None,
            title: self.title.as_deref().map(|t| truncate_chars(t.trim(), 200)),
            repo_slug: self.repo_slug.clone(),
            git_branch: None,
            cwd_hash: self
                .folders
                .first()
                .map(|f| blake3_hex(f.as_bytes())[..16].to_string()),
            primary_model: model,
            visibility: None,
            title_from_tool: false,
            started_at: at,
        }
    }
}

fn folder_in(uri: &str) -> Option<String> {
    let path = decode_file_uri_to_path(uri)?;
    Some(path.to_string_lossy().into_owned())
}

fn open_store(path: &Path) -> Option<Connection> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    // why: an empty file is a store about to be created, and opening it could get in the way
    if !meta.file_type().is_file() || meta.len() == 0 {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).ok()?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 100;")
        .ok()?;
    Some(conn)
}

fn read_metadata(store: &Path) -> Option<Vec<u8>> {
    let sql = "SELECT data FROM trajectory_metadata_blob WHERE length(data) <= ?1 LIMIT 1";
    open_store(store)?
        .query_row(sql, [MAX_METADATA_BYTES], |r| r.get(0))
        .optional()
        .ok()?
}

fn read_summary(list: &Path, id: &str) -> Option<(String, String, String)> {
    let sql = "SELECT substr(title, 1, 4096), workspace_uris, parent_conversation_id \
               FROM conversation_summaries WHERE conversation_id = ?1";
    open_store(list)?
        .query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .ok()?
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct OpenCalls {
    asked_at: i64,
    tools: Vec<String>,
}

struct Step<'a> {
    value: &'a Value,
    session_uid: String,
    key: String,
    line_num: i64,
    at: DateTime<Utc>,
    model: Option<String>,
    events: Vec<EventRecord>,
}

impl Step<'_> {
    fn text(&self, key: &str) -> &str {
        self.value[key].as_str().unwrap_or("")
    }

    fn add(&mut self, event_kind: EventKind, role: &str, text: &str) -> &mut EventRecord {
        let part = self.events.len();
        let event_uid = derive_event_uid(&self.session_uid, &format!("{}:{part}", self.key));
        self.events.push(EventRecord {
            event_uid,
            session_uid: self.session_uid.clone(),
            seq_num: self.line_num * 64 + i64::try_from(part.min(63)).unwrap_or(63),
            parent_event_uid: None,
            event_kind,
            role: Some(role.into()),
            model: self.model.clone(),
            occurred_at: self.at,
            text_body: truncate_chars(text, MAX_TEXT_CHARS),
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: String::new(),
        });
        &mut self.events[part]
    }

    fn add_reply(&mut self, index: i64) -> OpenCalls {
        for (kind, key) in [
            (EventKind::Thinking, "thinking"),
            (EventKind::AssistantMsg, "content"),
        ] {
            let text = self.text(key).to_string();
            if !text.trim().is_empty() {
                self.add(kind, "assistant", &text);
            }
        }
        let mut tools = Vec::new();
        for call in self.value["tool_calls"].as_array().into_iter().flatten() {
            let name = call["name"].as_str().unwrap_or("unknown");
            let args = without_extra_quotes(&call["args"]);
            let shown = format!("{name}({})", compact_preview(&args, 512));
            let event = self.add(EventKind::ToolCall, "assistant", &shown);
            touch_files(name, &args, &mut event.files_touched);
            event.tool_call = Some(tool_record(index, tools.len(), name, ToolStatus::Ok));
            tools.push(name.to_string());
        }
        OpenCalls {
            asked_at: index,
            tools,
        }
    }

    fn add_result(&mut self, index: i64, calls: &OpenCalls) {
        // why: results can be logged out of order, but the step number says which call they answer
        let nth = usize::try_from(index.saturating_sub(calls.asked_at).saturating_sub(1))
            .unwrap_or(usize::MAX);
        let kind_of_step = self.text("type").to_ascii_lowercase();
        let name = calls.tools.get(nth).map_or_else(
            || match kind_of_step.as_str() {
                "generic" | "" => "unknown",
                older => older,
            },
            String::as_str,
        );
        let error = self.text("error");
        let exit_code = exit_code(&self.value["exit_code"]);
        let status = match self.text("status") {
            _ if error.contains("user denied permission") => ToolStatus::Denied,
            "ERROR" | "INVALID" | "CANCELED" | "CANCELLED" => ToolStatus::Error,
            "RUNNING" | "PENDING" => ToolStatus::Unknown,
            _ if !error.is_empty() || exit_code.is_some_and(|c| c != 0) => ToolStatus::Error,
            _ => ToolStatus::Ok,
        };
        let (output, duration_ms) = without_clock(self.text("content"));
        let mut record = tool_record(calls.asked_at, nth, name, status);
        if nth >= calls.tools.len() {
            record.call_id = None;
        }
        record.exit_code = exit_code;
        record.duration_ms = duration_ms;
        let why = if error.is_empty() { output } else { error };
        let kind = describe_failure(&mut record, why);
        let shown = if output.is_empty() { error } else { output }.to_string();
        self.add(kind, "tool", &shown).tool_call = Some(record);
    }

    fn tokens(&self) -> Option<UsageRecord> {
        let count = |key: &str| token_count(self.value[key].as_i64());
        let usage = UsageRecord {
            dedup_key: format!("antigravity:{}:{}", self.session_uid, self.key),
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            cache_read_tokens: count("cache_read_tokens"),
            cache_write_tokens: count("cache_write_tokens"),
            reasoning_tokens: count("reasoning_tokens"),
        };
        let all = usage.input_tokens
            + usage.output_tokens
            + usage.cache_read_tokens
            + usage.cache_write_tokens
            + usage.reasoning_tokens;
        (all > 0).then_some(usage)
    }
}

fn read_step(
    namespace: &str,
    about: &About,
    calls: &mut OpenCalls,
    line: &Line<'_>,
) -> Option<ParsedBatchFragment> {
    let value: Value = serde_json::from_str(line.text).ok()?;
    let stamp = value.get("created_at").or_else(|| value.get("timestamp"));
    let own_time = parse_timestamp(stamp);
    let at = own_time.unwrap_or(line.fallback_time);
    let index = value["step_index"].as_i64().unwrap_or(line.num);
    let session = about.session(namespace, value["model"].as_str().map(str::to_string), at);
    let mut step = Step {
        session_uid: session.session_uid.clone(),
        // why: undoing a step can reuse its number, but not its time
        key: format!("step:{index}:{}", stamp.unwrap_or(&Value::Null)),
        line_num: line.num,
        at,
        model: session.primary_model.clone(),
        value: &value,
        events: vec![],
    };

    let content = step.text("content").to_string();
    match (step.text("type"), step.text("source")) {
        ("USER_INPUT", _) => {
            step.add(EventKind::UserMsg, "user", typed_prompt(&content));
        }
        ("PLANNER_RESPONSE", _) => *calls = step.add_reply(index),
        ("SYSTEM_MESSAGE", _) => {
            let (sender, message) = system_message(&content);
            // why: a subagent gets its task as a message from the conversation that started it
            if sender.is_some() && sender == about.parent.as_deref() {
                step.add(EventKind::UserMsg, "user", message);
            } else {
                step.add(EventKind::Meta, "system", message);
            }
        }
        ("GENERIC", _) => {
            step.add_result(index, calls);
            // why: no id of the call is written anywhere, but its result names the subagent it made
            if let Some(call) = step.events.last_mut().and_then(|e| e.tool_call.as_mut())
                && call.tool_name == "invoke_subagent"
            {
                call.started_session_uid =
                    made_subagent(&content).map(|id| derive_session_uid(namespace, HARNESS, &id));
            }
        }
        ("CHECKPOINT", _) | (_, "SYSTEM") => {
            step.add(EventKind::Meta, "system", &content);
        }
        (_, "MODEL") => step.add_result(index, calls),
        _ => {
            step.add(EventKind::Meta, "system", &content);
        }
    }

    let usage = step.tokens();
    if usage.is_some() && step.events.is_empty() {
        step.add(EventKind::Usage, "assistant", "");
    }
    let Step {
        mut events, key, ..
    } = step;
    if let Some((first, rest)) = events.split_first_mut() {
        first.usage = usage;
        for event in rest {
            event.raw_verbatim_json = serde_json::json!({"part_of": key}).to_string();
        }
        first.raw_verbatim_json = bounded_json(value);
    }
    Some(ParsedBatchFragment {
        sessions: BTreeMap::from([(session.session_uid.clone(), session)]),
        events,
        is_undated: own_time.is_none(),
        ..ParsedBatchFragment::default()
    })
}

fn made_subagent(result: &str) -> Option<String> {
    let made = &result[result.find('{')?..];
    let made = serde_json::Deserializer::from_str(made).into_iter::<Value>();
    let made = made.flatten().next()?;
    let id = made["conversationId"].as_str()?;
    Some(id.to_string()).filter(|id| !id.is_empty())
}

fn tool_record(asked_at: i64, nth: usize, name: &str, status: ToolStatus) -> ToolCallRecord {
    ToolCallRecord {
        started_session_uid: None,
        call_id: Some(format!("{asked_at}:{nth}")),
        tool_name: name.to_string(),
        status,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: None,
        error_summary: None,
    }
}

fn typed_prompt(content: &str) -> &str {
    let Some((_, rest)) = content.split_once("<USER_REQUEST>") else {
        return content;
    };
    rest.split_once("</USER_REQUEST>")
        .map_or(rest, |(typed, _)| typed)
        .trim()
}

fn system_message(content: &str) -> (Option<&str>, &str) {
    let inner = content
        .split_once("\n<SYSTEM_MESSAGE>\n")
        .map_or(content, |(_, rest)| rest);
    let inner = inner.trim_end().trim_end_matches("</SYSTEM_MESSAGE>");
    let Some((head, message)) = inner
        .strip_prefix("[Message] ")
        .and_then(|m| m.split_once("content="))
    else {
        return (None, inner.trim());
    };
    let sender = head.split(' ').find_map(|w| w.strip_prefix("sender="));
    (sender, message.trim())
}

// why: a result starts with two lines giving its start and end, to the second
fn without_clock(content: &str) -> (&str, Option<i64>) {
    let cut = |text| -> Option<(DateTime<_>, DateTime<_>, &str)> {
        let rest = str::strip_prefix(text, "Created At: ")?;
        let (from, rest) = rest.split_once('\n')?;
        let rest = rest.strip_prefix("Completed At: ")?;
        let (to, rest) = rest.split_once('\n').unwrap_or((rest, ""));
        let read = |t: &str| DateTime::parse_from_rfc3339(t.trim()).ok();
        Some((read(from)?, read(to)?, rest))
    };
    match cut(content) {
        Some((from, to, rest)) => {
            let took = (to - from).num_milliseconds();
            (rest, Some(took).filter(|ms| *ms > 0))
        }
        None => (content, None),
    }
}

// why: the short transcript quotes each argument a second time
fn without_extra_quotes(args: &Value) -> Value {
    let Some(fields) = args.as_object() else {
        return args.clone();
    };
    let plain = |v: &Value| match v.as_str() {
        Some(s) if s.len() > 1 && s.starts_with('"') && s.ends_with('"') => {
            serde_json::from_str(s).unwrap_or_else(|_| v.clone())
        }
        _ => v.clone(),
    };
    fields.iter().map(|(k, v)| (k.clone(), plain(v))).collect()
}

fn touch_files(tool: &str, args: &Value, out: &mut Vec<FileTouchRecord>) {
    extract_file_touches(tool, args, out);
    let op = match tool {
        "view_file" => FileOp::Read,
        "write_to_file" => FileOp::Write,
        "replace_file_content" | "multi_replace_file_content" => FileOp::Edit,
        _ => return,
    };
    let path = args["AbsolutePath"]
        .as_str()
        .or(args["TargetFile"].as_str());
    if let Some(path) = path.filter(|p| !p.is_empty() && out.is_empty()) {
        out.push(FileTouchRecord {
            path_rel: path.to_string(),
            op,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe_fs::is_left_out;
    use serde_json::json;
    use tempfile::{TempDir, tempdir};

    const CHAT: &str = include_str!("../tests/fixtures/antigravity-transcript.jsonl");
    const SUBAGENT: &str = include_str!("../tests/fixtures/antigravity-subagent.jsonl");
    const SUBAGENT_METADATA: &[u8] =
        include_bytes!("../tests/fixtures/antigravity-subagent.metadata");

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempdir().unwrap())
        }

        fn write(&self, path: &str, content: &str) -> PathBuf {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            path
        }

        fn repo(&self, name: &str) -> PathBuf {
            let config = format!("[remote \"origin\"]\n\turl = https://example.com/acme/{name}\n");
            let config = self.write(&format!("{name}/.git/config"), &config);
            config.ancestors().nth(2).unwrap().to_path_buf()
        }

        fn chat(&self, app: &str, id: &str, content: &str) -> DiscoveredSource {
            let logs = format!("{app}/brain/{id}/.system_generated/logs");
            self.write(&format!("{logs}/transcript_full.jsonl"), content);
            let mut found = self.found();
            found.retain(|s| s.path.ends_with(format!("{logs}/transcript_full.jsonl")));
            found.remove(0)
        }

        fn metadata(&self, id: &str, blob: &[u8]) {
            let store = self.write(&format!("antigravity-cli/conversations/{id}.db"), "");
            let conn = Connection::open(store).unwrap();
            conn.execute_batch("CREATE TABLE trajectory_metadata_blob (id text, data blob)")
                .unwrap();
            conn.execute(
                "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
                [blob],
            )
            .unwrap();
        }

        fn found(&self) -> Vec<DiscoveredSource> {
            let mut cfg = crate::tests::empty_cfg(self.0.path());
            cfg.gemini_dir = Some(self.0.path().to_path_buf());
            AntigravityAdapter.discover(&cfg)
        }
    }

    fn read(src: &DiscoveredSource, prev: Option<&SourceCheckpoint>) -> PollOutput {
        AntigravityAdapter.poll_incremental("t", src, prev).unwrap()
    }

    fn read_lines(lines: &[Value]) -> PollOutput {
        let lines: String = lines.iter().map(|l| format!("{l}\n")).collect();
        read(&Home::new().chat("antigravity-cli", "c", &lines), None)
    }

    fn field(number: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![number << 3 | 2];
        assert!(value.len() < 128 * 128);
        out.push(u8::try_from(value.len() & 0x7f).unwrap() | 0x80);
        out.push(u8::try_from(value.len() >> 7).unwrap());
        out.extend(value);
        out
    }

    fn workspace(folder: &Path) -> Vec<u8> {
        field(1, &field(1, crate::tests::file_uri(folder).as_bytes()))
    }

    fn tools(out: &PollOutput, kinds: &[EventKind]) -> Vec<(String, ToolStatus, Option<i32>)> {
        let calls = out.events.iter().filter(|e| kinds.contains(&e.event_kind));
        calls
            .filter_map(|e| e.tool_call.as_ref())
            .map(|t| (t.tool_name.clone(), t.status, t.exit_code))
            .collect()
    }

    #[test]
    fn a_real_chat_keeps_every_prompt_thought_reply_and_tool_outcome() {
        let out = read(&Home::new().chat("antigravity-cli", "c1", CHAT), None);
        let said = |kind| -> Vec<&str> {
            let of_kind = out.events.iter().filter(|e| e.event_kind == kind);
            of_kind.map(|e| e.text_body.as_str()).collect()
        };
        assert_eq!(
            said(EventKind::UserMsg),
            [
                "PLAIN Probe question: platypus-turnstile THINK",
                "Now TOOLREAD notes.txt",
                "Now TOOLTWO please",
                "Then TOOLMAKE a file",
                "Then TOOLEDIT it",
                "Finally TOOLRUN the command",
            ]
        );
        assert_eq!(said(EventKind::AssistantMsg).len(), 11);
        assert!(!said(EventKind::Thinking).is_empty());
        assert!(said(EventKind::Meta)[0].starts_with("[Notice] All your subagents"));

        let ok = |name: &str| (name.to_string(), ToolStatus::Ok, None);
        assert_eq!(
            tools(&out, &[EventKind::ToolCall]),
            [
                ok("read_file"),
                ok("read_file"),
                ok("read_file"),
                ok("write_file"),
                ok("edit_file"),
                ok("run_command"),
            ]
        );
        assert_eq!(
            tools(&out, &[EventKind::ToolResult, EventKind::Error]),
            [
                ok("read_file"),
                ok("read_file"),
                ("read_file".to_string(), ToolStatus::Error, None),
                ok("write_file"),
                ok("edit_file"),
                ("run_command".to_string(), ToolStatus::Error, Some(3)),
            ]
        );
        let ids = |kinds: &[EventKind]| -> Vec<_> {
            let of_kind = out.events.iter().filter(|e| kinds.contains(&e.event_kind));
            of_kind
                .map(|e| e.tool_call.clone().unwrap().call_id)
                .collect()
        };
        assert_eq!(
            ids(&[EventKind::ToolCall]),
            ids(&[EventKind::ToolResult, EventKind::Error])
        );
        let failures = said(EventKind::Error);
        assert!(failures[0].ends_with("file does not exist"));
        assert!(failures[1].contains("rig-terminal"));

        let touched: Vec<_> = out.events.iter().flat_map(|e| &e.files_touched).collect();
        let ops: Vec<_> = touched.iter().map(|f| f.op).collect();
        let (read, write, edit) = (FileOp::Read, FileOp::Write, FileOp::Edit);
        assert_eq!(ops, [read, read, read, write, edit]);
        assert!(touched[0].path_rel.ends_with("/proj/notes.txt"));

        let used: Vec<_> = out.events.iter().filter_map(|e| e.usage.as_ref()).collect();
        assert_eq!(used.len(), 11);
        assert_eq!((used[0].input_tokens, used[0].cache_read_tokens), (61, 40));
        assert_eq!(used.iter().map(|u| u.output_tokens).sum::<i64>(), 11 * 11);
        let model = out.sessions[0].primary_model.as_deref();
        assert_eq!(model, Some("gemini-4-neon-high"));
        assert_eq!(out.sessions[0].external_session_id, "c1");
    }

    #[test]
    fn a_growing_chat_is_saved_the_same_in_pieces_as_at_once() {
        for (chat, metadata) in [(CHAT, None), (SUBAGENT, Some(SUBAGENT_METADATA))] {
            let home = Home::new();
            if let Some(blob) = metadata {
                home.metadata("c", blob);
            }
            let whole = read(&home.chat("antigravity-cli", "c", chat), None);
            for step in [1, 7, 301] {
                let (mut events, mut prev, mut last) = (vec![], None, None);
                let ends = (0..chat.len()).step_by(chat.len() / step + 1);
                for end in ends.chain([chat.len()]) {
                    let src = home.chat("antigravity-cli", "c", &chat[..end]);
                    let out = read(&src, prev.as_ref());
                    events.extend(out.events);
                    prev = out.next_checkpoint.or(prev);
                    last = out.sessions.into_iter().next().or(last);
                }
                assert_eq!(events, whole.events, "{step} pieces");
                let last = last.unwrap();
                assert_eq!(last.started_at, whole.sessions[0].started_at);
                assert_eq!(
                    last.parent_session_uid,
                    whole.sessions[0].parent_session_uid
                );
            }
        }
    }

    #[test]
    fn a_real_subagent_names_its_parent_role_and_task() {
        let home = Home::new();
        let id = "780c2e11-2a6b-422b-8159-729e13bb8c3e";
        home.metadata(id, SUBAGENT_METADATA);
        let src = home.chat("antigravity-cli", id, SUBAGENT);
        let about = About::read(&src.path);
        assert_eq!(about.folders, ["/tmp/tk-rig-agy/proj"]);

        let out = read(&src, None);
        let parent = derive_session_uid("t", HARNESS, "7e838d90-070a-4a72-af1a-1dbfc79c1f83");
        assert_eq!(out.sessions[0].parent_session_uid, Some(parent));
        assert_eq!(out.sessions[0].parent_link, Some(SessionLink::SubAgent));
        assert_eq!(out.sessions[0].title.as_deref(), Some("Rig Prober"));
        assert_eq!(out.events[0].event_kind, EventKind::UserMsg);
        assert_eq!(out.events[0].text_body, "PLAIN probe the rig");
    }

    #[test]
    fn repo_and_title_come_from_the_stores_beside_the_transcript() {
        let home = Home::new();
        let (api, web) = (home.repo("api"), home.repo("web"));
        home.metadata("c", &[workspace(&api), workspace(&web)].concat());
        let list = home.write("antigravity-cli/conversation_summaries.db", "");
        let list = Connection::open(list).unwrap();
        list.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text,
                workspace_uris text, parent_conversation_id text);
             INSERT INTO conversation_summaries VALUES ('c', 'Fix the login', '[]', '');",
        )
        .unwrap();
        list.execute(
            "INSERT INTO conversation_summaries VALUES ('old', '', ?1, 'c')",
            [json!([crate::tests::file_uri(&web)]).to_string()],
        )
        .unwrap();

        let ses = &read(&home.chat("antigravity-cli", "c", CHAT), None).sessions[0];
        assert_eq!(ses.repo_slug.as_deref(), Some("example.com/acme/api"));
        assert_eq!(ses.title.as_deref(), Some("Fix the login"));
        assert!(ses.cwd_hash.is_some() && ses.parent_session_uid.is_none());

        let ses = &read(&home.chat("antigravity-cli", "old", CHAT), None).sessions[0];
        assert_eq!(ses.repo_slug.as_deref(), Some("example.com/acme/web"));
        assert!(ses.title.is_none() && ses.parent_session_uid.is_some());
    }

    #[test]
    fn a_chat_with_any_ignored_folder_is_held_back() {
        let home = Home::new();
        let (api, web) = (home.repo("api"), home.repo("web"));
        home.metadata("c", &[workspace(&api), workspace(&web)].concat());
        let src = home.chat("antigravity-cli", "c", CHAT);
        assert!(!is_left_out(
            read(&src, None).sessions[0].repo_slug.as_deref()
        ));
        home.write("web/.traceignore", "*\n");
        let ses = &read(&src, None).sessions[0];
        assert!(is_left_out(ses.repo_slug.as_deref()));
    }

    #[test]
    fn a_new_chat_waits_until_its_folder_is_written() {
        let home = Home::new();
        let store = home.write("antigravity-cli/conversations/c.db", "");
        let src = home.chat("antigravity-cli", "c", CHAT);
        let out = read(&src, None);
        assert!(out.events.is_empty() && out.next_checkpoint.is_none());
        assert_eq!(std::fs::metadata(&store).unwrap().len(), 0);

        let old = SystemTime::now() - WAIT_FOR_FOLDER * 2;
        let log = std::fs::File::options().append(true).open(&src.path);
        log.unwrap().set_modified(old).unwrap();
        assert!(!read(&src, None).events.is_empty());
    }

    #[test]
    fn refused_running_and_unordered_results_keep_their_own_tool() {
        let ask = json!([{"name": "run_command", "args": {"CommandLine": "\"ls\""}},
            {"name": "write_to_file", "args": {"TargetFile": "\"/p/a.txt\"", "Overwrite": "true"}},
            {"name": "run_command", "args": {}}]);
        let at = "2026-12-22T15:45:24Z";
        let clock =
            "Created At: 2026-12-22T09:45:24-06:00\nCompleted At: 2026-12-22T09:45:27-06:00";
        let out = read_lines(&[
            json!({"step_index": 0, "type": "USER_INPUT", "created_at": at, "content": "go"}),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": at, "tool_calls": ask}),
            json!({"step_index": 3, "type": "GENERIC", "status": "ERROR", "created_at": at,
                "error": "user denied permission for write_file"}),
            json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "created_at": at,
                "content": format!("{clock}\nfine")}),
            json!({"step_index": 4, "type": "GENERIC", "status": "RUNNING", "created_at": at}),
            json!({"step_index": 9, "type": "VIEW_FILE", "source": "MODEL", "status": "DONE",
                "created_at": at, "content": "text"}),
            json!({"step_index": 10, "type": "CHECKPOINT", "source": "SYSTEM", "created_at": at,
                "content": "Summary", "input_tokens": 8000, "output_tokens": 20}),
        ]);
        let results = tools(&out, &[EventKind::ToolResult, EventKind::Error]);
        let result = |name: &str, status| (name.to_string(), status, None);
        assert_eq!(
            results,
            [
                result("write_to_file", ToolStatus::Denied),
                result("run_command", ToolStatus::Ok),
                result("run_command", ToolStatus::Unknown),
                result("view_file", ToolStatus::Ok),
            ]
        );
        let unasked = out.events.iter().find(|e| e.text_body == "text").unwrap();
        assert_eq!(unasked.tool_call.as_ref().unwrap().call_id, None);
        let done = out.events.iter().find(|e| e.text_body == "fine").unwrap();
        assert_eq!(done.tool_call.as_ref().unwrap().duration_ms, Some(3000));
        let asked = &out.events[1..4];
        assert_eq!(asked[0].text_body, r#"run_command({"CommandLine":"ls"})"#);
        assert_eq!(asked[1].files_touched[0].path_rel, "/p/a.txt");
        let last = out.events.last().unwrap();
        assert_eq!(last.event_kind, EventKind::Meta);
        assert_eq!(last.usage.as_ref().unwrap().input_tokens, 8000);
    }

    #[test]
    fn the_command_line_tool_and_the_app_are_both_found() {
        let home = Home::new();
        home.chat("antigravity-cli", "one", CHAT);
        home.chat("antigravity", "two", CHAT);
        let short = "antigravity-cli/brain/one/.system_generated/logs/transcript.jsonl";
        home.write(short, CHAT);
        let found = home.found();
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|s| s.path.ends_with("transcript_full.jsonl"))
        );
    }

    #[test]
    fn damaged_metadata_never_panics() {
        for cut in 0..SUBAGENT_METADATA.len() {
            About::default().take_metadata(&SUBAGENT_METADATA[..cut]);
            let mut bent = SUBAGENT_METADATA.to_vec();
            bent[cut] ^= 0xff;
            About::default().take_metadata(&bent);
        }
        assert!(proto_fields(&[0xff; 32]).is_empty());
    }

    #[test]
    fn the_result_of_a_call_names_the_subagent_it_made() {
        let step = |index: i64, kind: &str, more: Value| {
            let mut line = json!({"step_index": index, "source": "MODEL", "type": kind,
                "status": "DONE", "created_at": "2026-12-22T15:43:28Z"});
            line.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            line
        };
        let made = "Created At: 2026-12-22T09:43:28-06:00\nCompleted At: 2026-12-22T09:43:28-06:00\n\
            Created the following subagent:\n{\n  \"conversationId\": \"helper\",\n  \"workspaceUris\": []\n}\n\
            The subagent will send you a message.";
        let calls = json!({"tool_calls": [
            {"name": "invoke_subagent", "args": {}}, {"name": "view_file", "args": {}}]});
        let out = read_lines(&[
            step(1, "PLANNER_RESPONSE", calls),
            step(2, "GENERIC", json!({"content": made})),
            step(3, "GENERIC", json!({"content": made})),
        ]);
        let records = out.events.iter().filter_map(|e| e.tool_call.as_ref());
        let started: Vec<_> = records
            .map(|c| (c.call_id.as_deref(), c.started_session_uid.clone()))
            .collect();
        let helper = Some(derive_session_uid("t", HARNESS, "helper"));
        assert_eq!(
            started,
            [
                (Some("1:0"), None),
                (Some("1:1"), None),
                (Some("1:0"), helper),
                (Some("1:1"), None)
            ]
        );
    }
}
