use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tapekeep_harnesses::safe_fs::{MAX_SAFE_FILE_BYTES, is_left_out_from_above};
use tapekeep_harnesses::{
    AdapterTier, DiscoveredSource, DiscoveryConfig, HarnessAdapter, HarnessError, HeldChat,
    PollOutput, adapter_for, without_terminal_codes,
};
use tapekeep_schema::HarnessKind;
use tapekeep_spool::SourceCheckpoint;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

use crate::ClientConfig;
use crate::otlp_rx::locked;

pub(crate) const ANSWER_WITHIN: Duration = Duration::from_secs(60);
pub(crate) const NOT_ANSWERED: &str =
    "chats are not saved, because Amp keeps them on its own server. To get them: tapekeep amp on";
pub(crate) const ON_ITS_SERVER: &str = "Amp keeps its chats on its own server, so they are not in this list. `tapekeep up` gets them, once you have said yes.";
pub(crate) const STATUS_FILE: &str = "amp-chats.json";
const PREFIX: &str = "amp-chats-";

const LIST_EVERY: Duration = Duration::from_secs(300);
const CALL_LIMIT: Duration = Duration::from_secs(60);
const ROUND_LIMIT: Duration = Duration::from_secs(20);
const QUIET: Duration = Duration::from_secs(600);
const GIVEN_UP: Duration = Duration::from_secs(24 * 3600);
const PAGE: usize = 100;
const MAX_SAID: u64 = 8 * 1024;
const TIME_TO_STOP: Duration = Duration::from_secs(3);
const FAILURES_IN_A_ROW: usize = 2;
const MOST_CHATS: usize = 20_000;
const REMOVED: &str = "[removed]";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AmpStatus {
    pub looked_at: Option<DateTime<Utc>>,
    pub chats: usize,
    pub still_to_get: usize,
    pub is_whole_list: bool,
    pub not_allowed: usize,
    pub from_elsewhere: usize,
    pub in_closed_folder: usize,
    pub problem: Option<String>,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Listed {
    pub id: String,
    pub updated: DateTime<Utc>,
}

pub(crate) struct Fetched {
    pub source: DiscoveredSource,
    pub reader: ThreadReader,
    updated: DateTime<Utc>,
    id: String,
    _file: Temporary,
}

impl Fetched {
    pub fn id(&self) -> &str {
        &self.id
    }
}

struct Temporary(PathBuf);

impl Temporary {
    fn write(path: &Path, raw: &[u8], changed: DateTime<Utc>) -> io::Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let _ = fs::remove_file(path);
        let mut file = options.open(path)?;
        let temporary = Self(path.to_path_buf());
        file.write_all(raw)?;
        // why: the reader tells from the file's age whether a reply is still being written
        file.set_modified(SystemTime::from(changed))?;
        Ok(temporary)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) enum Step {
    Listed(Vec<Listed>),
    Fetched(Box<Fetched>),
    Done,
}

enum Trouble {
    ThisChat(String),
    Amp(String),
}

impl<E: Into<anyhow::Error>> From<E> for Trouble {
    fn from(e: E) -> Self {
        Self::Amp(e.into().to_string())
    }
}

pub(crate) struct AmpServer {
    data_dir: Option<PathBuf>,
    folder: PathBuf,
    config_dir: PathBuf,
    search: Vec<PathBuf>,
    call_limit: Duration,
    round_limit: Option<Duration>,
    round_ends: Option<Instant>,
    next_list: Option<Instant>,
    next_page: Option<usize>,
    listed: HashSet<String>,
    todo: VecDeque<Listed>,
    later: VecDeque<Listed>,
    held_back: HashMap<String, DateTime<Utc>>,
    pub closed: BTreeMap<String, Vec<HeldChat>>,
    from_elsewhere: HashMap<String, DateTime<Utc>>,
    failures: usize,
    allowed: Option<Vec<String>>,
    has_cleared: bool,
    has_stopper: bool,
    last_words: Option<tokio::task::JoinHandle<()>>,
    pub has_ended: Arc<Mutex<bool>>,
    pub is_watching: bool,
    pub status: AmpStatus,
}

impl AmpServer {
    pub fn new(state_dir: &Path, config_dir: &Path, all_at_once: bool) -> Self {
        let home = DiscoveryConfig::from_env();
        let failed = crate::load_amp_status(state_dir).map_or_else(Vec::new, |s| s.failed);
        Self {
            search: places(std::env::var_os("PATH"), &home.home_dir),
            data_dir: home.amp_data_dir,
            folder: state_dir.to_path_buf(),
            config_dir: config_dir.to_path_buf(),
            call_limit: CALL_LIMIT,
            round_limit: (!all_at_once).then_some(ROUND_LIMIT),
            round_ends: None,
            next_list: None,
            next_page: None,
            listed: HashSet::new(),
            todo: VecDeque::new(),
            later: VecDeque::new(),
            held_back: HashMap::new(),
            closed: BTreeMap::new(),
            from_elsewhere: HashMap::new(),
            failures: 0,
            allowed: None,
            has_cleared: false,
            has_stopper: false,
            last_words: None,
            has_ended: Arc::default(),
            is_watching: false,
            status: AmpStatus {
                failed,
                ..AmpStatus::default()
            },
        }
    }

    // why: a large chat is read in one go, and nothing else hears a signal in the meantime
    pub fn stop_in_time(&mut self) {
        if self.last_words.is_some() || std::mem::replace(&mut self.has_stopper, true) {
            return;
        }
        let folder = self.folder.clone();
        tokio::spawn(async move {
            told_to_stop().await;
            tokio::time::sleep(TIME_TO_STOP).await;
            clear_leftovers(&folder);
            std::process::exit(130);
        });
    }

    // why: reading a large log holds up its own task, and Ctrl+C has to work at once
    pub fn stop_with(&mut self, last_words: String, at_end: impl FnOnce() + Send + 'static) {
        let folder = self.folder.clone();
        let has_ended = Arc::clone(&self.has_ended);
        self.last_words = Some(tokio::spawn(async move {
            told_to_stop().await;
            // why: the import goes on until the program ends, and its lines must not follow the last words
            {
                let mut has_ended = locked(&has_ended);
                *has_ended = true;
                eprintln!("{last_words}");
            }
            clear_leftovers(&folder);
            let _ = tokio::time::timeout(TIME_TO_STOP, tokio::task::spawn_blocking(at_end)).await;
            std::process::exit(130);
        }));
    }

    pub fn stop_as_before(&mut self) {
        if let Some(task) = self.last_words.take() {
            task.abort();
        }
    }

    pub async fn stop_now(&mut self) -> ! {
        if let Some(task) = self.last_words.take() {
            let _ = task.await;
        }
        std::process::exit(130);
    }

    pub fn begin_round(&mut self, cfg: &ClientConfig) -> bool {
        if !self.has_cleared {
            clear_leftovers(&self.folder);
            self.has_cleared = true;
        }
        let allowed = (!cfg.capture_all_repos).then(|| cfg.allowed_repos.clone());
        if cfg.amp_chats != Some(true) || allowed.as_ref().is_some_and(Vec::is_empty) {
            self.held_back.clear();
            self.closed.clear();
            self.forget_round();
            return false;
        }
        if allowed != self.allowed {
            self.held_back.clear();
            self.closed.clear();
            self.forget_round();
            self.allowed = allowed;
        }
        self.round_ends = self.round_limit.map(|limit| Instant::now() + limit);
        if self.has_work() {
            return true;
        }
        if self.next_list.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        self.next_list = Some(Instant::now() + LIST_EVERY);
        self.next_page = Some(0);
        self.listed.clear();
        self.failures = 0;
        self.status = AmpStatus {
            looked_at: Some(Utc::now()),
            failed: std::mem::take(&mut self.status.failed),
            ..AmpStatus::default()
        };
        true
    }

    fn has_work(&self) -> bool {
        self.next_page.is_some() || !self.todo.is_empty() || !self.later.is_empty()
    }

    fn give_up(&mut self) {
        self.next_page = None;
        self.todo.clear();
        self.later.clear();
    }

    fn forget_round(&mut self) {
        self.give_up();
        self.next_list = None;
    }

    // why: `tapekeep amp off` in another window must end a round that is running
    fn is_off_now(&self) -> bool {
        crate::load_config(&self.config_dir).is_ok_and(|c| c.amp_chats == Some(false))
    }

    pub async fn step(&mut self, cfg: &ClientConfig) -> Step {
        loop {
            if self.is_off_now() {
                self.forget_round();
                return Step::Done;
            }
            if self.round_ends.is_some_and(|end| Instant::now() >= end) {
                return Step::Done;
            }
            if let Some(chat) = self.todo.pop_front() {
                match self.fetch(cfg, &chat).await {
                    Ok(_) if self.is_off_now() => {}
                    Ok(Some(fetched)) => {
                        self.failures = 0;
                        return Step::Fetched(Box::new(fetched));
                    }
                    Ok(None) => {
                        self.from_elsewhere.insert(chat.id, chat.updated);
                    }
                    Err(Trouble::ThisChat(e)) => self.could_not_save(&chat.id, &e),
                    Err(Trouble::Amp(e)) => {
                        self.could_not_save(&chat.id, &e);
                        self.failures += 1;
                        if self.failures >= FAILURES_IN_A_ROW {
                            self.give_up();
                        }
                    }
                }
            } else if let Some(offset) = self.next_page {
                match self.page(cfg, offset).await {
                    Ok(chats) => return Step::Listed(chats),
                    Err(Trouble::ThisChat(e) | Trouble::Amp(e)) => {
                        self.status.problem = Some(e);
                        self.give_up();
                    }
                }
            } else if self.later.is_empty() {
                return Step::Done;
            } else {
                self.todo.append(&mut self.later);
            }
        }
    }

    pub fn is_left_out(&self, chat: &Listed) -> bool {
        let closed = self.closed.get(&chat.id).into_iter().flatten();
        let can_look_now = closed.clone().any(|c| !c.still_waits());
        !can_look_now
            && [&self.held_back, &self.from_elsewhere]
                .iter()
                .any(|known| known.get(&chat.id) == Some(&chat.updated))
    }

    pub fn get(&mut self, chats: Vec<Listed>) {
        for chat in chats {
            // why: chats that failed before go last, so they can't keep the others waiting for ever
            if self.status.failed.contains(&chat.id) {
                self.later.push_back(chat);
            } else {
                self.todo.push_back(chat);
            }
        }
    }

    pub fn saved(&mut self, chat: &Fetched, is_held_back: bool, closed: Vec<HeldChat>) {
        self.status.failed.retain(|id| *id != chat.id);
        if is_held_back {
            self.held_back.insert(chat.id.clone(), chat.updated);
        } else {
            self.held_back.remove(&chat.id);
        }
        if closed.is_empty() {
            self.closed.remove(&chat.id);
        } else {
            self.closed.insert(chat.id.clone(), closed);
        }
    }

    pub fn queue_is_full(&mut self, chat: &Fetched) {
        self.todo.push_front(Listed {
            id: chat.id.clone(),
            updated: chat.updated,
        });
    }

    pub fn could_not_save(&mut self, id: &str, error: &str) {
        self.status.problem = Some(format!("chat {id}: {error}"));
        if !self.status.failed.iter().any(|f| f == id) {
            self.status.failed.push(id.to_string());
        }
    }

    pub fn status_now(&mut self) -> &AmpStatus {
        self.status.chats = self.listed.len();
        self.status.still_to_get = self.todo.len() + self.later.len();
        self.status.is_whole_list = self.next_page.is_none();
        let is_named = |c: &HeldChat| !c.is_ruled_out && !is_left_out_from_above(&c.path);
        let named = self.closed.values().filter(|c| c.iter().any(is_named));
        self.status.in_closed_folder = named.count();
        self.status.not_allowed = self.held_back.len().saturating_sub(self.closed.len());
        self.status.from_elsewhere = self.from_elsewhere.len();
        &self.status
    }

    fn program(&self, cfg: &ClientConfig) -> Result<PathBuf> {
        match &cfg.amp_program {
            Some(saved) if is_program(saved) => Ok(saved.clone()),
            Some(saved) => bail!(
                "the amp program {} is gone. To use another one: tapekeep amp on",
                saved.display()
            ),
            None => find_program(&self.search).context("the amp program was not found"),
        }
    }

    fn command(&self, cfg: &ClientConfig) -> Result<tokio::process::Command> {
        let program = self.program(cfg)?;
        if !self.data_dir.as_deref().is_some_and(is_signed_in) {
            bail!("amp is not signed in. Run: amp login");
        }
        fs::create_dir_all(&self.folder)?;
        let mut cmd = std::process::Command::new(&program);
        crate::outlive_ctrl_c(&mut cmd);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("TAPEKEEP_") {
                cmd.env_remove(name);
            }
        }
        // why: an amp installed by npm needs the node that lies beside it
        if let Some(path) = path_with(program.parent()) {
            cmd.env("PATH", path);
        }
        cmd.env("AMP_SKIP_UPDATE_CHECK", "1")
            .current_dir(&self.folder)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut cmd = tokio::process::Command::from(cmd);
        cmd.kill_on_drop(true);
        Ok(cmd)
    }

    async fn ask_amp(&self, cfg: &ClientConfig, args: &[&str]) -> Result<Vec<u8>, Trouble> {
        let mut cmd = self.command(cfg)?;
        let mut child = cmd.args(args).spawn().context("amp did not start")?;
        let mut family = Family(child.id());
        let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(Trouble::Amp("amp did not start".into()));
        };
        let call = async {
            let ended = async {
                let ended = child.wait().await?;
                family.end();
                Ok(ended)
            };
            tokio::try_join!(read_answer(out), read_start(err), ended)
        };
        let Ok(called) = tokio::time::timeout(self.call_limit, call).await else {
            let limit = self.call_limit.as_secs().max(1);
            let slow = format!("amp did not answer within {limit} seconds");
            return Err(Trouble::Amp(slow));
        };
        let (answer, said, ended) = called.map_err(|e: io::Error| match e.kind() {
            io::ErrorKind::FileTooLarge => Trouble::ThisChat("it is too large".into()),
            _ => Trouble::from(e),
        })?;
        if !ended.success() {
            return Err(Trouble::Amp(in_one_line(&said)));
        }
        Ok(answer)
    }

    async fn page(&mut self, cfg: &ClientConfig, offset: usize) -> Result<Vec<Listed>, Trouble> {
        if offset >= MOST_CHATS {
            return Err(Trouble::Amp("amp's list of chats has no end".into()));
        }
        self.command(cfg)?;
        let here = self
            .installation_id()
            .context("amp has not been used on this computer yet")?;
        let (page, from) = (PAGE.to_string(), offset.to_string());
        let args = [
            "threads",
            "list",
            "--json",
            "--include-archived",
            "--installation-id",
            &here,
            "--limit",
            &page,
            "--offset",
            &from,
        ];
        let raw = self.ask_amp(cfg, &args).await?;
        let found = serde_json::from_slice::<Vec<Listed>>(&raw)
            .ok()
            .filter(|found| found.iter().all(|chat| is_thread_id(&chat.id)))
            .context("amp printed something that is not a list of chats")?;
        let count = found.len();
        let mut new = found;
        new.retain(|chat| self.listed.insert(chat.id.clone()));
        let is_last = count < PAGE || new.is_empty();
        self.next_page = (!is_last).then_some(offset + count);
        Ok(new)
    }

    fn installation_id(&self) -> Option<String> {
        let raw = fs::read(self.data_dir.as_ref()?.join("device-id.json")).ok()?;
        let file: Value = serde_json::from_slice(&raw).ok()?;
        let id = file["installationID"].as_str()?;
        is_plain_id(id).then(|| id.to_string())
    }

    async fn fetch(&self, cfg: &ClientConfig, chat: &Listed) -> Result<Option<Fetched>, Trouble> {
        let mut raw = self.ask_amp(cfg, &["threads", "export", &chat.id]).await?;
        let mut thread: Value = serde_json::from_slice(&raw).unwrap_or_default();
        if thread["id"] != chat.id.as_str() || !thread["messages"].is_array() {
            let what = "amp printed something that is not this chat";
            return Err(Trouble::ThisChat(what.into()));
        }
        let made_on = thread.pointer("/env/initial/platform/installationID");
        if made_on
            .and_then(Value::as_str)
            .is_some_and(|id| self.installation_id().as_deref() != Some(id))
        {
            return Ok(None);
        }
        let on_disk = usual_path(&chat.id).and_then(|path| fs::read(path).ok());
        if let Some(old) = on_disk.and_then(|old| serde_json::from_slice(&old).ok()) {
            name_as_on_disk(&mut thread, &old);
            raw = serde_json::to_vec(&thread)?;
        }
        let changed = thread["updatedAt"]
            .as_str()
            .and_then(|at| at.parse::<DateTime<Utc>>().ok())
            .unwrap_or(chat.updated);
        let path = self.folder.join(format!("{PREFIX}{}.json", chat.id));
        let temporary = Temporary::write(&path, &raw, changed)
            .map_err(|e| Trouble::ThisChat(format!("could not keep it for reading: {e}")))?;
        Ok(Some(Fetched {
            source: DiscoveredSource {
                source_id: source_id(&chat.id),
                harness: HarnessKind::Amp,
                tier: AdapterTier::Tier1Verified,
                path,
                size_bytes: raw.len() as u64,
                note: "Amp chat from Amp's server".into(),
                repo_slug: None,
            },
            reader: ThreadReader {
                mark: if is_finished(&thread, changed, Utc::now()) {
                    chat.updated.timestamp_millis()
                } else {
                    0
                },
            },
            updated: chat.updated,
            id: chat.id.clone(),
            _file: temporary,
        }))
    }
}

