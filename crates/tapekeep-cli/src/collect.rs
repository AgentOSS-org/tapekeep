use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tapekeep_harnesses::{
    AdapterTier, DiscoveredSource, DiscoveryConfig, HarnessAdapter, HeldChat, PollOutput,
    adapter_for, discover_all,
    safe_fs::{NO_FOLDER, UNCLEAR_FOLDER, is_left_out_from_above, unreadable_rule_files},
};
use tapekeep_redact::{REDACTOR_VERSION, Redactor, TraceIgnore};
use tapekeep_schema::{
    BatchEnvelope, PROTOCOL_HEADER, PROTOCOL_VERSION, RedactionProof, SessionUpsert,
    WIRE_SCHEMA_VERSION,
};
use tapekeep_spool::{
    Answer, Collector, Limits, QueueStatus, Settled, SourceCheckpoint, SpoolError, Upload,
};

use crate::amp::{self, AmpServer, AmpStatus, Step};
use crate::background::Installed;
use crate::closed_logs::{ClosedLogs, describe_place};
use crate::first_run::{self, Facts};
use crate::heartbeat::Heartbeat;
use crate::joining::usual_archive;
use crate::older_chats::OlderChats;
use crate::onboarding::CliError;
use crate::own_server::proven_url;
use crate::quoting;
use crate::{Client, ClientConfig, HttpResponse, build_discovery_config};

