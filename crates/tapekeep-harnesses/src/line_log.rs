use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use tapekeep_schema::{EventKind, EventRecord, SessionUpsert, Visibility, blake3_hex};
use tapekeep_spool::SourceCheckpoint;

use crate::parsers::ParsedBatchFragment;
use crate::safe_fs::{is_left_out, open_regular_path, resolve_repo_context};
use crate::shorten::shorten_json_line;
use crate::undated::{is_well_before, retells};
use crate::{HarnessError, PollOutput};

// why: an upload grows to about three times its log, and the server takes 16 MiB
#[derive(Clone, Copy)]
struct Limits {
    piece_bytes: u64,
    piece_lines: u64,
    line_bytes: usize,
}

const LIMITS: Limits = Limits {
    piece_bytes: 2 * 1024 * 1024,
    piece_lines: 4_000,
    line_bytes: 3_584 * 1024,
};

// why: marks a line that has no time, until a line that has one is found
const NO_TIME: DateTime<Utc> = DateTime::UNIX_EPOCH;

pub(crate) struct Line<'a> {
    pub num: i64,
    pub text: &'a str,
    pub fallback_time: DateTime<Utc>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
enum Place {
    #[default]
    NoRepo,
    Repo(Option<String>),
}

impl Place {
    fn repo(&self) -> Option<&Option<String>> {
        match self {
            Self::NoRepo => None,
            Self::Repo(slug) => Some(slug),
        }
    }

    fn slug(&self) -> Option<&str> {
        self.repo()?.as_deref()
    }

    fn is_left_out(&self) -> bool {
        is_left_out(self.slug())
    }
}

// why: most lines leave out the folder, repo or time, so the checkpoint carries what earlier ones said
#[derive(Default, Serialize, Deserialize)]
struct SoFar<R> {
    time: Option<DateTime<Utc>>,
    sessions: BTreeMap<String, SessionUpsert>,
    #[serde(default)]
    copied_chats: BTreeSet<String>,
    // why: a removed worktree no longer names its repo, so what it was is kept
    folders: BTreeMap<String, Place>,
    outside: Option<bool>,
    reader: R,
}

impl<R> SoFar<R> {
    fn parse<F>(
        &mut self,
        parse_line: &mut F,
        repos: &mut RepoLookup,
        num: u64,
        text: &str,
    ) -> ParsedBatchFragment
    where
        F: FnMut(&mut R, &Line<'_>, &mut RepoLookup) -> Option<ParsedBatchFragment>,
    {
        repos.in_this_line.clear();
        repos.moved_to = None;
        let line = Line {
            num: i64::try_from(num).unwrap_or(i64::MAX),
            text,
            fallback_time: self.time.unwrap_or(NO_TIME),
        };
        let frag = parse_line(&mut self.reader, &line, repos).unwrap_or_default();
        if let Some(folder) = &frag.command_folder {
            repos.command_ran_in(folder);
        }
        frag
    }

    // why: a piece never spans two repos, so an allowlist can keep one and leave the other
    fn needs_new_piece(&self, repos: &RepoLookup) -> bool {
        let Some(outside) = self.outside else {
            return false;
        };
        let leaves = repos.moved_to.as_ref();
        leaves.is_some_and(|p| (*p == Place::NoRepo) != outside)
            || repos
                .in_this_line
                .values()
                .any(|p| *p != Place::NoRepo && !self.folders.values().any(|known| known == p))
    }

    // why: the first start, folder and repo win, but the last branch and model, as in the archive
    fn add(
        &mut self,
        frag: ParsedBatchFragment,
        repos: &mut RepoLookup,
        events: &mut Vec<EventRecord>,
        undated: &mut HashSet<String>,
    ) {
        self.folders.append(&mut repos.in_this_line);
        // why: events of one line share its raw text, so what one of them retells all of them do
        if frag.is_undated || frag.is_copy || frag.events.iter().any(retells) {
            undated.extend(frag.events.iter().map(|e| e.event_uid.clone()));
        }
        if frag.is_copy {
            self.copied_chats.extend(frag.sessions.keys().cloned());
        }
        if let Some(place) = repos.moved_to.take() {
            self.outside = Some(place == Place::NoRepo);
        }
        let time = frag
            .events
            .last()
            .map(|e| e.occurred_at)
            .or_else(|| frag.sessions.values().next().map(|s| s.started_at))
            .filter(|t| *t > NO_TIME);
        for (uid, mut new) in frag.sessions {
            let had_folder = |s: &SessionUpsert| s.cwd_hash.is_some();
            if new.cwd_hash.is_some()
                && new.repo_slug.is_none()
                && !self.sessions.get(&uid).is_some_and(had_folder)
            {
                // why: entering a repo later must not show the team what came before it
                new.visibility = Some(Visibility::Private);
            }
            match self.sessions.get_mut(&uid) {
                None => {
                    self.sessions.insert(uid, new);
                }
                Some(old) => {
                    // why: the file that names the real parent can appear after the first lines were read
                    if new.parent_session_uid.is_some() {
                        old.parent_session_uid = new.parent_session_uid;
                        old.parent_link = new.parent_link;
                    }
                    old.parent_call_id = new.parent_call_id.or(old.parent_call_id.take());
                    old.title = old.title.take().or(new.title);
                    old.visibility = old.visibility.or(new.visibility);
                    old.repo_slug = match new.repo_slug {
                        Some(repo) if is_left_out(Some(&repo)) => Some(repo),
                        repo => old.repo_slug.take().or(repo),
                    };
                    old.cwd_hash = old.cwd_hash.take().or(new.cwd_hash);
                    old.git_branch = new.git_branch.or(old.git_branch.take());
                    old.primary_model = new.primary_model.or(old.primary_model.take());
                }
            }
        }
        if !frag.is_undated {
            for ev in &frag.events {
                let chat = self.sessions.get(&ev.session_uid);
                if chat.is_some_and(|s| is_well_before(ev.occurred_at, s.started_at)) {
                    self.copied_chats.insert(ev.session_uid.clone());
                }
            }
        }
        events.extend(frag.events);
        if let Some(time) = time {
            if self.time.is_none() {
                self.date_untimed(time, events);
            }
            self.time = Some(time);
        }
    }

    // why: a `.traceignore` may be new since the last read, and later lines need not name the folder
    fn check_folders_again(&mut self, repos: &mut RepoLookup) {
        repos.before.clone_from(&self.folders);
        let mut places = self.folders.keys().map(|f| repos.place(f));
        if let Some(Place::Repo(reason)) = places.find(Place::is_left_out) {
            for ses in self.sessions.values_mut() {
                ses.repo_slug.clone_from(&reason);
            }
        }
    }

    fn repos(&self) -> Vec<Option<String>> {
        let repos: BTreeSet<_> = self.folders.values().filter_map(Place::repo).collect();
        repos.into_iter().cloned().collect()
    }

    fn date_untimed(&mut self, time: DateTime<Utc>, events: &mut [EventRecord]) {
        for ses in self.sessions.values_mut() {
            ses.started_at = ses.started_at.max(time);
        }
        for ev in events.iter_mut().filter(|e| e.occurred_at <= NO_TIME) {
            ev.occurred_at = time;
        }
    }
}

#[derive(Default)]
pub(crate) struct RepoLookup {
    before: BTreeMap<String, Place>,
    known: HashMap<String, Place>,
    in_this_line: BTreeMap<String, Place>,
    moved_to: Option<Place>,
}

impl RepoLookup {
    pub(crate) fn slug(&mut self, folder: &str) -> Option<String> {
        let place = self.place(folder);
        self.in_this_line.insert(folder.to_string(), place.clone());
        self.moved_to = Some(place.clone());
        match place {
            Place::Repo(slug) => slug,
            Place::NoRepo => None,
        }
    }

    // why: a command often runs in /tmp, which says nothing about where the session works
    fn command_ran_in(&mut self, folder: &str) {
        let place = self.place(folder);
        if place != Place::NoRepo {
            self.in_this_line.insert(folder.to_string(), place);
        }
    }

