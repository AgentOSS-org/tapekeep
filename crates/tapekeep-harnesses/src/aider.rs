use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveDateTime, TimeDelta, TimeZone, Utc};
use serde_json::json;
use tapekeep_schema::{
    EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, SessionUpsert, UsageRecord,
    blake3_hex, derive_event_uid, derive_session_uid, token_count,
};
use tapekeep_spool::SourceCheckpoint;

use crate::cline::only_new;
use crate::safe_fs::{MAX_SAFE_FILE_BYTES, open_regular_path, resolve_repo_context};
use crate::{DiscoveredSource, HarnessError, PollOutput};

const INPUT_HISTORY: &str = ".aider.input.history";
const SESSION_START: &str = "# aider chat started at ";
const SECONDS: &str = "%Y-%m-%d %H:%M:%S";
const LINE_END: &str = "  ";
const QUIET: Duration = Duration::from_secs(10);

pub(crate) fn poll_history(
    namespace: &str,
    source: &DiscoveredSource,
    prev: Option<&SourceCheckpoint>,
) -> Result<PollOutput, HarnessError> {
    let (mut file, ident) = open_regular_path(&source.path, MAX_SAFE_FILE_BYTES)?;
    if prev.is_some_and(|cp| cp.mtime_ns == ident.mtime_ns && cp.size_bytes == ident.size_bytes) {
        return Ok(PollOutput::default());
    }
    let quiet = is_quiet(&source.path, QUIET);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if !quiet {
        let whole_lines = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        bytes.truncate(whole_lines);
    }
    let raw = String::from_utf8_lossy(&bytes);
    let repo_slug = source.repo_slug.clone().or_else(|| {
        let root = source.path.parent()?;
        resolve_repo_context(root)?.repo_slug
    });
    let mut reader = HistoryReader {
        namespace,
        source_id: &source.source_id,
        repo_slug,
        typed: read_typed_prompts(&source.path),
        seen_labels: HashMap::new(),
        sessions: Vec::new(),
        events: Vec::new(),
        current: None,
        undated: HashSet::new(),
    };
    let waiting = reader.read(&raw, quiet);
    let mut out = only_new(source, prev, &ident, &raw, reader.sessions, reader.events);
    out.undated = reader.undated;
    if waiting && let Some(cp) = &mut out.next_checkpoint {
        cp.mtime_ns = 0;
    }
    Ok(out.mark_retelling())
}

pub(crate) fn is_quiet(path: &Path, at_least: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at.max(UNIX_EPOCH)).ok())
        .is_some_and(|age| age >= at_least)
}

fn local_time(text: &str, format: &str) -> Option<DateTime<Utc>> {
    let naive = NaiveDateTime::parse_from_str(text.trim(), format).ok()?;
    let local = Local.from_local_datetime(&naive).earliest();
    Some(local.map_or_else(|| naive.and_utc(), |t| t.with_timezone(&Utc)))
}