pub(crate) struct ThreadReader {
    mark: i64,
}

impl HarnessAdapter for ThreadReader {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Amp
    }

    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }

    fn discover(&self, _: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        Vec::new()
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> std::result::Result<PollOutput, HarnessError> {
        let Some(files) = adapter_for(HarnessKind::Amp) else {
            return Ok(PollOutput::default());
        };
        let mut out = files.poll_incremental(namespace, source, prev)?;
        out.next_checkpoint = out.next_checkpoint.or_else(|| prev.cloned());
        if let Some(position) = &mut out.next_checkpoint {
            position.last_updated_ts = self.mark;
        }
        Ok(out)
    }
}

// why: a rule in .traceignore names the place where amp kept its chats before
pub(crate) fn usual_path(thread_id: &str) -> Option<PathBuf> {
    let data = DiscoveryConfig::from_env().amp_data_dir?;
    Some(data.join("threads").join(format!("{thread_id}.json")))
}

pub(crate) fn source_id(thread_id: &str) -> String {
    format!("amp-server:{thread_id}")
}

pub(crate) fn has_all_of(position: Option<&SourceCheckpoint>, updated: DateTime<Utc>) -> bool {
    position.is_some_and(|p| p.last_updated_ts == updated.timestamp_millis())
}

// why: an old file has no message ids, and a chat that is in both places is saved once
fn name_as_on_disk(thread: &mut Value, old: &Value) {
    let old = old["messages"].as_array().into_iter().flatten();
    let new = thread["messages"].as_array_mut().into_iter().flatten();
    for (new, old) in new.zip(old) {
        let is_same = ["role", "content"]
            .iter()
            .all(|part| new[part] == old[part]);
        if is_same
            && old.get("protocolMessageID").is_none()
            && let Some(new) = new.as_object_mut()
        {
            new.remove("protocolMessageID");
        }
    }
}