    fn place(&mut self, folder: &str) -> Place {
        if let Some(known) = self.known.get(folder) {
            return known.clone();
        }
        let place = match resolve_repo_context(Path::new(folder)) {
            Some(repo) => Place::Repo(repo.repo_slug),
            // why: a folder that was left out isn't any more, and it has no repo
            None => {
                let before = self.before.get(folder).cloned().unwrap_or_default();
                if before.is_left_out() {
                    Place::NoRepo
                } else {
                    before
                }
            }
        };
        self.known.insert(folder.to_string(), place.clone());
        place
    }
}

pub(crate) fn tail_jsonl_file<R, F>(
    path: &Path,
    source_id: &str,
    harness: &str,
    prev: Option<&SourceCheckpoint>,
    parse_line: F,
) -> Result<PollOutput, HarnessError>
where
    R: Clone + Default + Serialize + DeserializeOwned,
    F: FnMut(&mut R, &Line<'_>, &mut RepoLookup) -> Option<ParsedBatchFragment>,
{
    #[cfg(test)]
    let limits = tests::LIMITS_HERE.get();
    #[cfg(not(test))]
    let limits = LIMITS;
    read_piece(path, source_id, harness, prev, limits, parse_line)
}

fn read_piece<R, F>(
    path: &Path,
    source_id: &str,
    harness: &str,
    prev: Option<&SourceCheckpoint>,
    limits: Limits,
    mut parse_line: F,
) -> Result<PollOutput, HarnessError>
where
    R: Clone + Default + Serialize + DeserializeOwned,
    F: FnMut(&mut R, &Line<'_>, &mut RepoLookup) -> Option<ParsedBatchFragment>,
{
    let (mut file, ident) = open_regular_path(path, u64::MAX)?;

    let resume = match prev {
        Some(cp)
            if cp.inode == ident.inode
                && cp.dev_id == ident.dev_id
                && ident.size_bytes >= cp.byte_offset
                && starts_with_fingerprint(&mut file, &cp.header_blake3)? =>
        {
            Some(cp)
        }
        _ => None,
    };
    let start = resume.map_or(0, |cp| cp.byte_offset);
    if start >= ident.size_bytes {
        return Ok(PollOutput::default());
    }
    let header_blake3 = fingerprint(&mut file, ident.size_bytes.min(256))?;

    let mut repos = RepoLookup::default();
    let mut so_far = SoFar::<R>::default();
    let mut events = Vec::new();
    let mut undated = HashSet::new();
    if let Some(cp) = resume.filter(|_| start > 0) {
        if let Ok(saved) = serde_json::from_str(&cp.snapshot_hash) {
            so_far = saved;
            so_far.check_folders_again(&mut repos);
        } else {
            // why: a checkpoint from an older version has nothing saved, so read those lines again
            let mut lines = Lines::open(&file, 0, 0, limits.line_bytes)?;
            while lines.at < start
                && let Some(len) = lines.peek()?
            {
                if let Some(text) = lines.take(len)? {
                    let frag = so_far.parse(&mut parse_line, &mut repos, lines.num, &text);
                    so_far.add(frag, &mut repos, &mut events, &mut undated);
                    events.clear();
                    undated.clear();
                }
            }
        }
    }

    let mut touched = HashSet::new();
    let mut more = false;
    let first_line = resume.map_or(0, |cp| cp.line_num);
    let mut lines = Lines::open(&file, start, first_line, limits.line_bytes)?;
    while let Some(len) = lines.peek()? {
        let read = lines.at - start;
        let full = read + len > limits.piece_bytes || lines.num - first_line >= limits.piece_lines;
        if read > 0 && full {
            more = true;
            break;
        }
        let before = (lines.at, lines.num);
        if let Some(text) = lines.take(len)? {
            let reader = so_far.reader.clone();
            let frag = so_far.parse(&mut parse_line, &mut repos, lines.num, &text);
            if read > 0 && so_far.needs_new_piece(&repos) {
                so_far.reader = reader;
                (lines.at, lines.num) = before;
                more = true;
                break;
            }
            touched.extend(frag.sessions.keys().cloned());
            so_far.add(frag, &mut repos, &mut events, &mut undated);
        }
    }
    if lines.at == start {
        return Ok(PollOutput::default());
    }
    if start == 0 && !more && events.iter().all(|e| e.event_kind == EventKind::Meta) {
        // why: the archive settles repo, start and visibility on the first batch, so wait for a message
        return Ok(PollOutput::default());
    }
    if so_far.time.is_none() {
        so_far.date_untimed(DateTime::from_timestamp_nanos(ident.mtime_ns), &mut events);
    }

    let has_no_time = so_far.time.is_none();
    undated.extend(
        touched
            .iter()
            .filter(|uid| has_no_time || so_far.copied_chats.contains(*uid))
            .cloned(),
    );
    let sessions = so_far
        .sessions
        .iter()
        .filter(|(uid, _)| touched.contains(*uid))
        .map(|(_, ses)| ses.clone())
        .collect();
    // why: checkpoints are not scrubbed. The archive keeps the title and branch it already has.
    for ses in so_far.sessions.values_mut() {
        ses.title = None;
        ses.git_branch = None;
    }
    Ok(PollOutput {
        sessions,
        events,
        next_checkpoint: Some(SourceCheckpoint {
            source_id: source_id.to_string(),
            harness: harness.to_string(),
            path: path.display().to_string(),
            dev_id: ident.dev_id,
            inode: ident.inode,
            header_blake3,
            byte_offset: lines.at,
            line_num: lines.num,
            last_rowid: 0,
            last_updated_ts: 0,
            snapshot_hash: serde_json::to_string(&so_far).unwrap_or_default(),
            mtime_ns: ident.mtime_ns,
            size_bytes: ident.size_bytes,
        }),
        more,
        waiting: 0,
        outside_any_repo: so_far.outside == Some(true),
        undated,
        repos: so_far.repos(),
    })
}

struct Lines<'a> {
    reader: BufReader<&'a File>,
    raw: Vec<u8>,
    at: u64,
    num: u64,
    max: usize,
    in_line: bool,
    ended: bool,
}

impl<'a> Lines<'a> {
    fn open(mut file: &'a File, at: u64, num: u64, max: usize) -> std::io::Result<Self> {
        let mut before = *b"\n";
        if at > 0 {
            file.seek(SeekFrom::Start(at - 1))?;
            file.read_exact(&mut before)?;
        }
        file.seek(SeekFrom::Start(at))?;
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, file),
            raw: Vec::new(),
            at,
            num,
            max,
            in_line: before != *b"\n",
            ended: true,
        })
    }

    // why: a half-written JSON object never parses, so a last line that does is complete
    fn peek(&mut self) -> std::io::Result<Option<u64>> {
        self.raw.clear();
        let mut len = 0u64;
        loop {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                self.ended = false;
                let done = len > 0 && self.is_whole_object(len)?;
                return Ok(done.then_some(len));
            }
            let end = buf.iter().position(|b| *b == b'\n').map(|i| i + 1);
            let part = &buf[..end.unwrap_or(buf.len())];
            let used = part.len();
            len += used as u64;
            if len <= self.max as u64 {
                self.raw.extend_from_slice(part);
            }
            self.reader.consume(used);
            if end.is_some() {
                self.ended = true;
                return Ok(Some(len));
            }
        }
    }

    fn is_whole_object(&self, len: u64) -> std::io::Result<bool> {
        let mut file = *self.reader.get_ref();
        file.seek(SeekFrom::Start(self.at))?;
        let line = BufReader::with_capacity(64 * 1024, file.take(len));
        Ok(serde_json::from_reader::<_, HashMap<String, IgnoredAny>>(line).is_ok())
    }

    fn take(&mut self, len: u64) -> std::io::Result<Option<String>> {
        let start = self.at;
        self.at += len;
        // why: the newline of a line saved without it is not a line, and ids can hold the line number
        let rest = self.in_line && len <= 2 && self.raw.trim_ascii().is_empty();
        self.in_line = !self.ended;
        self.num += u64::from(!rest);
        let text = if len <= self.max as u64 {
            String::from_utf8_lossy(&self.raw).trim().to_string()
        } else {
            let mut file = *self.reader.get_ref();
            let short = shorten_json_line(
                || {
                    file.seek(SeekFrom::Start(start))?;
                    let line = BufReader::with_capacity(64 * 1024, file).take(len);
                    Ok(line.chain(&b"\n"[..]))
                },
                self.max,
            )?;
            self.reader.seek(SeekFrom::Start(self.at))?;
            short.unwrap_or_default()
        };
        Ok(Some(text).filter(|t| !t.is_empty()))
    }
}