struct TypedPrompt {
    at: DateTime<Utc>,
    first_line: String,
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

fn read_typed_prompts(chat_file: &Path) -> Vec<TypedPrompt> {
    let path = chat_file.with_file_name(INPUT_HISTORY);
    let Ok((mut file, _)) = open_regular_path(&path, MAX_SAFE_FILE_BYTES) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let mut out: Vec<TypedPrompt> = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Some(at) = line
            .strip_prefix("# ")
            .and_then(|t| local_time(t, "%Y-%m-%d %H:%M:%S%.f"))
        {
            out.push(TypedPrompt {
                at,
                first_line: String::new(),
            });
        } else if let Some(text) = line.strip_prefix('+')
            && let Some(last) = out.last_mut()
            && last.first_line.is_empty()
        {
            last.first_line = text.trim().to_string();
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    SessionStart,
    Prompt,
    Reply,
    Notice,
}

#[derive(Debug)]
struct Block {
    kind: BlockKind,
    text: String,
    complete: bool,
}

fn is_usage_line(line: &str) -> bool {
    line.strip_prefix("> Tokens: ")
        .is_some_and(|rest| rest.contains(" sent"))
}

fn session_start(line: &str) -> Option<&str> {
    let label = line.strip_prefix(SESSION_START)?.trim();
    local_time(label, SECONDS).map(|_| label)
}

fn prompt_text(line: &str) -> Option<&str> {
    let rest = line.strip_suffix(LINE_END)?.strip_prefix("####")?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix(' ')
}

fn notice_text(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('>').filter(|r| r.starts_with(' '))?;
    Some(rest.strip_suffix(LINE_END).unwrap_or(rest).trim_start())
}

fn split_blocks(raw: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut after_blank = true;
    for line in raw.lines() {
        let blank = line.is_empty();
        let ended = line.ends_with(LINE_END);
        let last_kind = blocks.last().map(|b| b.kind);
        let in_notice = blocks
            .last()
            .is_some_and(|b| b.kind == BlockKind::Notice && !b.complete);
        let in_reply = last_kind == Some(BlockKind::Reply);
        let next_prompt_line = last_kind == Some(BlockKind::Prompt) && !after_blank;
        let begins_notice = if after_blank {
            ended || is_usage_line(line)
        } else {
            !in_reply
        };

        let (begin, text, complete) = if let Some(label) = session_start(line) {
            (Some(BlockKind::SessionStart), label, true)
        } else if in_notice {
            (None, line.strip_suffix(LINE_END).unwrap_or(line), ended)
        } else if let Some(text) = prompt_text(line).filter(|_| after_blank || next_prompt_line) {
            let begin = (!next_prompt_line).then_some(BlockKind::Prompt);
            (begin, text, false)
        } else if let Some(text) = notice_text(line).filter(|_| begins_notice) {
            (Some(BlockKind::Notice), text, ended)
        } else if in_reply {
            (None, line, false)
        } else if !blank {
            (Some(BlockKind::Reply), line, false)
        } else {
            if let Some(last) = blocks.last_mut() {
                last.complete = true;
            }
            after_blank = true;
            continue;
        };
        after_blank = blank;
        match (begin, blocks.last_mut()) {
            (None, Some(last)) => {
                last.text.push('\n');
                last.text.push_str(text);
                last.complete = complete;
            }
            (kind, _) => blocks.push(Block {
                kind: kind.unwrap_or(BlockKind::Reply),
                text: text.to_string(),
                complete,
            }),
        }
    }
    blocks
}

fn notice_model(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line
            .strip_prefix("Main model: ")
            .or_else(|| line.strip_prefix("Model: "))?;
        let (model, format) = rest.split_once(" with ")?;
        format
            .contains(" edit format")
            .then(|| model.trim().to_string())
    })
}

fn parse_count(text: &str) -> Option<i64> {
    let digits = text.replace(',', "");
    match digits.strip_suffix('k') {
        Some(thousands) => {
            let (whole, tenths) = thousands.split_once('.').unwrap_or((thousands, "0"));
            let whole = whole.parse::<i64>().ok()?.saturating_mul(1000);
            let tenths = tenths.parse::<i64>().ok()?.saturating_mul(100);
            Some(whole.saturating_add(tenths))
        }
        None => digits.parse().ok(),
    }
}