// why: the date in amp's list is that of the last question, so it says nothing about the answer
fn is_finished(thread: &Value, changed: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let quiet_for = (now - changed).to_std().unwrap_or_default();
    let state = thread.pointer("/meta/lastKnownAgentState/state");
    let is_idle = state.and_then(Value::as_str).is_none_or(|s| s == "idle");
    quiet_for >= if is_idle { QUIET } else { GIVEN_UP }
}

async fn read_answer(from: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut read = Vec::new();
    let mut from = from.take(MAX_SAFE_FILE_BYTES + 1);
    from.read_to_end(&mut read).await?;
    if read.len() as u64 <= MAX_SAFE_FILE_BYTES {
        return Ok(read);
    }
    Err(io::ErrorKind::FileTooLarge.into())
}

// why: amp dies when nobody reads its warnings to the end
async fn read_start(mut from: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut start = Vec::new();
    (&mut from).take(MAX_SAID).read_to_end(&mut start).await?;
    tokio::io::copy(&mut from, &mut tokio::io::sink()).await?;
    Ok(start)
}

struct Family(Option<u32>);

impl Family {
    fn end(&mut self) {
        if let Some(first) = self.0.take() {
            end_family(first, "KILL");
        }
    }
}

pub(crate) fn end_family(first: u32, signal: &str) {
    // why: the shell has its own kill, so none is looked for in PATH and none can be missing
    let mut kill = if cfg!(windows) {
        let mut kill = std::process::Command::new("taskkill");
        kill.args(["/T", "/F", "/PID", &first.to_string()]);
        kill
    } else {
        let mut kill = std::process::Command::new("/bin/sh");
        kill.args(["-c", &format!("kill -s {signal} -- -{first}")]);
        kill
    };
    let _ = kill
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

impl Drop for Family {
    fn drop(&mut self) {
        self.end();
    }
}

// why: a Ctrl+C that comes between two waits must still be there for the next one
pub(crate) async fn told_to_stop() {
    static TOLD: OnceLock<watch::Sender<bool>> = OnceLock::new();
    let told = TOLD.get_or_init(|| {
        let told = watch::Sender::new(false);
        let (tell, stop) = (told.clone(), signal_to_stop());
        tokio::spawn(async move {
            stop.await;
            tell.send_replace(true);
        });
        told
    });
    let _ = told.subscribe().wait_for(|told| *told).await;
}

#[cfg(unix)]
fn signal_to_stop() -> impl Future<Output = ()> {
    use tokio::signal::unix::{SignalKind, signal};
    // why: these two listen from here on, and `tokio::signal::ctrl_c` only once somebody waits for it
    let ctrl_c = signal(SignalKind::interrupt());
    let end = signal(SignalKind::terminate());
    async move {
        match (ctrl_c, end) {
            (Ok(mut ctrl_c), Ok(mut end)) => {
                tokio::select! {
                    _ = ctrl_c.recv() => {}
                    _ = end.recv() => {}
                }
            }
            _ => std::future::pending().await,
        }
    }
}

#[cfg(windows)]
fn signal_to_stop() -> impl Future<Output = ()> {
    let ctrl_c = tokio::signal::windows::ctrl_c();
    async move {
        match ctrl_c {
            Ok(mut ctrl_c) => {
                ctrl_c.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    }
}

fn in_one_line(said: &[u8]) -> String {
    let said = without_terminal_codes(&String::from_utf8_lossy(said));
    let line = said.lines().map(str::trim).find(|l| !l.is_empty());
    let Some(line) = line else {
        return "amp stopped without saying why".into();
    };
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    let line = without_keys(line.strip_prefix("Error: ").unwrap_or(&line));
    format!("amp says: {}", line.chars().take(200).collect::<String>())
}

fn without_keys(text: &str) -> String {
    let is_part = |c: char| c.is_ascii_alphanumeric() || "_-+/=.~%".contains(c);
    let is_key = |word: &str| {
        let has_digit = word.contains(|c: char| c.is_ascii_digit());
        word.starts_with("sgamp") || word.len() >= if has_digit { 12 } else { 24 }
    };
    let mut shown = String::new();
    let mut rest = text;
    while let Some(next) = rest.chars().next() {
        let end = if is_part(next) {
            rest.find(|c| !is_part(c)).unwrap_or(rest.len())
        } else {
            next.len_utf8()
        };
        let (word, after) = rest.split_at(end);
        shown.push_str(if is_key(word) { REMOVED } else { word });
        rest = after;
    }
    shown
}

fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 100
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_thread_id(id: &str) -> bool {
    id.starts_with("T-") && is_plain_id(id)
}

pub(crate) fn clear_leftovers(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let id = name
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX)?.strip_suffix(".json"));
        if id.is_some_and(is_thread_id) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn places(path: Option<OsString>, home: &Path) -> Vec<PathBuf> {
    // why: a service often starts without the folders that a terminal has in its PATH
    let usual = [".local/bin", ".amp/bin"].map(|dir| home.join(dir));
    let listed = path.map(|p| std::env::split_paths(&p).collect::<Vec<_>>());
    listed
        .unwrap_or_default()
        .into_iter()
        .chain(usual)
        .collect()
}

fn path_with(first: Option<&Path>) -> Option<OsString> {
    let old = std::env::var_os("PATH").unwrap_or_default();
    let dirs = first.map(Path::to_path_buf).into_iter();
    std::env::join_paths(dirs.chain(std::env::split_paths(&old))).ok()
}

fn find_program(search: &[PathBuf]) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["amp.exe", "amp.cmd"]
    } else {
        &["amp"]
    };
    // why: an amp that a project brings along is not the one the person signed in with
    let is_own = |dir: &&PathBuf| {
        dir.is_absolute() && !dir.components().any(|c| c.as_os_str() == "node_modules")
    };
    let dirs = search.iter().filter(is_own);
    dirs.flat_map(|dir| names.iter().map(|name| dir.join(name)))
        .find(|p| is_program(p))
}