const PIECES_PER_PASS: usize = 8;
const READ_BEFORE_UPLOAD: Duration = Duration::from_secs(2);
const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(4);
const MAX_REASON_CHARS: usize = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PollSourceError {
    pub source_id: String,
    pub harness: String,
    pub path: String,
    pub error: String,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct StoppedAt {
    pub repo: Option<String>,
    pub sessions: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub file: String,
    pub chats: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ClosedFolder {
    pub folder: String,
    pub chats: usize,
    pub to_open: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    #[serde(default)]
    pub folders: usize,
    #[serde(default)]
    pub files: usize,
}

impl ClosedFolder {
    pub fn is_place_of_logs(&self) -> bool {
        self.folders + self.files > 0
    }
}

// why: a rule that leaves a folder out can't be checked for a chat that doesn't say where it was
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WithoutFolder {
    pub no_folder: usize,
    pub new_folder_not_named: usize,
}

impl WithoutFolder {
    fn of(out: &PollOutput) -> Self {
        Self {
            no_folder: out.left_out_because(NO_FOLDER).len(),
            new_folder_not_named: out.left_out_because(UNCLEAR_FOLDER).len(),
        }
    }

    pub fn describe(self) -> Vec<String> {
        let chats = |n: usize| match n {
            1 => "1 chat".to_string(),
            n => format!("{n} chats"),
        };
        let are = |n: usize| if n == 1 { "is" } else { "are" };
        let their = |n: usize| if n == 1 { "its" } else { "their" };
        let mut lines = Vec::new();
        let n = self.no_folder;
        if n > 0 {
            lines.push(format!(
                "{} of Codex 0.21 or older {} left out: {} log names no folder, so .traceignore can't be checked",
                chats(n), are(n), their(n)
            ));
        }
        let n = self.new_folder_not_named;
        if n > 0 {
            lines.push(format!(
                "{} of Codex 0.30 or 0.31 {} left out from where {} continued in another repo: {} log doesn't name the new folder, so .traceignore can't be checked",
                chats(n), are(n), if n == 1 { "it was" } else { "they were" }, their(n)
            ));
        }
        lines
    }
}

#[derive(Debug, Default)]
pub(crate) struct Collected {
    pub logs: usize,
    pub events: usize,
    pub uploads: u64,
    pub waiting: usize,
    pub errors: Vec<PollSourceError>,
    pub closed: Vec<ClosedFolder>,
    pub without_folder: WithoutFolder,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Progress {
    pub done: usize,
    pub logs: usize,
    pub bytes_done: u64,
    pub bytes: u64,
}

struct Waiting {
    src: DiscoveredSource,
    pieces: usize,
}

// why: nobody should wait for a long history before the chat they have just started shows up
#[derive(Default)]
struct Pass {
    changed: VecDeque<Waiting>,
    waiting: VecDeque<Waiting>,
    seen: BTreeMap<String, Version>,
    look_again: Option<Instant>,
    owed_to_waiting: Duration,
    logs: BTreeSet<String>,
    finished: BTreeSet<String>,
    has_unfinished: bool,
    events: usize,
    errors: Vec<PollSourceError>,
    stopped: BTreeMap<String, Option<String>>,
    closed: BTreeMap<String, Vec<HeldChat>>,
    without_folder: BTreeMap<String, WithoutFolder>,
    still_written: BTreeMap<String, usize>,
    closed_logs: ClosedLogs,
    home: PathBuf,
    older_chats: OlderChats,
    moved: bool,
}

type Version = (Option<SystemTime>, u64);

impl Pass {
    // why: some logs are read whole each time, and the history would never arrive if they always went first
    fn is_a_changed_log_next(&self) -> bool {
        !self.changed.is_empty() && (self.owed_to_waiting.is_zero() || self.waiting.is_empty())
    }

    fn put_back(&mut self, has_changed: bool, log: Waiting) {
        if has_changed {
            self.changed.push_back(log);
        } else {
            self.waiting.push_front(log);
        }
    }

    fn count_time(&mut self, has_changed: bool, took: Duration) {
        self.owed_to_waiting = if has_changed {
            self.owed_to_waiting + took
        } else {
            self.owed_to_waiting.saturating_sub(took)
        };
    }

    fn progress(&self, done: usize) -> Progress {
        let size = |(_, (_, bytes)): (&String, &Version)| *bytes;
        let is_done = |(id, _): &(&String, &Version)| self.finished.contains(*id);
        Progress {
            done,
            logs: self.seen.len(),
            bytes_done: match done {
                0 => 0,
                _ => self.seen.iter().filter(is_done).map(size).sum(),
            },
            bytes: self.seen.iter().map(size).sum(),
        }
    }

    fn line_up(&mut self, found: Vec<DiscoveredSource>) {
        let is_first_look = self.seen.is_empty();
        let mut new = Vec::new();
        for src in found {
            let version = version_of(&src);
            if self.seen.insert(src.source_id.clone(), version) != Some(version) {
                new.push((version, src));
            }
        }
        // why: somebody who just started wants to see today's sessions first, and a new chat is small
        if is_first_look {
            new.sort_by_key(|((modified, _), _)| Reverse(*modified));
        } else {
            new.sort_by_key(|(_, src)| src.size_bytes);
        }
        let ids: BTreeSet<_> = new.iter().map(|(_, src)| src.source_id.clone()).collect();
        for line in [&mut self.changed, &mut self.waiting] {
            line.retain(|w| !ids.contains(&w.src.source_id));
        }
        let new = new.into_iter().map(|(_, src)| Waiting {
            src,
            pieces: PIECES_PER_PASS,
        });
        if is_first_look {
            self.waiting = new.collect();
        } else {
            let older = std::mem::take(&mut self.changed);
            self.changed = new.chain(older).collect();
        }
    }
}

enum Paused {
    TimeToUpload,
    QueueFull,
    AllRead,
}

#[derive(Default)]
struct Piece {
    events: usize,
    more: bool,
    is_held_back: bool,
    waiting: usize,
    stopped_at: Option<Option<String>>,
    closed: Vec<HeldChat>,
    too_old: HashSet<String>,
    without_folder: WithoutFolder,
}

#[derive(Default, Serialize, Deserialize)]
struct ClosedInSource {
    chats: Vec<HeldChat>,
    saved: BTreeSet<String>,
    // why: only while a shared database is read again: what was not saved before that
    missing_before: Option<BTreeSet<String>>,
}

impl ClosedInSource {
    fn add(&mut self, found: Vec<HeldChat>) {
        for chat in found {
            let id = &chat.session_uid;
            if self
                .missing_before
                .as_ref()
                .is_some_and(|m| !m.contains(id))
            {
                self.saved.insert(id.clone());
            } else {
                self.saved.remove(id);
            }
            self.chats.retain(|c| c.session_uid != *id);
            self.chats.push(chat);
        }
    }

    fn missing(&self) -> Vec<HeldChat> {
        let chats = self.chats.iter();
        let missing = chats.filter(|c| !self.saved.contains(&c.session_uid));
        missing.cloned().collect()
    }
}

enum Stop {
    ThisLog(String),
    QueueFull,
    Everything(anyhow::Error),
}

impl From<SpoolError> for Stop {
    fn from(e: SpoolError) -> Self {
        match e {
            SpoolError::Full { .. } => Self::QueueFull,
            e if e.is_about_this_batch() => Self::ThisLog(e.to_string()),
            e => Self::Everything(e.into()),
        }
    }
}

pub(crate) struct Collecting<'a> {
    pub state_dir: &'a Path,
    pub redactor: &'a Redactor,
    pub ignore: &'a TraceIgnore,
    pub http: &'a Client,
    pub facts: Option<&'a Mutex<Facts>>,
}

// why: a Tapekeep that is just stopping keeps the lock for a moment, and it is no reason to refuse
pub(crate) const FLUSH_REQUEST: &str = "flush.req";
const FLUSH_POLL: Duration = Duration::from_millis(100);

pub(crate) async fn open_collector(state_dir: &Path, limits: Limits) -> Result<Option<Collector>> {
    let began = Instant::now();
    loop {
        if let Some(collector) = Collector::open(state_dir, limits)? {
            return Ok(Some(collector));
        }
        if began.elapsed() >= Duration::from_secs(1) {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Collecting<'_> {
    pub async fn start(&self, limits: Limits) -> Result<Option<Collector>> {
        let Some(mut collector) = open_collector(self.state_dir, limits).await? else {
            return Ok(None);
        };
        collector.renew_refused(self.redactor.ruleset_sha256(), |batch| {
            self.redactor.scrub_batch(batch, false).is_ok()
        })?;
        Ok(Some(collector))
    }

    pub async fn run(
        &self,
        cfg: &ClientConfig,
        collector: &mut Collector,
        amp: &mut AmpServer,
        mut say: impl FnMut(Progress),
    ) -> Result<Collected> {
        let mut total = Collected::default();
        let mut logs = BTreeSet::new();
        let mut finished = BTreeSet::new();
        address_waiting(cfg, self.state_dir, collector)?;
        let mut held: Vec<HeldChat>;
        let mut places: Vec<ClosedFolder>;
        let mut done = 0;
        loop {
            let mut pass = Pass {
                finished,
                ..Pass::default()
            };
            loop {
                self.look_for_logs(cfg, &mut pass);
                let found = pass.seen.len();
                let paused = self.read_for_a_while(cfg, collector, &mut pass)?;
                std::mem::take(&mut pass.older_chats).save(self.state_dir, cfg.send_from);
                if matches!(paused, Paused::TimeToUpload) {
                    say(pass.progress(done));
                }
                let uploaded = self.upload(cfg, collector).await?;
                total.uploads += uploaded;
                pass.moved |= uploaded > 0;
                match paused {
                    Paused::TimeToUpload => {}
                    Paused::QueueFull if uploaded > 0 => {}
                    Paused::QueueFull | Paused::AllRead => break,
                }
                done = pass.finished.len().min(found);
                say(pass.progress(done));
            }
            let waiting = pass.changed.len() + pass.waiting.len();
            let more = waiting > 0 || pass.has_unfinished;
            total.events += pass.events;
            total.errors = pass.errors;
            total.errors.extend(pass.closed_logs.errors());
            places = pass.closed_logs.by_command(self.state_dir, &pass.home);
            total.waiting = pass.still_written.values().sum();
            let mut stopped = BTreeMap::<_, usize>::new();
            for repo in pass.stopped.into_values() {
                *stopped.entry(repo).or_default() += 1;
            }
            let stopped = stopped.into_iter();
            let stopped = stopped.map(|(repo, sessions)| StoppedAt { repo, sessions });
            save_for_status(self.state_dir, STOPS_FILE, &stopped.collect::<Vec<_>>());
            held = pass.closed.into_values().flatten().collect();
            total.without_folder = WithoutFolder::default();
            for log in pass.without_folder.values() {
                total.without_folder.no_folder += log.no_folder;
                total.without_folder.new_folder_not_named += log.new_folder_not_named;
            }
            logs.extend(pass.logs);
            if !(more && pass.moved) {
                break;
            }
            finished = pass.finished;
        }
        let is_watching = amp.is_watching;
        amp.stop_in_time();
        let get = self.get_amp_chats(cfg, collector, amp, &mut total);
        if is_watching {
            get.await?;
        } else {
            tokio::select! {
                biased;
                () = amp::told_to_stop() => amp.stop_now().await,
                got = get => got?,
            }
        }
        total.logs += logs.len();
        let unreadable = unreadable_rule_files().into_iter();
        total
            .errors
            .extend(unreadable.map(|(path, error)| PollSourceError {
                source_id: format!("traceignore:{}", path.display()),
                harness: "rules".to_string(),
                path: path.display().to_string(),
                error: format!("so nothing in this folder is saved: {error}"),
                occurred_at: Utc::now().to_rfc3339(),
            }));
        held.extend(amp.closed.values().flatten().cloned());
        let is_ruled_out = |c: &HeldChat| c.is_ruled_out;
        let (left_out, closed): (Vec<_>, Vec<_>) = held.into_iter().partition(is_ruled_out);
        places.extend(count_by_folder(self.state_dir, &closed));
        total.closed = places;
        save_for_status(self.state_dir, CLOSED_FILE, &total.closed);
        save_for_status(self.state_dir, LEFT_OUT_FILE, &count_by_rules(&left_out));
        save_for_status(self.state_dir, ERRORS_FILE, &total.errors);
        save_for_status(self.state_dir, WITHOUT_FOLDER_FILE, &[total.without_folder]);
        Ok(total)
    }

    async fn upload(&self, cfg: &ClientConfig, collector: &mut Collector) -> Result<u64> {
        match (cfg.server_url.as_deref(), cfg.token.as_deref()) {
            (Some(url), Some(token)) => {
                upload_waiting(self.http, url, token, &server_id(cfg), collector).await
            }
            _ => Ok(0),
        }
    }

    async fn get_amp_chats(
        &self,
        cfg: &ClientConfig,
        collector: &mut Collector,
        amp: &mut AmpServer,
        total: &mut Collected,
    ) -> Result<()> {
        if !amp.begin_round(cfg) {
            return Ok(());
        }
        let imported = collector.imported_session_ids()?;
        let allowed = (!cfg.capture_all_repos).then_some(cfg.allowed_repos.as_slice());
        loop {
            let chat = match amp.step(cfg).await {
                Step::Done => break,
                Step::Listed(mut chats) => {
                    let mut wanted = Vec::new();
                    chats.retain(|chat| !amp.is_left_out(chat) && !imported.contains(&chat.id));
                    for chat in chats {
                        let place = amp::usual_path(&chat.id);
                        let own_id = amp::source_id(&chat.id);
                        let list_id = position_of_choice(&own_id, allowed, cfg.send_from);
                        let of_list = list_id.map(|id| collector.position(&id)).transpose()?;
                        let position = match of_list.flatten() {
                            Some(position) => Some(position),
                            None => collector.position(&own_id)?,
                        };
                        if !place.is_some_and(|p| self.ignore.is_ignored(&p.to_string_lossy()))
                            && !amp::has_all_of(position.as_ref(), chat.updated)
                        {
                            wanted.push(chat);
                        }
                    }
                    amp.get(wanted);
                    continue;
                }
                Step::Fetched(chat) => chat,
            };
            let mut events = 0;
            let mut older_chats = OlderChats::default();
            loop {
                match self.read_piece(cfg, collector, &chat.source, &chat.reader) {
                    Ok(piece) => {
                        older_chats.add(chat.source.harness, piece.too_old);
                        events += piece.events;
                        if !piece.more {
                            total.waiting += piece.waiting;
                            amp.saved(&chat, piece.is_held_back, piece.closed);
                            break;
                        }
                    }
                    Err(Stop::ThisLog(error)) => {
                        amp.could_not_save(chat.id(), &error);
                        break;
                    }
                    Err(Stop::QueueFull) => {
                        amp.queue_is_full(&chat);
                        save_for_status(self.state_dir, amp::STATUS_FILE, &[amp.status_now()]);
                        return Ok(());
                    }
                    Err(Stop::Everything(e)) => return Err(e),
                }
            }
            older_chats.save(self.state_dir, cfg.send_from);
            total.events += events;
            total.logs += usize::from(events > 0);
            total.uploads += self.upload(cfg, collector).await?;
        }
        save_for_status(self.state_dir, amp::STATUS_FILE, &[amp.status_now()]);
        Ok(())
    }

    pub async fn keep_watching(
        &self,
        cfg: &mut ClientConfig,
        limits: Limits,
        every: Duration,
        start: (Option<Collector>, AmpServer),
        refresh: impl FnMut(&mut ClientConfig) -> bool,
    ) -> std::result::Result<(), CliError> {
        let heartbeat = Heartbeat::start(self.http);
        self.watch_until_told(cfg, limits, every, start, &heartbeat, refresh)
            .await?;
        heartbeat.stop().await;
        Ok(())
    }

    async fn watch_until_told(
        &self,
        cfg: &mut ClientConfig,
        limits: Limits,
        every: Duration,
        (mut collector, mut amp): (Option<Collector>, AmpServer),
        heartbeat: &Heartbeat,
        mut refresh: impl FnMut(&mut ClientConfig) -> bool,
    ) -> std::result::Result<(), CliError> {
        let installed = Installed::now();
        amp.is_watching = true;
        amp.stop_in_time();
        let mut shutdown = std::pin::pin!(amp::told_to_stop());
        let mut said = String::new();
        loop {
            if !refresh(cfg) {
                return Ok(());
            }
            let flush_req = self.state_dir.join(FLUSH_REQUEST);
            let flush_seen = fs::read_to_string(&flush_req).ok();
            let round = async {
                if collector.is_none() {
                    collector = self.start(limits).await?;
                }
                match &mut collector {
                    Some(collector) => {
                        heartbeat.collects(cfg);
                        self.run(cfg, collector, &mut amp, |_| ()).await.map(|_| ())
                    }
                    None => anyhow::bail!(
                        "another Tapekeep is already collecting; this one takes over when it stops"
                    ),
                }
            };
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                done = round => {
                    if let Some(token) = flush_seen
                        && fs::read_to_string(&flush_req).ok().as_deref() == Some(token.as_str())
                    {
                        let _ = fs::remove_file(&flush_req);
                    }
                    let now = done.err().map(|e| e.to_string()).unwrap_or_default();
                    if !now.is_empty() && now != said {
                        first_run::say(&format!("tapekeep: {now}"));
                    }
                    said = now;
                }
            }
            installed.check(cfg).await?;
            let wake_at = Instant::now() + every;
            loop {
                if flush_req.exists() {
                    break;
                }
                let Some(left) = wake_at.checked_duration_since(Instant::now()) else {
                    break;
                };
                tokio::select! {
                    biased;
                    () = &mut shutdown => return Ok(()),
                    () = tokio::time::sleep(left.min(FLUSH_POLL)) => {}
                }
            }
        }
    }

    fn look_for_logs(&self, cfg: &ClientConfig, pass: &mut Pass) {
        let began = Instant::now();
        // why: with a log that never stops changing, an import would have no end
        let is_over = pass.waiting.is_empty();
        if pass.look_again.is_some_and(|at| is_over || began < at) {
            return;
        }
        let places = build_discovery_config(
            &cfg.workspace_roots,
            &[],
            &cfg.harness_dirs,
            &BTreeMap::new(),
        );
        let found = discover_all(&places);
        pass.closed_logs.look_for_places(&found, self.ignore);
        pass.home = places.home_dir;
        let mut sources = found.sources;
        sources.retain(|src| {
            src.tier != AdapterTier::Tier3UnsupportedPassive
                && !self.ignore.is_ignored(&src.path.to_string_lossy())
        });
        pass.line_up(sources);
        // why: looking through very many logs takes long itself, and may cost a twentieth of the time
        let pause = LOOK_AGAIN_AFTER.max(began.elapsed() * 20);
        pass.look_again = Some(Instant::now() + pause);
    }

    // why: a long history takes minutes to read, and the archive would stay empty until the end
    fn read_for_a_while(
        &self,
        cfg: &ClientConfig,
        collector: &mut Collector,
        pass: &mut Pass,
    ) -> Result<Paused> {
        let imported = collector.imported_session_ids()?;
        let began = Instant::now();
        loop {
            if began.elapsed() >= READ_BEFORE_UPLOAD {
                return Ok(Paused::TimeToUpload);
            }
            let has_changed = pass.is_a_changed_log_next();
            let line = if has_changed {
                &mut pass.changed
            } else {
                &mut pass.waiting
            };
            let Some(mut next) = line.pop_front() else {
                return Ok(Paused::AllRead);
            };
            let src = &next.src;
            // why: telemetry of this session is stored already, so its log would store it twice
            let is_stored = imported.iter().any(|id| src.is_log_of(id));
            let adapter = adapter_for(src.harness).filter(|_| !is_stored);
            let Some(adapter) = adapter else {
                pass.finished.insert(next.src.source_id);
                continue;
            };
            let errors = pass.errors.len();
            pass.errors.retain(|e| e.source_id != src.source_id);
            let is_reported = pass.errors.len() < errors;
            pass.stopped.remove(&src.source_id);
            pass.closed.remove(&src.source_id);
            pass.without_folder.remove(&src.source_id);
            let reading = Instant::now();
            let read = self.read_piece(cfg, collector, src, adapter.as_ref());
            pass.count_time(has_changed, reading.elapsed());
            match read {
                Ok(piece) => {
                    pass.older_chats.add(src.harness, piece.too_old);
                    pass.events += piece.events;
                    pass.still_written
                        .insert(src.source_id.clone(), piece.waiting);
                    if piece.events > 0 {
                        pass.logs.insert(src.source_id.clone());
                    }
                    if !piece.closed.is_empty() {
                        pass.closed.insert(src.source_id.clone(), piece.closed);
                    }
                    if piece.without_folder != WithoutFolder::default() {
                        pass.without_folder
                            .insert(src.source_id.clone(), piece.without_folder);
                    }
                    if let Some(repo) = piece.stopped_at {
                        pass.stopped.insert(src.source_id.clone(), repo);
                    }
                    if !piece.more {
                        pass.finished.insert(next.src.source_id);
                        continue;
                    }
                    pass.moved = true;
                    next.pieces -= 1;
                    if next.pieces == 0 {
                        pass.has_unfinished = true;
                    } else {
                        pass.put_back(has_changed, next);
                    }
                }
                Err(Stop::ThisLog(_)) if pass.closed_logs.add_files_of(src) => {
                    pass.finished.insert(next.src.source_id);
                }
                Err(Stop::ThisLog(error)) => {
                    if !is_reported {
                        first_run::say_once(&format!(
                            "tapekeep: could not read all of {} ({}): {error}",
                            src.path.display(),
                            src.harness.as_str(),
                        ));
                    }
                    pass.errors.push(PollSourceError {
                        source_id: src.source_id.clone(),
                        harness: src.harness.as_str().to_string(),
                        path: src.path.display().to_string(),
                        error,
                        occurred_at: Utc::now().to_rfc3339(),
                    });
                    pass.finished.insert(next.src.source_id);
                }
                Err(Stop::QueueFull) => {
                    pass.put_back(has_changed, next);
                    return Ok(Paused::QueueFull);
                }
                Err(Stop::Everything(e)) => return Err(e),
            }
        }
    }

    fn read_piece(
        &self,
        cfg: &ClientConfig,
        collector: &mut Collector,
        src: &DiscoveredSource,
        adapter: &dyn HarnessAdapter,
    ) -> Result<Piece, Stop> {
        let allowed = (!cfg.capture_all_repos).then_some(cfg.allowed_repos.as_slice());
        let own_id = src.source_id.clone();
        let list_id = position_of_choice(&src.source_id, allowed, cfg.send_from);
        let mut position_id = list_id.clone().unwrap_or_else(|| own_id.clone());
        let mut before = collector.position(&position_id)?;
        if before.is_none() {
            position_id = own_id;
            before = collector.position(&position_id)?;
        }
        // why: the usual position stays in front of a chat in a closed folder, so that it can still arrive
        let closed_id = format!("{}#closed", list_id.as_deref().unwrap_or(&src.source_id));
        let known = collector.position(&closed_chats_id(&closed_id))?;
        let mut closed: ClosedInSource = known
            .and_then(|cp| serde_json::from_str(&cp.snapshot_hash).ok())
            .unwrap_or_default();
        let poll = |from: Option<&SourceCheckpoint>| {
            adapter
                .poll_incremental(&cfg.namespace, src, from)
                .map_err(|e| Stop::ThisLog(e.to_string()))
        };
        if !closed.chats.is_empty() {
            let past_them = collector.position(&closed_id)?;
            if past_them.is_some() && HeldChat::all_still_wait(&closed.chats) {
                position_id.clone_from(&closed_id);
                before = past_them;
            } else {
                let mut missing = closed.missing_before.take().unwrap_or_default();
                missing.extend(closed.missing().into_iter().map(|c| c.session_uid));
                let is_known = past_them.is_some();
                let mut from = past_them;
                while from.is_some() {
                    let unread = poll(from.as_ref())?;
                    let chats = unread.held_chats().into_iter();
                    missing.extend(chats.map(|c| c.session_uid));
                    let next = unread.next_checkpoint.filter(|_| unread.more);
                    from = next.filter(|cp| Some(cp) != from.as_ref());
                }
                closed = ClosedInSource {
                    missing_before: is_known.then_some(missing),
                    ..ClosedInSource::default()
                };
                save_closed_chats(collector, src, &closed_id, &closed)?;
            }
        }
        let mut out = poll(before.as_ref())?;
        let mut after = out
            .next_checkpoint
            .take()
            .filter(|cp| Some(cp) != before.as_ref());
        if out.more && after.is_none() {
            return Err(Stop::ThisLog(
                "the reader got stuck at the same place".into(),
            ));
        }

        let found = out.events.len();
        let found_events = found > 0;
        if found_events && before.is_some() && !src.is_shared_database() && out.has_unknown_repo() {
            let from_start = poll(None)?;
            out.fill_unknown_repos(&from_start);
        }
        let border = allowed.and_then(|a| out.left_allowed_repos_for(a).cloned());
        let without_folder = WithoutFolder::of(&out);
        let newly_closed = out.held_chats();
        let is_at_closed_folder = !found_events && out.has_been_where_it_is_held();
        out.hold_back(src, allowed);
        let (more, waiting) = (out.more, out.waiting);
        let is_all_held_back = found_events && out.events.is_empty() && !more;
        if (is_all_held_back || is_at_closed_folder) && !src.is_shared_database() {
            closed.add(newly_closed);
            return Ok(Piece {
                is_held_back: true,
                stopped_at: border,
                closed: closed.missing(),
                without_folder,
                ..Piece::default()
            });
        }
        if !newly_closed.is_empty() {
            closed.add(newly_closed);
            save_closed_chats(collector, src, &closed_id, &closed)?;
            position_id.clone_from(&closed_id);
        }
        let is_read_again = !more && closed.missing_before.take().is_some();
        if after.is_none() && !found_events {
            if is_read_again {
                save_closed_chats(collector, src, &closed_id, &closed)?;
            }
            return Ok(Piece {
                more,
                waiting,
                closed: closed.missing(),
                ..Piece::default()
            });
        }
        let is_later_part = before.is_some() && !src.is_shared_database();
        let too_old = leave_out_older(&mut out, cfg.send_from, is_later_part, || poll(None))?;
        let events = out.events.len();
        // why: what the list or border leaves out now has to arrive when the user allows it later
        if let Some(id) = list_id.filter(|_| events < found && position_id != closed_id) {
            position_id = id;
        }
        if let Some(cp) = after.as_mut() {
            cp.source_id = position_id;
        }
        let batch = self.scrubbed(cfg, src, out)?;
        collector.save(
            batch,
            &src.path.to_string_lossy(),
            &server_id(cfg),
            after.as_ref(),
        )?;
        if is_read_again {
            save_closed_chats(collector, src, &closed_id, &closed)?;
        }
        Ok(Piece {
            events,
            too_old,
            more,
            waiting,
            closed: closed.missing(),
            ..Piece::default()
        })
    }

    fn scrubbed(
        &self,
        cfg: &ClientConfig,
        src: &DiscoveredSource,
        out: PollOutput,
    ) -> Result<Option<BatchEnvelope>, Stop> {
        if out.events.is_empty() && out.sessions.is_empty() {
            return Ok(None);
        }
        let mut batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: cfg.client_id.clone(),
            host_label: cfg.host_label.clone(),
            redaction_proof: RedactionProof {
                checked: false,
                redactor_version: REDACTOR_VERSION.to_string(),
                ruleset_sha256: self.redactor.ruleset_sha256().to_string(),
                counts: BTreeMap::new(),
            },
            sessions: out.sessions,
            events: out.events,
        };
        let before = self.facts.map(|_| first_run::marks_before(&batch));
        self.redactor
            .scrub_batch(&mut batch, false)
            .map_err(|e| Stop::ThisLog(e.to_string()))?;
        if let (Some(facts), Some(before)) = (self.facts, before) {
            let mut facts = facts.lock().unwrap_or_else(|e| e.into_inner());
            facts.add(src, &before, &batch);
        }
        Ok(Some(batch))
    }
}

pub(crate) fn readable_logs(cfg: &ClientConfig, ignore: &TraceIgnore) -> Vec<DiscoveredSource> {
    let places = build_discovery_config(
        &cfg.workspace_roots,
        &[],
        &cfg.harness_dirs,
        &BTreeMap::new(),
    );
    logs_to_read(&places, ignore)
}

pub(crate) fn logs_to_read(
    places: &DiscoveryConfig,
    ignore: &TraceIgnore,
) -> Vec<DiscoveredSource> {
    let mut sources = discover_all(places).sources;
    sources.retain(|src| {
        src.tier != AdapterTier::Tier3UnsupportedPassive
            && !ignore.is_ignored(&src.path.to_string_lossy())
    });
    sources
}

fn version_of(src: &DiscoveredSource) -> Version {
    let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
    let mut newest = modified(&src.path);
    if src.is_shared_database() {
        let mut log = src.path.clone().into_os_string();
        log.push("-wal");
        newest = newest.max(modified(Path::new(&log)));
    }
    (newest, src.size_bytes)
}

// why: the local archive stays the same archive when its port changes
pub(crate) fn server_id(cfg: &ClientConfig) -> String {
    match &cfg.local_archive {
        Some(db) => db.display().to_string(),
        None => cfg.server_url.clone().unwrap_or_default(),
    }
}

pub(crate) fn leave_out_older<E>(
    out: &mut PollOutput,
    border: Option<DateTime<Utc>>,
    is_later_part: bool,
    from_start: impl FnOnce() -> Result<PollOutput, E>,
) -> Result<HashSet<String>, E> {
    let Some(border) = border else {
        return Ok(HashSet::new());
    };
    let mut old_chats = out.began_before(border);
    // why: a later part of a log does not say when the chat began
    if is_later_part && out.says_something_about_whole_chats() {
        old_chats.extend(from_start()?.began_before(border));
    }
    Ok(out.leave_out_older(border, &old_chats))
}

// why: a position without a list or border says that everything before it is saved
pub(crate) fn position_of_choice(
    source_id: &str,
    allowed: Option<&[String]>,
    border: Option<DateTime<Utc>>,
) -> Option<String> {
    let mut parts = allowed.map(<[String]>::to_vec).unwrap_or_default();
    parts.sort();
    parts.extend(border.map(|at| format!("from {}", at.to_rfc3339())));
    if allowed.is_none() && border.is_none() {
        return None;
    }
    let hash = tapekeep_schema::blake3_hex(parts.join("\n").as_bytes());
    Some(format!("{source_id}#{}", &hash[..16]))
}

fn closed_chats_id(closed_id: &str) -> String {
    format!("{closed_id}:chats")
}

fn save_closed_chats(
    collector: &mut Collector,
    src: &DiscoveredSource,
    closed_id: &str,
    closed: &ClosedInSource,
) -> Result<(), SpoolError> {
    let list = SourceCheckpoint {
        source_id: closed_chats_id(closed_id),
        harness: src.harness.as_str().into(),
        path: src.path.display().to_string(),
        snapshot_hash: serde_json::to_string(closed).unwrap_or_default(),
        ..SourceCheckpoint::default()
    };
    collector.save(None, &src.path.to_string_lossy(), "", Some(&list))
}

fn count_by_rules(held: &[HeldChat]) -> Vec<LeftOut> {
    let files = chats_by_path(held).into_iter();
    let mut counted: Vec<_> = files
        .map(|(file, chats)| LeftOut {
            file: file.display().to_string(),
            chats: chats.len(),
        })
        .collect();
    counted.sort_by_key(|f| Reverse(f.chats));
    counted
}

// why: people count a chat and the helpers it started as one
fn chats_by_path(held: &[HeldChat]) -> BTreeMap<&Path, BTreeSet<&str>> {
    let all: BTreeSet<_> = held.iter().map(|c| &c.session_uid).collect();
    let mut chats = BTreeMap::<_, BTreeSet<_>>::new();
    for chat in held {
        if chat.helper_of.as_ref().is_none_or(|p| !all.contains(p)) {
            let of_path = chats.entry(chat.path.as_path()).or_default();
            of_path.insert(chat.session_uid.as_str());
        }
    }
    chats
}

fn count_by_folder(state_dir: &Path, closed: &[HeldChat]) -> Vec<ClosedFolder> {
    let mut counted: Vec<_> = chats_by_path(closed)
        .into_iter()
        .filter(|(folder, _)| !is_left_out_from_above(folder))
        .map(|(folder, chats)| (folder.display().to_string(), chats))
        .map(|(folder, chats)| ClosedFolder {
            to_open: command_to_open(&folder, state_dir),
            folder,
            chats: chats.len(),
            ..ClosedFolder::default()
        })
        .collect();
    counted.sort_by_key(|f| Reverse(f.chats));
    counted
}

pub(crate) fn address_waiting(
    cfg: &ClientConfig,
    state_dir: &Path,
    collector: &mut Collector,
) -> Result<()> {
    let server = server_id(cfg);
    if server.is_empty() {
        return Ok(());
    }
    let is_own = cfg.local_archive.is_some() || cfg.is_unnamed_local_archive();
    if is_own || (cfg.capture_all_repos && cfg.send_from.is_none()) {
        collector.claim_rows_without_server(&server)?;
        return Ok(());
    }
    let own = cfg.older_archive.clone();
    let own = own.unwrap_or_else(|| usual_archive(state_dir));
    collector
        .share_out_rows_without_server(&server, &own.to_string_lossy(), |chat| may_go(cfg, chat))?;
    Ok(())
}

// why: a border is set when the server is chosen, so what waited before that is older
pub(crate) fn may_go(cfg: &ClientConfig, chat: &SessionUpsert) -> bool {
    let is_allowed = |repo: &String| cfg.allowed_repos.contains(repo);
    let is_allowed = cfg.capture_all_repos || chat.repo_slug.as_ref().is_some_and(is_allowed);
    is_allowed && cfg.send_from.is_none()
}

pub(crate) async fn upload_waiting(
    http: &Client,
    base_url: &str,
    token: &str,
    server: &str,
    collector: &mut Collector,
) -> Result<u64> {
    // why: the id of the local archive's server is the path of its file
    let archive = (!server.starts_with("http")).then(|| Path::new(server));
    let mut accepted = 0;
    while let Some(mut upload) = collector.next_upload(server, Utc::now().timestamp_millis())? {
        let answer = match proven_url(http, base_url, archive).await {
            Ok(url) => {
                let endpoint = format!("{url}/v1/ingest/batches");
                send(http, &endpoint, token, &mut upload).await
            }
            Err(not_ours) => Answer::NoConnection(not_ours.what),
        };
        accepted += u64::from(matches!(answer, Answer::Accepted));
        if let Answer::TokenRejected(reason) = &answer {
            first_run::say(&format!("tapekeep: uploads are paused: {reason}"));
        }
        let settled = collector.settle(&upload, answer, Utc::now().timestamp_millis())?;
        if settled == Settled::StopRound {
            break;
        }
    }
    Ok(accepted)
}

async fn send(http: &Client, endpoint: &str, token: &str, upload: &mut Upload) -> Answer {
    let sent = http
        .post(endpoint)
        .bearer_auth(token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .header("Content-Type", "application/vnd.tapekeep.batch.v1+json")
        .header("Content-Encoding", "zstd")
        .header("Idempotency-Key", &upload.batch_key)
        .header("X-Tapekeep-Client-Version", env!("CARGO_PKG_VERSION"))
        .header("X-Tapekeep-Redactor-Version", REDACTOR_VERSION)
        .body(std::mem::take(&mut upload.payload))
        .send()
        .await;
    match sent {
        Ok(resp) => read_answer(resp).await,
        Err(e) if e.is_connect() => Answer::NoConnection("the server cannot be reached".into()),
        Err(e) => Answer::TryLater {
            reason: if e.is_timeout() {
                "the server took too long to answer".into()
            } else {
                e.to_string()
            },
            after: None,
        },
    }
}

async fn read_answer(resp: HttpResponse) -> Answer {
    let status = resp.status();
    if status.is_success() {
        return Answer::Accepted;
    }
    let after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs);
    let body = resp.text().await.unwrap_or_default();
    let reason = format!("HTTP {}: {}", status.as_u16(), error_message(&body));
    match status.as_u16() {
        401 => Answer::TokenRejected(format!(
            "the server does not accept the upload token ({reason}). Get a new one from your admin and run `tapekeep login --token <new-token>`"
        )),
        403 => Answer::NotAllowed(reason),
        // why: the server already has other content under this key, so sending it again never works
        409 | 413 | 422 => Answer::Refused(reason),
        _ => Answer::TryLater { reason, after },
    }
}

fn error_message(body: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let error = &parsed["error"];
    error["message"]
        .as_str()
        .or(error.as_str())
        .unwrap_or(body.trim())
        .chars()
        .take(MAX_REASON_CHARS)
        .collect()
}

fn entries(n: u64) -> String {
    format!("{n} {}", if n == 1 { "entry" } else { "entries" })
}

pub(crate) fn still_being_written(count: usize) -> Option<String> {
    let messages = if count == 1 { "message" } else { "messages" };
    (count > 0)
        .then(|| format!("{count} active {messages} still being written (will sync automatically)"))
}

pub(crate) fn missing_from_archive(
    queue: &QueueStatus,
    unread_files: usize,
    closed: &[ClosedFolder],
    now_ms: i64,
) -> Vec<String> {
    let mut lines = describe_closed(closed);
    // why: each of these is a poll error too, and is named above already
    let named: usize = closed.iter().map(|c| c.folders + c.files).sum();
    let unread_files = unread_files.saturating_sub(named);
    if unread_files > 0 {
        let files = if unread_files == 1 { "file" } else { "files" };
        lines.push(format!(
            "NOT complete: {unread_files} {files} could not be read, see the poll errors in `tapekeep status`"
        ));
    }
    if queue.all_archived() {
        let all = if unread_files > 0 || !closed.is_empty() {
            "everything else"
        } else {
            "everything"
        };
        lines.push(format!("{all} read so far is in the archive"));
    }
    if queue.waiting_uploads > 0 {
        let mut line = format!("{} still to upload", entries(queue.waiting_events));
        if let Some(reason) = &queue.waiting_reason {
            line.push_str(&format!(": {reason}"));
            let wait = (queue.next_try_ms.unwrap_or(0) - now_ms).max(0) / 1000;
            line.push_str(&format!("; next try in {wait} s"));
        }
        lines.push(line);
    }
    if queue.refused_events > 0 {
        lines.push(format!(
            "{} not in the archive, because the server refused them (kept here, tried again every day and after an update):",
            entries(queue.refused_events)
        ));
        for r in queue.refused.iter().take(5) {
            lines.push(format!(
                "  - {}: {}: {}",
                r.path,
                entries(r.events),
                r.reason
            ));
        }
    }
    for other in &queue.for_other_servers {
        let how = if other.server.starts_with("http") {
            "connect to it again to send them".to_string()
        } else {
            let up = ["tapekeep", "up", "--leave-team", "--db", &other.server];
            let up = quoting::command(&up);
            format!("to send them, run `{up}`. To go back to a team, connect to it again")
        };
        lines.push(format!(
            "{} kept for {}, and sent only there: {how}",
            entries(other.events),
            other.server
        ));
    }
    if queue.shortened_events > 0 {
        lines.push(format!(
            "{} saved without their full text, because they were too large",
            entries(queue.shortened_events)
        ));
    }
    if queue.dropped_events > 0 {
        lines.push(format!(
            "{} deleted before upload, because the queue was full and `--overflow drop-oldest` is on",
            entries(queue.dropped_events)
        ));
    }
    lines
}

pub(crate) fn printable(path: &str) -> String {
    let shown = path.chars().map(|c| if c.is_control() { '?' } else { c });
    shown.collect()
}

fn describe_closed(closed: &[ClosedFolder]) -> Vec<String> {
    let mut lines = Vec::new();
    for closed in closed.iter().take(5) {
        let ClosedFolder {
            folder,
            chats,
            to_open,
            ..
        } = closed;
        let shown = printable(folder);
        if closed.is_place_of_logs() {
            lines.extend(describe_place(closed, &shown));
            continue;
        }
        let (are, them, stay) = if *chats == 1 {
            ("chat is", "it", "this chat stays")
        } else {
            ("chats are", "them", "these chats stay")
        };
        let reason = if Path::new(folder).ends_with(".traceignore") {
            "so it can't see which chats that file leaves out".to_string()
        } else {
            format!("so it can't see whether a .traceignore in there leaves {them} out")
        };
        lines.push(format!(
            "NOT complete: {chats} {are} not saved. Tapekeep may not open {shown}, {reason}"
        ));
        lines.push(match to_open {
            Some(command) => format!("  to save {them}: {command}"),
            None => format!("  your user can't open it, so {stay} out until it can"),
        });
    }
    if closed.len() > 5 {
        lines.push(format!(
            "and chats in {} more: `tapekeep status --json` lists all",
            closed.len() - 5
        ));
    }
    if !closed.is_empty() {
        let is_one = closed.iter().map(|f| f.chats).sum::<usize>() == 1
            && !closed.iter().any(ClosedFolder::is_place_of_logs);
        let them = if is_one { "it" } else { "them" };
        lines.push(format!(
            "  after that, the next run or the watcher saves {them} by itself"
        ));
    }
    lines
}

#[cfg(unix)]
fn command_to_open(folder: &str, own_dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(folder).ok()?;
    let needed = if meta.is_dir() { 0o500 } else { 0o400 };
    let would_help = meta.uid() == fs::metadata(own_dir).ok()?.uid()
        && !meta.is_symlink()
        && meta.mode() & needed != needed
        && !folder.chars().any(|c| c.is_control() || c == '\'');
    let rights = if meta.is_dir() { "rx" } else { "r" };
    would_help.then(|| format!("chmod u+{rights} '{folder}'"))
}

#[cfg(not(unix))]
fn command_to_open(_folder: &str, _own_dir: &Path) -> Option<String> {
    None
}

const CLOSED_FILE: &str = "closed-folders.json";
const ERRORS_FILE: &str = "last-poll-errors.json";
const STOPS_FILE: &str = "allowlist-stops.json";
const WITHOUT_FOLDER_FILE: &str = "chats-without-folder.json";
const LEFT_OUT_FILE: &str = "traceignore-left-out.json";

pub(crate) fn save_for_status<T: Serialize>(state_dir: &Path, file: &str, items: &[T]) {
    let path = state_dir.join(file);
    let Ok(raw) = serde_json::to_string_pretty(items) else {
        return;
    };
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut out) = options.open(&path) else {
        return;
    };
    // why: mode() only sets permissions on creation, so tighten an existing regular file too
    #[cfg(unix)]
    if out.metadata().is_ok_and(|m| m.is_file()) {
        use std::os::unix::fs::PermissionsExt;
        let _ = out.set_permissions(fs::Permissions::from_mode(0o600));
    }
    let _ = std::io::Write::write_all(&mut out, raw.as_bytes());
}

pub(crate) fn load_for_status<T: serde::de::DeserializeOwned>(
    state_dir: &Path,
    file: &str,
) -> Vec<T> {
    fs::read_to_string(state_dir.join(file))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn load_last_poll_errors(state_dir: &Path) -> Vec<PollSourceError> {
    load_for_status(state_dir, ERRORS_FILE)
}

pub(crate) fn load_left_out(state_dir: &Path) -> Vec<LeftOut> {
    load_for_status(state_dir, LEFT_OUT_FILE)
}

pub(crate) fn load_without_folder(state_dir: &Path) -> WithoutFolder {
    let mut saved = load_for_status(state_dir, WITHOUT_FOLDER_FILE);
    saved.pop().unwrap_or_default()
}

pub(crate) fn load_closed_folders(state_dir: &Path) -> Vec<ClosedFolder> {
    load_for_status(state_dir, CLOSED_FILE)
}

pub(crate) fn load_amp_status(state_dir: &Path) -> Option<AmpStatus> {
    load_for_status(state_dir, amp::STATUS_FILE).pop()
}

pub(crate) fn load_allowlist_stops(state_dir: &Path, cfg: &ClientConfig) -> Vec<StoppedAt> {
    let mut stops: Vec<StoppedAt> = load_for_status(state_dir, STOPS_FILE);
    let is_allowed = |r: &Option<String>| r.as_ref().is_some_and(|r| cfg.allowed_repos.contains(r));
    stops.retain(|s| !cfg.capture_all_repos && !is_allowed(&s.repo));
    stops
}

// why: a repo's name comes from its Git config, and people paste these commands
pub(crate) fn is_plain_repo(repo: &str) -> bool {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "._-/~:@+".contains(c);
    !repo.starts_with('-') && repo.chars().all(is_plain)
}

pub(crate) fn describe_stops(stops: &[StoppedAt], allowed: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    for stop in stops {
        let sessions = match stop.sessions {
            1 => "1 session is".to_string(),
            n => format!("{n} sessions are"),
        };
        let Some(repo) = &stop.repo else {
            lines.push(format!(
                "{sessions} saved only up to where a repo without a remote was entered; only `tapekeep init --all-repos` saves the rest"
            ));
            continue;
        };
        lines.push(format!(
            "{sessions} saved only up to where {} was entered, which is not on your allowlist",
            repo.escape_debug()
        ));
        if is_plain_repo(repo) && allowed.iter().all(|r| is_plain_repo(r)) {
            let all = allowed.iter().chain([repo]);
            let args: Vec<_> = all.map(|r| format!(" --allow-repo {r}")).collect();
            lines.push(format!(
                "  to save the rest: tapekeep init{}",
                args.concat()
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use tapekeep_schema::HarnessKind;

    use super::*;

    #[test]
    fn a_chat_that_starts_or_grows_during_an_import_is_read_before_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let log = |name: &str, minutes_ago: u64, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            let time = SystemTime::now() - Duration::from_secs(minutes_ago * 60);
            let file = fs::File::options().append(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            DiscoveredSource {
                source_id: name.into(),
                harness: HarnessKind::ClaudeCode,
                tier: AdapterTier::Tier1Verified,
                size_bytes: text.len() as u64,
                path,
                note: String::new(),
                repo_slug: None,
            }
        };
        let names = |line: &VecDeque<Waiting>| -> Vec<String> {
            line.iter().map(|w| w.src.source_id.clone()).collect()
        };
        let second = Duration::from_secs(1);
        let old: Vec<_> = (1..6)
            .map(|n| log(&format!("old{n}"), n * 60, "x"))
            .collect();
        let mut pass = Pass::default();
        pass.line_up(old.clone());
        assert_eq!(
            names(&pass.waiting),
            ["old1", "old2", "old3", "old4", "old5"]
        );
        assert!(pass.changed.is_empty());

        pass.waiting.pop_front();
        let mut now = old;
        now[0] = log("old1", 1, "xyz");
        now[3] = log("old4", 2, "xy");
        now.push(log("new", 3, "x"));
        pass.line_up(now.clone());
        assert_eq!(names(&pass.changed), ["new", "old4", "old1"]);
        assert_eq!(names(&pass.waiting), ["old2", "old3", "old5"]);

        pass.changed.pop_front();
        pass.line_up(now);
        assert_eq!(names(&pass.changed), ["old4", "old1"]);
        assert_eq!(names(&pass.waiting), ["old2", "old3", "old5"]);

        assert!(pass.is_a_changed_log_next());
        pass.count_time(true, second * 5);
        assert!(!pass.is_a_changed_log_next());
        pass.count_time(false, second * 4);
        assert!(!pass.is_a_changed_log_next());
        pass.count_time(false, second * 4);
        assert!(pass.is_a_changed_log_next());
        pass.count_time(true, second);
        pass.waiting.clear();
        assert!(pass.is_a_changed_log_next());
    }

    #[test]
    fn chats_in_closed_folders_are_counted_with_their_helpers_and_the_rest_is_named() {
        let chat = |path: &str, id: &str, helper_of: Option<&str>| HeldChat {
            path: path.into(),
            session_uid: id.into(),
            helper_of: helper_of.map(str::to_string),
            is_ruled_out: false,
            folder: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let closed = [
            chat("/gone/a", "1", None),
            chat("/gone/b\n", "2", None),
            chat("/gone/b\n", "3", Some("2")),
            chat("/gone/b\n", "4", None),
            chat("/gone/b\n", "2", None),
            chat("/gone/.traceignore", "5", Some("elsewhere")),
        ];
        let counted = count_by_folder(dir.path(), &closed);
        let chats: Vec<_> = counted.iter().map(|f| f.chats).collect();
        assert_eq!(chats, [2, 1, 1]);
        let said = missing_from_archive(&QueueStatus::default(), 0, &counted, 0);
        assert_eq!(
            said[0],
            "NOT complete: 2 chats are not saved. Tapekeep may not open /gone/b?, so it can't see whether a .traceignore in there leaves them out"
        );
        assert_eq!(
            said[1],
            "  your user can't open it, so these chats stay out until it can"
        );
        assert!(said[2].contains("1 chat is not saved. Tapekeep may not open /gone/.traceignore"));
        assert_eq!(
            said.last().unwrap(),
            "everything else read so far is in the archive"
        );
        let one = describe_closed(&[ClosedFolder {
            folder: "/gone/a".into(),
            chats: 1,
            ..ClosedFolder::default()
        }]);
        assert!(one[0].ends_with("whether a .traceignore in there leaves it out"));
        assert!(one[1].ends_with("so this chat stays out until it can"));
        assert!(one[2].ends_with("the watcher saves it by itself"));
        let nothing = missing_from_archive(&QueueStatus::default(), 0, &[], 0);
        assert_eq!(nothing, ["everything read so far is in the archive"]);
    }

    #[test]
    fn chats_without_a_folder_are_counted_with_their_own_reason() {
        let some = WithoutFolder {
            no_folder: 12,
            new_folder_not_named: 1,
        };
        assert_eq!(
            some.describe(),
            [
                "12 chats of Codex 0.21 or older are left out: their log names no folder, so .traceignore can't be checked",
                "1 chat of Codex 0.30 or 0.31 is left out from where it was continued in another repo: its log doesn't name the new folder, so .traceignore can't be checked",
            ]
        );
        assert!(WithoutFolder::default().describe().is_empty());
    }

    #[test]
    fn a_repo_name_that_could_run_something_gets_no_command_to_paste() {
        let stop = |repo: Option<&str>| StoppedAt {
            repo: repo.map(str::to_string),
            sessions: 2,
        };
        let allowed = ["github.com/acme/api".to_string()];
        let said = |repo| describe_stops(&[stop(repo)], &allowed);
        assert_eq!(
            said(Some("github.com/acme/web"))[1].trim(),
            "to save the rest: tapekeep init --allow-repo github.com/acme/api --allow-repo github.com/acme/web"
        );
        for repo in ["x/$(id)", "x/y;id", "x y", "--all-repos", "x/\u{1b}[2J"] {
            let lines = said(Some(repo));
            assert_eq!(lines.len(), 1, "{repo:?}");
            assert!(!lines[0].contains('\u{1b}'));
        }
        assert!(said(None)[0].contains("without a remote"));
    }
}