fn parse_usage(notice: &str) -> Option<UsageRecord> {
    let line = notice.lines().next()?.strip_prefix("Tokens: ")?;
    let mut usage = UsageRecord {
        dedup_key: String::new(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
    };
    for part in line.split(". ").next()?.trim_end_matches('.').split(", ") {
        let (count, name) = part.split_once(' ')?;
        let count = token_count(Some(parse_count(count)?));
        match name {
            "sent" => usage.input_tokens = count,
            "received" => usage.output_tokens = count,
            "cache hit" => usage.cache_read_tokens = count,
            "cache write" => usage.cache_write_tokens = count,
            _ => {}
        }
    }
    // why: "sent" includes what came from the cache once and what was written to it twice
    let cached = usage.cache_read_tokens + 2 * usage.cache_write_tokens;
    usage.input_tokens = (usage.input_tokens - cached).max(0);
    Some(usage)
}

fn split_thinking(text: &str) -> (Option<&str>, &str) {
    let Some((tag, rest)) = text
        .strip_prefix('<')
        .and_then(|t| t.split_once('>'))
        .filter(|(tag, _)| *tag == "think" || tag.starts_with("thinking-content-"))
    else {
        return (None, text);
    };
    match rest.split_once(&format!("</{tag}>")) {
        Some((thinking, answer)) => (Some(thinking.trim()), answer.trim()),
        None => (Some(rest.trim()), ""),
    }
}

struct WaitingReply {
    text: String,
    notices: Vec<String>,
}

struct OpenSession {
    uid: String,
    external_id: String,
    now: DateTime<Utc>,
    is_dated: bool,
    ends: Option<DateTime<Utc>>,
    model: Option<String>,
    index: usize,
    count: i64,
    opening_notices: Option<Vec<String>>,
    reply: Option<WaitingReply>,
}

struct HistoryReader<'a> {
    namespace: &'a str,
    source_id: &'a str,
    repo_slug: Option<String>,
    typed: Vec<TypedPrompt>,
    seen_labels: HashMap<String, u32>,
    sessions: Vec<SessionUpsert>,
    events: Vec<EventRecord>,
    undated: HashSet<String>,
    current: Option<OpenSession>,
}