fn fingerprint(file: &mut File, len: u64) -> std::io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut head = Vec::new();
    Read::take(&mut *file, len).read_to_end(&mut head)?;
    Ok(format!("{len}:{}", blake3_hex(&head)))
}

fn starts_with_fingerprint(file: &mut File, expected: &str) -> std::io::Result<bool> {
    if expected.is_empty() {
        return Ok(true);
    }
    let Some(len) = expected
        .split_once(':')
        .and_then(|(len, _)| len.parse().ok())
    else {
        return Ok(false);
    };
    Ok(fingerprint(file, len)? == expected)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::{Index, select, subsequence};
    use serde_json::{Value, json};
    use tapekeep_schema::{HarnessKind, ToolStatus};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{AdapterTier, DiscoveredSource, HeldChat, adapter_for};

    thread_local! {
        pub(super) static LIMITS_HERE: Cell<Limits> = const { Cell::new(LIMITS) };
    }

    const API: Option<&str> = Some("github.com/acme/api");

    fn repo(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(dir.join(".git")).unwrap();
        let url = format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n");
        fs::write(dir.join(".git/config"), url).unwrap();
        dir
    }

    fn at(sec: u32) -> String {
        format!("2026-12-21T10:00:{sec:02}.000Z")
    }

    fn sample(harness: HarnessKind, api: &Path, other: &Path) -> Vec<Value> {
        match harness {
            HarnessKind::ClaudeCode => vec![
                json!({"type": "mode", "sessionId": "s", "mode": "default"}),
                json!({"type": "queue-operation", "sessionId": "s", "timestamp": at(0)}),
                json!({"type": "user", "uuid": "a", "sessionId": "s", "cwd": api, "gitBranch": "main",
                    "timestamp": at(1), "message": {"role": "user", "content": "hi"}}),
                json!({"type": "assistant", "uuid": "b", "sessionId": "s", "cwd": api, "timestamp": at(2),
                    "message": {"id": "m1", "role": "assistant", "model": "claude-x",
                        "content": [{"type": "text", "text": "yo"}],
                        "usage": {"input_tokens": 10, "output_tokens": 3}}}),
                json!({"type": "last-prompt", "sessionId": "s", "lastPrompt": "hi"}),
                json!({"type": "user", "uuid": "c", "sessionId": "s", "cwd": other, "gitBranch": "fix",
                    "timestamp": at(9), "message": {"role": "user", "content": "more"}}),
                json!({"type": "cost-state", "sessionId": "s"}),
            ],
            HarnessKind::Codex => vec![
                json!({"timestamp": at(0), "type": "session_meta",
                    "payload": {"id": "t1", "session_id": "root", "cwd": api}}),
                json!({"timestamp": at(1), "type": "turn_context", "payload": {"cwd": api, "model": "gpt-x"}}),
                json!({"timestamp": at(2), "type": "response_item", "payload": {"type": "message", "id": "msg_1",
                    "role": "user", "content": [{"type": "input_text", "text": "hi"}]}}),
                json!({"timestamp": at(3), "type": "event_msg", "payload": {"type": "token_count",
                    "info": {"total_token_usage": {"input_tokens": 1000, "output_tokens": 10}}}}),
                json!({"type": "event_msg", "payload": {"type": "exec_command_end", "cwd": other}}),
                json!({"timestamp": at(5), "type": "event_msg", "payload": {"type": "token_count",
                    "info": {"total_token_usage": {"input_tokens": 1100, "output_tokens": 15}}}}),
                json!({"timestamp": at(6), "type": "turn_context", "payload": {"cwd": other, "model": "gpt-y"}}),
                json!({"timestamp": at(7), "type": "event_msg", "payload": {"type": "token_count",
                    "info": {"total_token_usage": {"input_tokens": 1200, "output_tokens": 15}}}}),
            ],
            HarnessKind::Pi => vec![
                json!({"type": "session", "version": 3, "id": "p1", "timestamp": at(0), "cwd": api,
                    "parentSession": "/x/2026-12-20T10-00-00-000Z_p0.jsonl"}),
                json!({"type": "message", "id": "e1", "parentId": null, "timestamp": at(1),
                    "message": {"role": "user", "content": "hi"}}),
                json!({"type": "message", "id": "e2", "parentId": "e1", "timestamp": at(2),
                    "message": {"role": "assistant", "model": "pi-x", "content": [{"type": "text", "text": "yo"}],
                        "usage": {"input": 5, "output": 2}}}),
                json!({"type": "message", "id": "e3", "parentId": "e2", "timestamp": at(3),
                    "message": {"role": "user", "content": "more"}}),
            ],
            HarnessKind::Goose => vec![
                json!({"working_dir": api, "description": "fix it", "message_count": 2}),
                json!({"role": "user", "created": 1_766_311_201, "content": [{"type": "text", "text": "hi"}]}),
                json!({"role": "assistant", "created": 1_766_311_205, "content": [{"type": "text", "text": "yo"}]}),
                json!({"role": "user", "content": [{"type": "text", "text": "no time"}]}),
            ],
            HarnessKind::Copilot => vec![
                json!({"type": "session.start", "id": "e0", "data": {"sessionId": "log"}, "timestamp": at(0)}),
                json!({"type": "user.message", "id": "e1", "data": {"content": "hi"}, "timestamp": at(1)}),
                json!({"type": "assistant.message", "id": "e2", "data": {"content": "yo", "model": "cp-x"}}),
                json!({"type": "user.message", "id": "e3", "data": {"content": "more"}, "timestamp": at(8)}),
            ],
            _ => vec![
                json!({"step_index": 0, "type": "USER_INPUT", "timestamp": at(0), "content": "hi"}),
                json!({"step_index": 1, "type": "PLANNER_RESPONSE", "model": "g-x", "content": "yo",
                    "input_tokens": 7, "output_tokens": 2}),
                json!({"step_index": 2, "type": "USER_INPUT", "timestamp": at(4), "content": "more"}),
            ],
        }
    }

    const LINE_LOGS: [HarnessKind; 6] = [
        HarnessKind::ClaudeCode,
        HarnessKind::Codex,
        HarnessKind::Pi,
        HarnessKind::Goose,
        HarnessKind::Copilot,
        HarnessKind::Antigravity,
    ];

    struct Log {
        _dir: TempDir,
        src: DiscoveredSource,
        cp: Option<SourceCheckpoint>,
    }

    impl Log {
        fn new(harness: HarnessKind) -> Self {
            let dir = tempdir().unwrap();
            let folder = dir.path().join("conv/.system_generated/logs");
            fs::create_dir_all(&folder).unwrap();
            let name = match harness {
                HarnessKind::Copilot => "events.jsonl",
                _ => "log.jsonl",
            };
            let src = DiscoveredSource {
                source_id: "src".into(),
                harness,
                tier: AdapterTier::Tier1Verified,
                path: folder.join(name),
                size_bytes: 0,
                note: String::new(),
                repo_slug: None,
            };
            Self {
                _dir: dir,
                src,
                cp: None,
            }
        }

        fn append(&self, bytes: &[u8]) {
            let mut open = fs::OpenOptions::new();
            let mut f = open.create(true).append(true).open(&self.src.path).unwrap();
            f.write_all(bytes).unwrap();
        }

        fn read(&mut self) -> PollOutput {
            let adapter = adapter_for(self.src.harness).unwrap();
            let out = adapter
                .poll_incremental("t", &self.src, self.cp.as_ref())
                .unwrap();
            if out.next_checkpoint.is_some() {
                self.cp.clone_from(&out.next_checkpoint);
            }
            out
        }
    }

    #[derive(Default, Debug, PartialEq)]
    struct Archive {
        sessions: BTreeMap<String, SessionUpsert>,
        events: Vec<EventRecord>,
    }

    impl Archive {
        fn ingest(&mut self, out: PollOutput) {
            for mut new in out.sessions {
                match self.sessions.get_mut(&new.session_uid) {
                    None => {
                        let no_repo = new.repo_slug.is_none().then_some(Visibility::Private);
                        new.visibility = new.visibility.or(no_repo);
                        self.sessions.insert(new.session_uid.clone(), new);
                    }
                    Some(old) => {
                        old.title = old.title.take().or(new.title);
                        old.repo_slug = old.repo_slug.take().or(new.repo_slug);
                        old.git_branch = new.git_branch.or(old.git_branch.take());
                        old.primary_model = new.primary_model.or(old.primary_model.take());
                    }
                }
            }
            self.events.extend(out.events);
        }
    }

    fn bytes_of(lines: &[Value]) -> Vec<u8> {
        lines
            .iter()
            .flat_map(|l| format!("{l}\n").into_bytes())
            .collect()
    }

    fn read_in_pieces(harness: HarnessKind, log: &[u8], cuts: &[usize], forget: bool) -> Archive {
        let mut src = Log::new(harness);
        let mut archive = Archive::default();
        let mut from = 0;
        for to in cuts.iter().copied().chain([log.len()]) {
            src.append(&log[from..to]);
            from = to;
            loop {
                let before = src.cp.as_ref().map_or(0, |cp| cp.byte_offset);
                let out = src.read();
                let after = src.cp.as_ref().map_or(0, |cp| cp.byte_offset);
                let limits = LIMITS_HERE.get();
                let [a, b] = [before, after].map(|n| usize::try_from(n).unwrap());
                let piece = &log[a..b];
                let piece = piece.strip_prefix(b"\n").unwrap_or(piece);
                let lines = piece.split_inclusive(|b| *b == b'\n');
                assert!(after - before <= limits.piece_bytes || lines.clone().count() == 1);
                assert!(lines.count() as u64 <= limits.piece_lines);
                assert!(!out.more || after > before);
                let more = out.more;
                archive.ingest(out);
                if forget && let Some(cp) = &mut src.cp {
                    cp.snapshot_hash.clear();
                }
                if !more {
                    break;
                }
            }
        }
        archive
    }

    fn for_each_harness(check: impl Fn(HarnessKind) + Sync) {
        std::thread::scope(|s| {
            for harness in LINE_LOGS {
                let check = &check;
                s.spawn(move || check(harness));
            }
        });
    }

    #[test]
    fn reading_a_log_in_pieces_saves_what_one_read_saves() {
        let home = tempdir().unwrap();
        let (api, other) = (repo(home.path(), "api"), repo(home.path(), "other"));
        for_each_harness(|harness| {
            let log = bytes_of(&sample(harness, &api, &other));
            let whole = read_in_pieces(harness, &log, &[], false);
            assert_eq!(whole.sessions.len(), 1, "{harness:?}");
            assert_eq!(
                whole.events.len(),
                sample(harness, &api, &other).len(),
                "{harness:?}"
            );

            // why: `forget` stands in for a checkpoint written before facts were saved in it
            for forget in [false, true] {
                for cut in 1..log.len() {
                    let pieces = read_in_pieces(harness, &log, &[cut], forget);
                    assert_eq!(pieces, whole, "{harness:?} cut at {cut}, forget={forget}");
                }
                let mut seed = 7usize;
                for round in 0..60 {
                    let mut cuts: Vec<usize> = (0..round % 9)
                        .map(|_| {
                            seed = seed
                                .wrapping_mul(6_364_136_223_846_793_005)
                                .wrapping_add(1_442_695);
                            (seed >> 24) % log.len()
                        })
                        .collect();
                    cuts.sort_unstable();
                    let pieces = read_in_pieces(harness, &log, &cuts, forget);
                    assert_eq!(pieces, whole, "{harness:?} cuts {cuts:?}, forget={forget}");
                }
            }
        });
    }

    fn config(cases: u32) -> ProptestConfig {
        let mut config = ProptestConfig::default();
        if std::env::var_os("PROPTEST_CASES").is_none() {
            config.cases = cases;
        }
        config
    }

    // why: the lines up to the first message name the folder and time, and no real log lacks them
    fn some_lines() -> impl Strategy<Value = (HarnessKind, Vec<usize>)> {
        select(&LINE_LOGS[..]).prop_flat_map(|harness| {
            let lines = sample(harness, Path::new("/api"), Path::new("/other"));
            let says_hi = |line: &Value| line.to_string().contains("\"hi\"");
            let first = lines.iter().position(says_hi).unwrap();
            let later: Vec<usize> = (first + 1..lines.len()).collect();
            let kept = subsequence(later.clone(), 0..=later.len())
                .prop_map(move |later| (0..=first).chain(later).collect());
            (Just(harness), kept)
        })
    }

    proptest! {
        #![proptest_config(config(96))]

        #[test]
        fn any_lines_read_in_any_pieces_save_what_one_read_saves(
            (harness, kept) in some_lines(),
            cuts in vec(any::<Index>(), 0..9),
            forget in any::<bool>(),
            piece_lines in 3u64..9,
            piece_bytes in 900u64..4000,
        ) {
            let home = tempdir().unwrap();
            let (api, other) = (repo(home.path(), "api"), repo(home.path(), "other"));
            let all = sample(harness, &api, &other);
            let lines: Vec<Value> = kept.iter().map(|n| all[*n].clone()).collect();
            let log = bytes_of(&lines);
            LIMITS_HERE.set(LIMITS);
            let whole = read_in_pieces(harness, &log, &[], false);

            let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut.index(log.len())).collect();
            cuts.sort_unstable();
            LIMITS_HERE.set(Limits { piece_bytes, piece_lines, ..LIMITS });
            let pieces = read_in_pieces(harness, &log, &cuts, forget);
            prop_assert_eq!(pieces, whole, "cuts {:?}", cuts);
        }
    }

    #[test]
    fn genuine_logs_read_in_pieces_save_what_one_read_saves() {
        let claude: &[u8] = include_bytes!("../testdata/claude-code.jsonl");
        let codex: &[u8] = include_bytes!("../testdata/codex-0.179.0.jsonl");
        let pi: &[u8] = include_bytes!("../testdata/pi-1.3.0.jsonl");
        for (harness, log, id, start, events, tokens) in [
            (
                HarnessKind::ClaudeCode,
                claude,
                "a59ccd3d-d579-4cb6-a321-e67db51ad736",
                "2026-12-22T07:42:16.214Z",
                27,
                8,
            ),
            (
                HarnessKind::Codex,
                codex,
                "01a29cb3-7afa-7820-a14d-ab90c42133bf",
                "2026-12-22T07:42:18.105Z",
                14,
                8,
            ),
            (
                HarnessKind::Pi,
                pi,
                "01a29e58-bd0d-7726-b183-9e58d53c53ca",
                "2026-12-22T15:22:25.422Z",
                11,
                60,
            ),
        ] {
            let whole = read_in_pieces(harness, log, &[], false);
            assert_eq!(whole.sessions.len(), 1, "{harness:?}");
            let ses = whole.sessions.values().next().unwrap();
            assert_eq!(ses.external_session_id, id);
            assert_eq!(ses.started_at, start.parse::<DateTime<Utc>>().unwrap());
            assert!(ses.cwd_hash.is_some() && ses.primary_model.is_some());
            assert_eq!(whole.events.len(), events, "{harness:?}");
            let output = |e: &EventRecord| e.usage.as_ref().map_or(0, |u| u.output_tokens);
            assert_eq!(whole.events.iter().map(output).sum::<i64>(), tokens);
            let said = |kind| {
                let found = whole.events.iter().find(|e| e.event_kind == kind);
                found.unwrap().text_body.clone()
            };
            assert_eq!(
                said(EventKind::UserMsg),
                "Probe question: platypus-turnstile"
            );

            let ends = log.iter().enumerate().filter(|(_, b)| **b == b'\n');
            for end in ends.map(|(i, _)| i + 1).filter(|end| *end < log.len()) {
                for cut in [end, end + 9] {
                    let pieces = read_in_pieces(harness, log, &[cut], false);
                    assert_eq!(pieces, whole, "{harness:?} cut at {cut}");
                }
            }
        }
    }

    #[test]
    fn a_session_keeps_its_start_and_repo_and_no_event_is_dated_by_the_import() {
        let home = tempdir().unwrap();
        let (api, other) = (repo(home.path(), "api"), repo(home.path(), "other"));
        for harness in LINE_LOGS {
            let mut log = Log::new(harness);
            log.append(&bytes_of(&sample(harness, &api, &other)));
            let out = log.read();
            let ses = &out.sessions[0];
            let first = out.events.iter().map(|e| e.occurred_at).min().unwrap();
            let last = out.events.iter().map(|e| e.occurred_at).max().unwrap();
            assert_eq!(ses.started_at, first, "{harness:?}");
            assert!(
                (last - first).num_seconds() < 10,
                "{harness:?}: {first} to {last}"
            );
            let names_folder = !matches!(harness, HarnessKind::Copilot | HarnessKind::Antigravity);
            assert_eq!(
                ses.repo_slug.as_deref(),
                API.filter(|_| names_folder),
                "{harness:?}"
            );
        }
    }

    #[test]
    fn a_later_read_with_no_folder_still_names_the_repo() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        for harness in [
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::Pi,
            HarnessKind::Goose,
        ] {
            let lines = sample(harness, &api, &api);
            let mut log = Log::new(harness);
            log.append(&bytes_of(&lines[..3]));
            assert_eq!(
                log.read().sessions[0].repo_slug.as_deref(),
                API,
                "{harness:?}"
            );
            log.append(&bytes_of(&lines[lines.len() - 1..]));
            assert_eq!(
                log.read().sessions[0].repo_slug.as_deref(),
                API,
                "{harness:?}"
            );
        }
    }

    #[test]
    fn nothing_is_saved_before_the_first_message() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        let lines = sample(HarnessKind::ClaudeCode, &api, &api);
        let mut log = Log::new(HarnessKind::ClaudeCode);
        log.append(&bytes_of(&lines[..2]));
        let out = log.read();
        assert!(out.sessions.is_empty() && out.next_checkpoint.is_none());

        log.append(&bytes_of(&lines[2..3]));
        let out = log.read();
        assert_eq!(out.events.len(), 3);
        assert_eq!(out.sessions[0].repo_slug.as_deref(), API);
    }

    #[test]
    fn a_checkpoint_does_not_hold_titles_or_branches() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        for (harness, private) in [
            (HarnessKind::Goose, "fix it"),
            (HarnessKind::ClaudeCode, "\"main\""),
        ] {
            let mut log = Log::new(harness);
            log.append(&bytes_of(&sample(harness, &api, &api)[..4]));
            log.read();
            assert!(
                !log.cp.unwrap().snapshot_hash.contains(private),
                "{harness:?}"
            );
        }
    }

    #[test]
    fn a_pi_message_with_a_reply_and_two_tool_calls_keeps_all_three() {
        let mut log = Log::new(HarnessKind::Pi);
        let call = |id, path| json!({"type": "toolCall", "id": id, "name": "write", "arguments": {"path": path}});
        let assistant = json!({"role": "assistant", "model": "pi-x", "usage": {"input": 5, "output": 7}, "content": [
            {"type": "thinking", "thinking": "hm"}, {"type": "text", "text": "Let me"}, {"type": "text", "text": "look"},
            call("c1", "a.rs"), call("c2", "b.rs"),
        ]});
        let result = json!({"role": "toolResult", "toolCallId": "c1", "toolName": "write", "content": [{"type": "text", "text": "ok"}]});
        let entry = |id: &str, parent: &str, message: &Value| json!({"type": "message", "id": id, "parentId": parent, "timestamp": at(1), "message": message});
        log.append(&bytes_of(&[
            json!({"type": "session", "id": "p1", "timestamp": at(0), "cwd": "/w"}),
            entry("m1", "", &assistant),
            entry("m2", "m1", &result),
        ]));
        let events = log.read().events;
        let seen: Vec<_> = events[1..]
            .iter()
            .map(|e| {
                let call = e.tool_call.as_ref().and_then(|c| c.call_id.as_deref());
                (e.event_kind, e.text_body.as_str(), call)
            })
            .collect();
        assert_eq!(
            seen,
            [
                (EventKind::Thinking, "hm", None),
                (EventKind::AssistantMsg, "Let me\nlook", None),
                (EventKind::ToolCall, r#"write({"path":"a.rs"})"#, Some("c1")),
                (EventKind::ToolCall, r#"write({"path":"b.rs"})"#, Some("c2")),
                (EventKind::ToolResult, "ok", Some("c1")),
            ]
        );
        assert!(events.is_sorted_by(|a, b| a.seq_num < b.seq_num));
        assert_eq!(events[3].files_touched[0].path_rel, "a.rs");
        assert_eq!(
            events[5].parent_event_uid.as_ref(),
            Some(&events[1].event_uid)
        );
        assert_eq!(events.iter().filter_map(|e| e.usage.as_ref()).count(), 1);
        let ids: std::collections::HashSet<_> = events.iter().map(|e| &e.event_uid).collect();
        assert_eq!(ids.len(), events.len());
    }

    #[test]
    fn a_failed_or_stopped_pi_turn_keeps_its_text_and_says_why() {
        let log = include_bytes!("../testdata/pi-1.10.0-failed.jsonl");
        let whole = read_in_pieces(HarnessKind::Pi, log, &[], false);
        let seen: Vec<_> = whole
            .events
            .iter()
            .filter(|e| !e.text_body.starts_with("pi:"))
            .map(|e| (e.event_kind, e.text_body.as_str()))
            .collect();
        let refused = concat!(
            r#"400: {"message":"mock: prompt is too long: 250000 tokens > 200000 maximum","#,
            r#""type":"mock_error","code":null}"#
        );
        let cut = "Stream ended without finish_reason";
        assert_eq!(
            seen,
            [
                (EventKind::UserMsg, "FAIL400 please"),
                (EventKind::Error, refused),
                (EventKind::UserMsg, "CUT please"),
                (EventKind::AssistantMsg, "Half a reply, then"),
                (EventKind::Error, cut),
                (EventKind::AssistantMsg, "Half a reply, then"),
                (EventKind::Error, cut),
                (EventKind::UserMsg, "HANG please"),
                (EventKind::AssistantMsg, "Half a reply before the stop"),
                (EventKind::Meta, "Request was aborted"),
                (EventKind::UserMsg, "SLOWTOOL please"),
                (EventKind::AssistantMsg, "Let me run it."),
                (
                    EventKind::ToolCall,
                    r#"bash({"command":"echo started; sleep 20"})"#
                ),
                (EventKind::Error, "started\n\n\nCommand aborted"),
                (EventKind::Meta, "This operation was aborted"),
                (EventKind::UserMsg, "Plain question"),
                (EventKind::AssistantMsg, "Canned reply: wombat-semaphore."),
            ]
        );
        let ids: HashSet<_> = whole.events.iter().map(|e| &e.event_uid).collect();
        assert_eq!(ids.len(), whole.events.len());
        for end in (0..log.len()).filter(|i| log[*i] == b'\n') {
            let pieces = read_in_pieces(HarnessKind::Pi, log, &[end + 1], false);
            assert_eq!(pieces, whole, "cut after byte {end}");
        }
    }

    #[test]
    fn a_pi_turn_that_failed_without_a_reason_still_shows_that_it_failed() {
        let mut log = Log::new(HarnessKind::Pi);
        let failed = json!({"role": "assistant", "content": [], "stopReason": "error", "usage": {"input": 5}});
        log.append(&bytes_of(&[
            json!({"type": "session", "id": "p1", "timestamp": at(0), "cwd": "/w"}),
            json!({"type": "message", "id": "m1", "timestamp": at(1), "message": failed}),
        ]));
        let events = log.read().events;
        assert_eq!(events.len(), 2);
        assert_eq!(
            (events[1].event_kind, events[1].text_body.as_str()),
            (EventKind::Error, "error")
        );
        assert_eq!(events[1].usage.as_ref().unwrap().input_tokens, 5);
    }

    #[test]
    fn pi_links_a_fork_to_the_session_its_file_name_gives() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        let mut log = Log::new(HarnessKind::Pi);
        log.append(&bytes_of(&sample(HarnessKind::Pi, &api, &api)));
        let ses = log.read().sessions.remove(0);
        assert_eq!(ses.external_session_id, "p1");
        let parent = tapekeep_schema::derive_session_uid("t", HarnessKind::Pi, "p0");
        assert_eq!(ses.parent_session_uid, Some(parent));
    }

    #[test]
    fn a_traceignore_added_during_a_session_holds_back_what_follows() {
        let home = tempdir().unwrap();
        for harness in [
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::Pi,
            HarnessKind::Goose,
        ] {
            let api = repo(home.path(), &format!("api-{harness:?}"));
            let lines = sample(harness, &api, &api);
            let last = lines.len() - 1;
            let mut log = Log::new(harness);
            log.append(&bytes_of(&lines[..last]));
            log.read();
            fs::write(api.join(".traceignore"), "*\n").unwrap();
            log.append(&bytes_of(&lines[last..]));
            let mut out = log.read();
            assert_eq!(out.events.len(), 1, "{harness:?}");
            out.hold_back(&log.src, None);
            assert!(out.events.is_empty(), "{harness:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_was_closed_and_has_no_repo_no_longer_holds_the_chat_back() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let home = tempdir().unwrap();
        if fs::metadata(home.path()).unwrap().uid() == 0 {
            return;
        }
        let closed = home.path().join("closed");
        fs::create_dir(&closed).unwrap();
        let open_to = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode));
        let call = |n: u32, dir: &Path| {
            let args = json!({"cmd": "ls", "workdir": dir}).to_string();
            json!({"type": "response_item", "timestamp": at(n), "payload":
                {"type": "function_call", "name": "exec_command", "call_id": format!("c{n}"), "arguments": args}})
        };
        let mut log = Log::new(HarnessKind::Codex);
        log.append(&bytes_of(&[
            json!({"type": "session_meta", "timestamp": at(0), "payload": {"id": "s", "cwd": home.path()}}),
            call(1, home.path()),
        ]));
        log.read();
        open_to(0o000).unwrap();
        log.append(&bytes_of(&[call(2, &closed)]));
        assert_eq!(log.read().events.len(), 1);
        log.append(&bytes_of(&[call(3, home.path())]));
        let before = log.cp.clone();
        let mut out = log.read();
        let closed_chats = out.held_chats();
        assert_eq!((closed_chats.len(), &closed_chats[0].path), (1, &closed));
        assert!(HeldChat::all_still_wait(&closed_chats));
        out.hold_back(&log.src, None);
        assert!(out.events.is_empty());

        log.cp = before;
        open_to(0o755).unwrap();
        assert!(!HeldChat::all_still_wait(&closed_chats));
        let mut out = log.read();
        assert!(out.held_chats().is_empty());
        out.hold_back(&log.src, None);
        assert_eq!(out.events.len(), 1);
    }

    #[test]
    fn a_pi_fork_names_its_parent_and_does_not_count_the_copied_tokens_again() {
        let parent = include_bytes!("../testdata/pi-1.3.0.jsonl");
        let fork = include_bytes!("../testdata/pi-1.3.0-fork.jsonl");
        let [parent, fork] =
            [&parent[..], &fork[..]].map(|log| read_in_pieces(HarnessKind::Pi, log, &[], false));
        let forked_from = fork.sessions.values().next().unwrap();
        assert_eq!(
            forked_from.parent_session_uid.as_ref(),
            parent.sessions.keys().next()
        );
        let keys = |a: &Archive| -> HashSet<String> {
            let usage = a.events.iter().filter_map(|e| e.usage.as_ref());
            usage.map(|u| u.dedup_key.clone()).collect()
        };
        assert_eq!((keys(&parent).len(), keys(&fork).len()), (3, 4));
        assert_eq!(keys(&fork).difference(&keys(&parent)).count(), 1);

        let kinds: Vec<_> = parent.events.iter().map(|e| e.event_kind).collect();
        assert_eq!(kinds[..4], [EventKind::Meta; 4]);
        assert!(!kinds[4..].contains(&EventKind::Meta));
    }

    #[test]
    fn a_claude_code_fork_does_not_count_the_copied_tokens_again() {
        let keys = |session: &str, replies: &[u8], request: &str| -> HashSet<String> {
            let lines: Vec<Value> = replies
                .iter()
                .map(|n| {
                    json!({
                        "type": "assistant", "uuid": format!("u{n}"), "sessionId": session,
                        "timestamp": format!("2026-12-22T20:06:0{n}Z"), request: format!("r{n}"),
                        "message": {"id": format!("msg_{n}"), "role": "assistant", "content": "ok",
                            "usage": {"input_tokens": 10, "output_tokens": 2}},
                    })
                })
                .collect();
            let read = read_in_pieces(HarnessKind::ClaudeCode, &bytes_of(&lines), &[], false);
            let usage = read.events.into_iter().filter_map(|e| e.usage);
            usage.map(|u| u.dedup_key).collect()
        };
        for request in ["requestId", "requestRef"] {
            let first = keys("first", &[1, 2, 4], request);
            let fork = keys("fork", &[1, 2, 3], request);
            assert_eq!((first.len(), fork.len()), (3, 3), "{request}");
            assert_eq!(fork.difference(&first).count(), 1, "{request}");
        }
        // why: without a request id, two chats can have the same message id by chance
        let other = [
            keys("first", &[1, 2], "none"),
            keys("other", &[1, 2], "none"),
        ];
        assert!(other[0].is_disjoint(&other[1]));
    }

    #[test]
    fn a_session_that_starts_outside_a_repo_stays_private_when_it_enters_one() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        let log = bytes_of(&sample(HarnessKind::ClaudeCode, home.path(), &api));
        let whole = read_in_pieces(HarnessKind::ClaudeCode, &log, &[], false);
        let ses = whole.sessions.values().next().unwrap();
        assert_eq!(ses.repo_slug.as_deref(), API);
        assert_eq!(ses.visibility, Some(Visibility::Private));
        for cut in 1..log.len() {
            let pieces = read_in_pieces(HarnessKind::ClaudeCode, &log, &[cut], false);
            assert_eq!(pieces, whole, "cut at {cut}");
        }

        let log = bytes_of(&sample(HarnessKind::ClaudeCode, &api, home.path()));
        let inside = read_in_pieces(HarnessKind::ClaudeCode, &log, &[], false);
        assert_eq!(inside.sessions.values().next().unwrap().visibility, None);
    }

    fn codex_events(items: &[Value]) -> Vec<EventRecord> {
        let mut log = Log::new(HarnessKind::Codex);
        let start = json!({"timestamp": at(0), "type": "session_meta", "payload": {"id": "t1"}});
        let lines = items.iter().zip(1..).map(|(item, sec)| {
            let (top, payload) = (&item[0], &item[1]);
            json!({"timestamp": at(sec), "type": top, "payload": payload})
        });
        let lines: Vec<_> = [start].into_iter().chain(lines).collect();
        log.append(&bytes_of(&lines));
        log.read().events.split_off(1)
    }

    fn codex_says(role: &str, texts: &[&str], labels: &[&str]) -> Value {
        let content: Vec<_> = texts
            .iter()
            .map(|t| json!({"type": "input_text", "text": t}))
            .collect();
        let mut item = json!({"type": "message", "role": role, "content": content});
        if !labels.is_empty() {
            item["internal_chat_message_metadata_passthrough"] =
                json!({"content_item_kinds": labels});
        }
        json!(["response_item", item])
    }

    #[test]
    fn codex_messages_are_plain_text_and_its_own_setup_is_not_the_user() {
        let env = "<environment_context>\n  <cwd>/x</cwd>\n</environment_context>";
        let events = codex_events(&[
            codex_says(
                "developer",
                &["<skills_instructions>"],
                &["host_skills.instructions"],
            ),
            codex_says("user", &[env], &["environments.environment_context"]),
            codex_says("user", &[env, "fix it"], &[]),
            codex_says("user", &["<environment_context> is a tag"], &["user.text"]),
            codex_says("assistant", &["done", "really"], &["unknown", "unknown"]),
        ]);
        let got: Vec<_> = events
            .iter()
            .map(|e| (e.event_kind, e.text_body.as_str()))
            .collect();
        assert_eq!(got[0].0, EventKind::Meta);
        assert_eq!(got[1], (EventKind::Meta, env));
        assert_eq!(got[2], (EventKind::UserMsg, "fix it"));
        assert_eq!(
            got[3],
            (EventKind::UserMsg, "<environment_context> is a tag")
        );
        assert_eq!(got[4], (EventKind::AssistantMsg, "done\nreally"));
    }

    #[test]
    fn a_codex_message_logged_twice_in_a_row_is_saved_once() {
        let event = |kind: &str, text: &str| json!(["event_msg", {"type": kind, "message": text}]);
        let events = codex_events(&[
            event("user_message", "yes"),
            codex_says("user", &["yes"], &[]),
            codex_says("assistant", &["ok"], &[]),
            event("agent_message", "ok"),
            codex_says("user", &["yes"], &[]),
            codex_says("user", &["yes"], &[]),
            event("agent_message", "only here"),
        ]);
        let kinds: Vec<_> = events.iter().map(|e| e.event_kind).collect();
        use EventKind::{AssistantMsg, Meta, UserMsg};
        assert_eq!(
            kinds,
            [
                UserMsg,
                Meta,
                AssistantMsg,
                Meta,
                UserMsg,
                UserMsg,
                AssistantMsg
            ]
        );
    }

    #[test]
    fn a_long_codex_output_in_json_that_failed_is_an_error() {
        let long = "line of a test run\n".repeat(400);
        let told = |code: i32, output: &str| {
            let metadata = json!({"exit_code": code, "duration_seconds": 1.5});
            json!({"output": output, "metadata": metadata}).to_string()
        };
        let line = |output: String| json!(["response_item", {"type": "function_call_output", "call_id": "c1", "output": output}]);
        let events = codex_events(&[
            line(told(101, &long)),
            line(told(0, &long)),
            line(told(0, &told(101, "boom"))),
            line(format!(
                "Exit code: 0\nWall time: 1 seconds\nOutput:\n{}",
                told(101, "boom")
            )),
        ]);
        let failed: Vec<_> = events
            .iter()
            .map(|e| e.tool_call.as_ref().map(|t| (t.status, t.exit_code)))
            .collect();
        let error = Some((ToolStatus::Error, Some(101)));
        assert_eq!(failed, [error, None, None, None]);
    }

    #[test]
    fn codex_custom_tools_and_failures_are_recorded() {
        let patch =
            "*** Begin Patch\n*** Update File: src/a.rs\n@@\n*** Add File: b.md\n*** End Patch";
        let output = |kind: &str, id: &str, out: Value| json!(["response_item", {"type": kind, "call_id": id, "output": out}]);
        let events = codex_events(&[
            json!(["response_item", {"type": "custom_tool_call", "name": "apply_patch", "call_id": "c1", "input": patch}]),
            output(
                "custom_tool_call_output",
                "c1",
                json!([{"type": "input_text", "text": "{\"exit_code\": 0}"}]),
            ),
            json!(["response_item", {"type": "custom_tool_call", "name": "exec", "call_id": "c2", "input": "ls"}]),
            output(
                "custom_tool_call_output",
                "c2",
                json!([
                {"type": "input_text", "text": "Script completed"},
                {"type": "input_text", "text": "{\"exit_code\":101,\"output\":\"boom\"}"}]),
            ),
            output(
                "function_call_output",
                "c3",
                json!("Process exited with code 0\nlog says exit status: 1"),
            ),
            json!(["response_item", {"type": "web_search_call", "action": {"query": "tapes"}}]),
        ]);
        let calls: Vec<_> = events
            .iter()
            .map(|e| {
                let call = e.tool_call.as_ref();
                call.map(|t| (t.tool_name.as_str(), t.call_id.as_deref(), t.exit_code))
            })
            .collect();
        assert_eq!(
            calls,
            [
                Some(("apply_patch", Some("c1"), None)),
                None,
                Some(("exec", Some("c2"), None)),
                Some(("function_call_output", Some("c2"), Some(101))),
                None,
                Some(("web_search", None, None)),
            ]
        );
        let files: Vec<_> = events[0]
            .files_touched
            .iter()
            .map(|f| f.path_rel.as_str())
            .collect();
        assert_eq!(files, ["b.md", "src/a.rs"]);
        assert!(events[3].text_body.starts_with("Script completed\n"));
    }

    #[test]
    fn codex_cached_tokens_are_not_counted_as_new_input() {
        let total = |input: i64, cached: i64| {
            let total =
                json!({"input_tokens": input, "cached_input_tokens": cached, "output_tokens": 5});
            json!(["event_msg", {"type": "token_count", "info": {"total_token_usage": total}}])
        };
        let events = codex_events(&[total(1000, 0), total(3000, 1800), total(3000, 1800)]);
        let usage = events.iter().filter_map(|e| e.usage.as_ref());
        let got: Vec<_> = usage
            .map(|u| (u.input_tokens, u.cache_read_tokens))
            .collect();
        assert_eq!(got, [(1000, 0), (200, 1800)]);
    }

    #[test]
    fn small_pieces_save_what_one_large_piece_saves() {
        let home = tempdir().unwrap();
        let (api, other) = (repo(home.path(), "api"), repo(home.path(), "other"));
        for_each_harness(|harness| {
            let log = bytes_of(&sample(harness, &api, &other));
            LIMITS_HERE.set(LIMITS);
            let whole = read_in_pieces(harness, &log, &[], false);
            let all = u64::MAX;
            for (piece_bytes, piece_lines) in [(all, 3), (all, 4), (900, all)] {
                LIMITS_HERE.set(Limits {
                    piece_bytes,
                    piece_lines,
                    ..LIMITS
                });
                for forget in [false, true] {
                    for cut in 1..log.len() {
                        let pieces = read_in_pieces(harness, &log, &[cut], forget);
                        assert_eq!(pieces, whole, "{harness:?} cut {cut}, {piece_lines} lines");
                    }
                }
            }
        });
    }

    #[test]
    fn a_line_over_the_limit_keeps_its_id_time_and_tokens_and_stops_nothing() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        let mut lines = sample(HarnessKind::ClaudeCode, &api, &api);
        lines[3]["message"]["content"][0]["text"] = json!("yo ".repeat(2_000_000));
        let log = bytes_of(&lines);
        let whole = read_in_pieces(HarnessKind::ClaudeCode, &log, &[], false);
        assert_eq!(whole.events.len(), lines.len());
        let long = &whole.events[3];
        assert_eq!(long.occurred_at, at(2).parse::<DateTime<Utc>>().unwrap());
        assert_eq!(long.usage.as_ref().unwrap().output_tokens, 3);
        assert_eq!(long.text_body, "[Tapekeep left out 6000000 bytes]");
        assert!(long.raw_verbatim_json.len() < 1000);
        let middle = log.len() / 2;
        for forget in [false, true] {
            let pieces = read_in_pieces(HarnessKind::ClaudeCode, &log, &[middle], forget);
            assert_eq!(pieces, whole);
        }
    }

    #[test]
    fn a_last_line_without_a_newline_is_saved_once() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        let mut lines = sample(HarnessKind::ClaudeCode, &api, &api);
        let next = lines.pop().unwrap();
        for long in [false, true] {
            if long {
                let last = lines.last_mut().unwrap();
                last["padding"] = json!("yo ".repeat(2_000_000));
            }
            let log = bytes_of(&lines);
            let (body, newline) = log.split_at(log.len() - 1);
            let mut src = Log::new(HarnessKind::ClaudeCode);

            src.append(&body[..body.len() - 1]);
            assert_eq!(src.read().events.len(), lines.len() - 1, "half a line");
            src.append(&body[body.len() - 1..]);
            assert_eq!(src.read().events.len(), 1, "complete");
            assert_eq!(src.read().events.len(), 0, "saved once");
            src.append(newline);
            src.append(&bytes_of(std::slice::from_ref(&next)));
            let out = src.read();
            assert_eq!(out.events.len(), 1, "only the new line");
            assert_eq!(
                src.cp.as_ref().unwrap().line_num,
                lines.len() as u64 + 1,
                "line numbers as in one read"
            );
        }
    }

    fn codex_line(top: &str, payload: Value) -> Value {
        let mut line = json!({"timestamp": at(1), "type": top});
        line["payload"] = payload;
        line
    }

    // why: the upload loop does the same, `more` tells it whether to pass over what was held back
    fn read_allowed(log: &mut Log, allowed: &[String]) -> Vec<String> {
        let mut kept = Vec::new();
        loop {
            let before = log.cp.clone();
            let mut out = log.read();
            let found = out.events.len();
            out.hold_back(&log.src, Some(allowed));
            let more = out.more;
            if found > 0 && out.events.is_empty() && !more {
                log.cp = before;
            }
            assert!(out.sessions.iter().all(|s| s.visibility.is_none()));
            kept.extend(out.events.into_iter().map(|e| e.raw_verbatim_json));
            if !more {
                return kept;
            }
        }
    }

    #[test]
    fn an_allowlist_ends_a_session_in_another_repo_and_passes_over_folders_in_none() {
        let home = tempdir().unwrap();
        let (api, other) = (repo(home.path(), "api"), repo(home.path(), "other"));
        let sub = api.join("src");
        fs::create_dir_all(&sub).unwrap();
        let claude = |n: u32, cwd: &Path| {
            json!({"type": "user", "uuid": n.to_string(), "sessionId": "s", "cwd": cwd,
                "timestamp": at(n), "message": {"role": "user", "content": "hi"}})
        };
        let says = || codex_line("response_item", codex_says("user", &["hi"], &[])[1].clone());
        let turn = |cwd: &Path| codex_line("turn_context", json!({"cwd": cwd}));
        let ran =
            |cwd: &Path| codex_line("event_msg", json!({"type": "exec_command_end", "cwd": cwd}));
        let item = |cwd: &Path| {
            let item = json!({"type": "CommandExecution", "cwd": cwd});
            codex_line("event_msg", json!({"type": "item_completed", "item": item}))
        };
        let calls = |cwd: &Path| {
            let arguments = json!({"cmd": "ls", "workdir": cwd}).to_string();
            let call =
                json!({"type": "function_call", "name": "exec_command", "arguments": arguments});
            codex_line("response_item", call)
        };
        let start = codex_line("session_meta", json!({"id": "t1", "cwd": api}));
        let tmp = Path::new("/tmp");
        let codex = |outside: Value| {
            vec![
                start.clone(),
                says(),
                turn(&sub),
                ran(tmp),
                outside,
                says(),
                turn(&api),
                says(),
            ]
        };
        let no_remote = home.path().join("local-only");
        fs::create_dir_all(no_remote.join(".git")).unwrap();
        let above = home.path();
        let walk = |folders: &[&Path]| {
            let lines = folders.iter().zip(1..);
            lines.map(|(f, n)| claude(n, f)).collect::<Vec<_>>()
        };
        let from_above = || {
            let start = codex_line("session_meta", json!({"id": "t1", "cwd": above}));
            vec![
                start,
                says(),
                turn(&api),
                says(),
                turn(above),
                says(),
                ran(&other),
                turn(&api),
            ]
        };
        let cases = [
            (
                HarnessKind::ClaudeCode,
                walk(&[&api, &sub, &other, &api]),
                vec![0, 1],
            ),
            (
                HarnessKind::ClaudeCode,
                walk(&[&api, &no_remote, &api]),
                vec![0],
            ),
            (HarnessKind::ClaudeCode, walk(&[&other, &api]), vec![]),
            (
                HarnessKind::ClaudeCode,
                walk(&[&api, tmp, tmp, &api]),
                vec![0, 3],
            ),
            (
                HarnessKind::ClaudeCode,
                walk(&[above, above, &api, above, &sub]),
                vec![2, 4],
            ),
            (
                HarnessKind::ClaudeCode,
                walk(&[above, &api, above, &other, &api]),
                vec![1],
            ),
            (HarnessKind::Codex, codex(turn(&other)), vec![0, 1, 2, 3]),
            (HarnessKind::Codex, codex(ran(&other)), vec![0, 1, 2, 3]),
            (HarnessKind::Codex, codex(item(&other)), vec![0, 1, 2, 3]),
            (HarnessKind::Codex, codex(calls(&other)), vec![0, 1, 2, 3]),
            (HarnessKind::Codex, from_above(), vec![2, 3]),
        ];
        let slugs = [
            "github.com/acme/api".to_string(),
            "github.com/acme/other".to_string(),
        ];
        let check = |n: usize, (harness, lines, keep): &(HarnessKind, Vec<Value>, Vec<usize>)| {
            let want: Vec<_> = keep.iter().map(|i| lines[*i].to_string()).collect();
            let log = bytes_of(lines);
            let ends = log.iter().zip(1..).filter(|(b, _)| **b == b'\n');
            for cut in ends.flat_map(|(_, end)| [end - 1, end, (end + 9).min(log.len())]) {
                let mut src = Log::new(*harness);
                src.append(&log[..cut]);
                let mut kept = read_allowed(&mut src, &slugs[..1]);
                src.append(&log[cut..]);
                kept.extend(read_allowed(&mut src, &slugs[..1]));
                kept.extend(read_allowed(&mut src, &slugs[..1]));
                assert_eq!(kept, want, "case {n} cut at {cut}");
                if n == 0 {
                    kept.extend(read_allowed(&mut src, &slugs));
                    assert_eq!(kept.len(), lines.len(), "allowed later, cut at {cut}");
                }
            }
        };
        std::thread::scope(|s| {
            for (n, case) in cases.iter().enumerate() {
                let check = &check;
                s.spawn(move || check(n, case));
            }
        });
    }

    #[test]
    fn a_removed_worktree_keeps_the_repo_it_had() {
        let home = tempdir().unwrap();
        let api = repo(home.path(), "api");
        let lines = sample(HarnessKind::ClaudeCode, &api, &api);
        let mut log = Log::new(HarnessKind::ClaudeCode);
        log.append(&bytes_of(&lines[..4]));
        log.read();
        fs::remove_dir_all(&api).unwrap();
        log.append(&bytes_of(&lines[4..]));
        let mut out = log.read();
        out.hold_back(&log.src, Some(&["github.com/acme/api".to_string()]));
        assert_eq!(out.events.len(), lines.len() - 4);
    }
}