fn is_program(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

fn is_signed_in(data_dir: &Path) -> bool {
    data_dir.join("secrets.json").exists()
}

pub(crate) fn has_been_used() -> bool {
    DiscoveryConfig::from_env()
        .amp_data_dir
        .is_some_and(|dir| dir.is_dir())
}

pub(crate) fn installed() -> Option<PathBuf> {
    let home = DiscoveryConfig::from_env();
    let search = places(std::env::var_os("PATH"), &home.home_dir);
    find_program(&search)
}

pub(crate) fn ready() -> Option<PathBuf> {
    let data = DiscoveryConfig::from_env().amp_data_dir?;
    installed().filter(|_| is_signed_in(&data))
}

fn question(program: &Path) -> String {
    let program = program.display();
    format!(
        "Amp keeps your chats on its own server. Get them with your amp program ({program})? [Y/n] "
    )
}

pub(crate) fn ask_at_the_keyboard(program: &Path) -> Option<bool> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line).into_owned();
            let is_answer = answer_in(&line).is_some();
            if tx.send(line).is_err() || is_answer {
                return;
            }
        }
    });
    ask(&question(program), &rx, ANSWER_WITHIN, &mut io::stdout())
}

fn answer_in(line: &str) -> Option<bool> {
    match line.trim().to_lowercase().as_str() {
        "" | "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    }
}

fn ask(
    question: &str,
    lines: &Receiver<String>,
    within: Duration,
    out: &mut impl Write,
) -> Option<bool> {
    let end = Instant::now() + within;
    loop {
        let _ = write!(out, "{question}").and_then(|()| out.flush());
        let left = end.saturating_duration_since(Instant::now());
        let Ok(line) = lines.recv_timeout(left) else {
            let _ = writeln!(out, "\nNo answer, so Tapekeep doesn't get them for now.");
            return None;
        };
        if let Some(answer) = answer_in(&line) {
            return Some(answer);
        }
    }
}

pub(crate) fn describe(cfg: &ClientConfig, last: Option<&AmpStatus>) -> Option<String> {
    match cfg.amp_chats {
        None => ready().map(|_| NOT_ANSWERED.to_string()),
        Some(false) => {
            Some("chats are not saved, as you chose. To get them: tapekeep amp on".into())
        }
        Some(true) => Some(describe_last(last)),
    }
}

fn describe_last(last: Option<&AmpStatus>) -> String {
    let Some(last) = last.filter(|l| l.looked_at.is_some()) else {
        return "switched on, but no chats fetched yet".into();
    };
    if let Some(problem) = &last.problem {
        return format!("NOT complete: {problem}. Tapekeep tries again every 5 minutes");
    }
    let chats = match last.chats {
        1 => "1 chat".to_string(),
        n => format!("{n} chats"),
    };
    let mut line = format!("{chats} on Amp's server");
    if !last.is_whole_list {
        line.push_str(" so far, still reading the list");
    }
    let parts = [
        (last.still_to_get, "still to get"),
        (last.not_allowed, "not saved because of your allowlist"),
        (
            last.from_elsewhere,
            "not saved because another computer made them",
        ),
        (
            last.in_closed_folder,
            "not saved because Tapekeep may not open their folder",
        ),
    ];
    let parts: Vec<_> = parts.iter().filter(|(n, _)| *n > 0).collect();
    if parts.is_empty() && last.is_whole_list {
        line.push_str(", all fetched");
    }
    for (n, what) in parts {
        line.push_str(&format!(", {n} {what}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn a_chat_from_a_closed_folder_is_asked_for_again_once_the_folder_is_open() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        if fs::metadata(dir.path()).unwrap().uid() == 0 {
            return;
        }
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        let open_to = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode));
        let chat = Listed {
            id: "T-1".into(),
            updated: Utc::now(),
        };
        let mut amp = AmpServer::new(dir.path(), dir.path(), true);
        amp.held_back.insert(chat.id.clone(), chat.updated);
        assert!(amp.is_left_out(&chat));
        let why = HeldChat {
            path: closed.clone(),
            session_uid: "s".into(),
            helper_of: None,
            is_ruled_out: false,
            folder: None,
        };
        amp.closed.insert(chat.id.clone(), vec![why]);
        open_to(0o000).unwrap();
        assert!(amp.is_left_out(&chat));
        open_to(0o755).unwrap();
        assert!(!amp.is_left_out(&chat));
    }

    #[test]
    fn the_question_takes_enter_as_yes_and_never_waits_for_ever() {
        let asked = |lines: &[&str]| {
            let (tx, rx) = channel();
            for line in lines {
                tx.send((*line).to_string()).unwrap();
            }
            let mut said = Vec::new();
            let answer = ask("Yes? ", &rx, Duration::from_millis(50), &mut said);
            drop(tx);
            (answer, String::from_utf8(said).unwrap())
        };
        assert_eq!(asked(&[""]), (Some(true), "Yes? ".to_string()));
        assert_eq!(asked(&["Y"]).0, Some(true));
        assert_eq!(asked(&["no"]).0, Some(false));
        assert_eq!(
            asked(&["what?", "n"]),
            (Some(false), "Yes? Yes? ".to_string())
        );
        let (answer, said) = asked(&[]);
        assert_eq!(answer, None);
        assert!(said.contains("No answer"));
    }

    #[test]
    fn a_chat_is_only_finished_when_amp_rests_and_nothing_changed_for_a_while() {
        let now = Utc::now();
        let is_done = |state: &str, minutes: i64| {
            let thread = json!({"meta": {"lastKnownAgentState": {"state": state}}});
            is_finished(&thread, now - chrono::Duration::minutes(minutes), now)
        };
        assert!(is_done("idle", 11));
        assert!(!is_done("idle", 5));
        assert!(!is_done("running", 60));
        assert!(is_done("running", 60 * 25));
        assert!(is_finished(
            &json!({}),
            now - chrono::Duration::hours(1),
            now
        ));
    }

    #[test]
    fn a_key_in_amps_words_is_not_shown() {
        for key in [
            "sgamp_user_01ABC_0123456789abcdef",
            "sgamp_short",
            "Zm9vYmFy/ZmFrZQ+a2V5==",
            "eyJhbGciOiJI.eyJzdWIiOiIx.c2ln",
        ] {
            let said = in_one_line(format!("Error: Invalid API key \"{key}\".\nmore").as_bytes());
            assert!(!said.contains(key.trim_end_matches('=')), "{said}");
            assert!(said.starts_with("amp says: Invalid API key"), "{said}");
        }
        let red = in_one_line(b"\x1b[31mError: \x1b[0mUnauthorized");
        assert_eq!(red, "amp says: Unauthorized");
        let plain = "Invalid or missing API key. Run 'amp login' to authenticate.";
        assert_eq!(without_keys(plain), plain);
    }

    #[test]
    fn an_amp_that_a_project_brings_along_is_not_used() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("node_modules/.bin");
        fs::create_dir_all(&project).unwrap();
        let name = format!("amp{}", std::env::consts::EXE_SUFFIX);
        let local = project.join(&name);
        fs::write(&local, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&local, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let trusted = home.path().join(name);
        fs::copy(&local, &trusted).unwrap();
        let path =
            std::env::join_paths([project.as_path(), Path::new("bin"), home.path()]).unwrap();
        let search = places(Some(path), home.path());
        assert_eq!(search.len(), 5);
        assert!(find_program(&search[..2]).is_none());
        assert_eq!(find_program(&search), Some(trusted));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_or_endless_amp_is_stopped_with_all_it_started() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::write(at("secrets.json"), "{}").unwrap();
        fs::write(at("device-id.json"), r#"{"installationID":"a-1"}"#).unwrap();
        let cfg = ClientConfig {
            amp_chats: Some(true),
            amp_program: Some(at("amp")),
            capture_all_repos: true,
            ..ClientConfig::default()
        };
        for (script, reason) in [
            ("sleep 30 & echo $! > child; wait", "within 1 seconds"),
            ("sleep 30 & echo $! > child; yes", "it is too large"),
            ("sleep 30 & echo $! > child; exit 1", "without saying why"),
        ] {
            fs::write(at("amp"), format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(at("amp"), fs::Permissions::from_mode(0o755)).unwrap();
            let mut amp = AmpServer {
                data_dir: Some(dir.path().to_path_buf()),
                call_limit: Duration::from_secs(if script.ends_with("yes") { 10 } else { 1 }),
                ..AmpServer::new(dir.path(), dir.path(), true)
            };
            assert!(amp.begin_round(&cfg));
            assert!(matches!(amp.step(&cfg).await, Step::Done));
            let problem = amp.status.problem.clone().unwrap();
            assert!(problem.contains(reason), "{problem}");
            assert!(
                !amp.begin_round(&cfg),
                "amp is asked every five minutes at most"
            );
            let child = fs::read_to_string(at("child")).unwrap();
            let is_alive = || {
                let stat = fs::read_to_string(format!("/proc/{}/stat", child.trim()));
                stat.is_ok_and(|s| !s.contains(") Z") && !s.contains(") X"))
            };
            let end = Instant::now() + Duration::from_secs(5);
            while is_alive() && Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!is_alive(), "{script}");
        }
    }
}