impl HistoryReader<'_> {
    fn read(&mut self, raw: &str, quiet: bool) -> bool {
        let blocks = split_blocks(raw);
        let last = blocks.len().saturating_sub(1);
        let mut starts = blocks
            .iter()
            .filter(|b| b.kind == BlockKind::SessionStart)
            .filter_map(|b| local_time(&b.text, SECONDS))
            .skip(1)
            .collect::<Vec<_>>()
            .into_iter();
        let mut waiting = false;
        for (i, block) in blocks.into_iter().enumerate() {
            if block.kind == BlockKind::SessionStart {
                self.finish_reply(None);
                self.start_session(&block.text, starts.next());
                continue;
            }
            if self.current.is_none() {
                continue;
            }
            if block.kind != BlockKind::Notice {
                self.finish_reply(None);
            }
            if !(block.complete || i < last || quiet) {
                waiting = true;
                break;
            }
            match block.kind {
                BlockKind::Prompt => self.prompt(block.text),
                BlockKind::Reply => self.reply(&block.text),
                _ => self.notice(block.text),
            }
        }
        if quiet {
            self.finish_reply(None);
        }
        waiting || self.current.as_ref().is_some_and(|s| s.reply.is_some())
    }

    fn start_session(&mut self, label: &str, ends: Option<DateTime<Utc>>) {
        let times = self.seen_labels.entry(label.to_string()).or_default();
        *times += 1;
        let mut external_id = format!("{}:{label}", self.source_id);
        if *times > 1 {
            external_id = format!("{external_id}#{times}");
        }
        let uid = derive_session_uid(self.namespace, HarnessKind::Aider, &external_id);
        let told_start = local_time(label, SECONDS);
        if told_start.is_none() {
            self.undated.insert(uid.clone());
        }
        self.current = Some(OpenSession {
            uid,
            external_id,
            now: told_start.unwrap_or_else(Utc::now),
            is_dated: false,
            ends,
            model: None,
            index: self.sessions.len(),
            count: 0,
            opening_notices: Some(Vec::new()),
            reply: None,
        });
    }

    fn begin_talking(&mut self) {
        let Some(open) = self.current.as_mut() else {
            return;
        };
        let Some(notices) = open.opening_notices.take() else {
            return;
        };
        self.sessions.push(SessionUpsert {
            session_uid: open.uid.clone(),
            harness: HarnessKind::Aider,
            external_session_id: open.external_id.clone(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: None,
            repo_slug: self.repo_slug.clone(),
            git_branch: None,
            cwd_hash: None,
            primary_model: open.model.clone(),
            visibility: None,
            title_from_tool: false,
            started_at: open.now,
        });
        for text in notices {
            self.push_notice(text);
        }
    }

    fn prompt(&mut self, text: String) {
        self.begin_talking();
        let Some(open) = self.current.as_mut() else {
            return;
        };
        let wanted = first_line(&text);
        let found = self.typed.iter().position(|t| {
            t.at >= open.now && open.ends.is_none_or(|end| t.at < end) && t.first_line == wanted
        });
        if let Some(i) = found {
            open.now = self.typed[i].at;
            // why: `aider --message` notes the same prompt twice within a millisecond
            let repeats = self.typed[i + 1..]
                .iter()
                .take_while(|t| t.first_line == wanted && t.at - open.now < TimeDelta::seconds(1))
                .count();
            self.typed.drain(..=i + repeats);
        }
        if let Some(open) = self.current.as_mut() {
            open.is_dated = found.is_some();
        }
        self.push(EventKind::UserMsg, "user", text, None, None);
        if let Some(open) = self.current.as_mut() {
            open.is_dated = false;
        }
    }

    fn reply(&mut self, text: &str) {
        self.begin_talking();
        if let Some(open) = self.current.as_mut() {
            open.reply = Some(WaitingReply {
                text: text.trim().to_string(),
                notices: Vec::new(),
            });
        }
    }

    fn finish_reply(&mut self, usage_notice: Option<&str>) {
        let Some(reply) = self.current.as_mut().and_then(|s| s.reply.take()) else {
            return;
        };
        let usage = usage_notice.and_then(parse_usage);
        let (thinking, answer) = split_thinking(&reply.text);
        if let Some(thinking) = thinking.filter(|t| !t.is_empty()) {
            let text = thinking.to_string();
            self.push(EventKind::Thinking, "assistant", text, None, None);
        }
        if !answer.is_empty() || usage.is_some() {
            let text = answer.to_string();
            self.push(
                EventKind::AssistantMsg,
                "assistant",
                text,
                usage,
                usage_notice,
            );
        }
        for text in reply.notices {
            self.push_notice(text);
        }
    }

    fn notice(&mut self, text: String) {
        let Some(open) = self.current.as_mut() else {
            return;
        };
        if let Some(model) = notice_model(&text) {
            open.model = Some(model);
            if open.opening_notices.is_none()
                && let Some(session) = self.sessions.get_mut(open.index)
            {
                session.primary_model.clone_from(&open.model);
            }
        }
        if text.trim().is_empty() {
            return;
        }
        if let Some(opening) = &mut open.opening_notices {
            opening.push(text);
        } else if open.reply.is_some() && parse_usage(&text).is_some() {
            self.finish_reply(Some(&text));
        } else if let Some(reply) = &mut open.reply {
            reply.notices.push(text);
        } else {
            self.push_notice(text);
        }
    }

    fn push_notice(&mut self, text: String) {
        self.push(EventKind::Meta, "system", text, None, None);
    }

    fn push(
        &mut self,
        event_kind: EventKind,
        role: &str,
        text: String,
        usage: Option<UsageRecord>,
        usage_notice: Option<&str>,
    ) {
        let Some(open) = self.current.as_mut() else {
            return;
        };
        open.count += 1;
        let place = format!("aider:{}:{}", open.count, blake3_hex(text.as_bytes()));
        let event_uid = derive_event_uid(&open.uid, &place);
        if !open.is_dated {
            self.undated.insert(event_uid.clone());
        }
        let files_touched = text
            .strip_prefix("Applied edit to ")
            .filter(|_| event_kind == EventKind::Meta)
            .map(|path| FileTouchRecord {
                path_rel: path.trim().to_string(),
                op: FileOp::Edit,
            });
        let raw_verbatim_json = json!({
            "format": "aider_chat_history_md",
            "session": open.external_id,
            "role": role,
            "text": text,
            "usage": usage_notice,
        })
        .to_string();
        self.events.push(EventRecord {
            session_uid: open.uid.clone(),
            seq_num: open.count,
            parent_event_uid: None,
            event_kind,
            role: Some(role.to_string()),
            model: open.model.clone().filter(|_| role == "assistant"),
            occurred_at: open.now,
            text_body: text,
            tool_call: None,
            usage: usage.map(|u| UsageRecord {
                dedup_key: event_uid.clone(),
                ..u
            }),
            event_uid,
            files_touched: files_touched.into_iter().collect(),
            redaction_count: 0,
            raw_verbatim_json,
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        });
    }
}
