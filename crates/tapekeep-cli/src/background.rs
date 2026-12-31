use std::collections::HashSet;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf, absolute};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tapekeep_schema::E_SERVICE_UNAVAILABLE;
use tapekeep_schema::own_server::{Life, STARTED_BY, StartedBy, life};

use crate::local_server::{end_process, service_has_ended};
use crate::onboarding::CliError;
use crate::quoting::{plist_string, systemd_refuses, systemd_word};
use crate::{
    ClientConfig, E_INTERNAL, installed_user_service_paths, log_since, outlive_ctrl_c,
    service_manager, system_user_name, user_service_dir,
};

// why: only the lock tells the truth, a service can be installed and still not run
pub(crate) fn is_recording(state_dir: &Path) -> Option<bool> {
    is_locked(&state_dir.join("collector.lock"))
}

fn is_locked(path: &Path) -> Option<bool> {
    match File::open(path) {
        Ok(lock) => match lock.try_lock_shared() {
            Ok(()) => Some(false),
            Err(TryLockError::WouldBlock) => Some(true),
            Err(TryLockError::Error(_)) => None,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn is_team(cfg: &ClientConfig) -> bool {
    cfg.server_url.is_some() && cfg.local_archive.is_none() && !cfg.is_unnamed_local_archive()
}

// why: only one can record, so where the service did, no window goes on, and on a Mac it can end later
pub(crate) fn goes_on_in_a_window(
    cfg: &ClientConfig,
    state_dir: &Path,
    stopped: &[String],
) -> bool {
    !is_team(cfg)
        && !stopped.iter().any(|unit| unit.contains("watch"))
        && is_recording(state_dir) == Some(true)
}

pub(crate) fn describe(cfg: &ClientConfig, state_dir: &Path) -> String {
    match (is_recording(state_dir), is_team(cfg)) {
        (Some(true), _) => "yes".into(),
        (None, true) => "unknown. It is certain while `tapekeep watch` is open".into(),
        (None, false) => "unknown. `tapekeep up` makes sure of it".into(),
        (Some(false), false) => {
            "no. `tapekeep up` saves what is new and goes on in the background".into()
        }
        (Some(false), true) if cfg!(windows) => {
            "no. New chats are saved only while `tapekeep watch` is open".into()
        }
        (Some(false), true) => {
            let needs = if cfg!(target_os = "macos") {
                ""
            } else {
                ", where systemd runs"
            };
            format!(
                "no. New chats are saved only while `tapekeep watch` is open, or in the background after `tapekeep service install --enable`{needs}"
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recorder {
    Nobody,
    Service,
    Detached(u32),
    Elsewhere,
}

impl Recorder {
    pub fn is_in_background(self) -> bool {
        matches!(self, Self::Service | Self::Detached(_))
    }

    pub fn pid(self) -> Option<u32> {
        match self {
            Self::Detached(pid) => Some(pid),
            _ => None,
        }
    }

    // why: something holds the lock, and only what outlives every window may be called the background
    pub async fn now(config_dir: &Path, state_dir: &Path) -> Self {
        if let Ok(Some(watcher)) = detached(state_dir).await {
            return Self::Detached(watcher.pid);
        }
        let unit = installed_user_service_paths(config_dir)
            .into_iter()
            .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
            .find(|name| name.contains("watch"));
        match unit {
            Some(unit) if service_manager::works() && !service_has_ended(&unit) => Self::Service,
            _ => Self::Elsewhere,
        }
    }
}

// why: the services have one name for the whole account, so a second Tapekeep with folders of its own must leave them alone
pub(crate) fn services_fit(
    config_dir: &Path,
    state_dir: &Path,
    db: &Path,
    programs: [&Path; 2],
) -> bool {
    if cfg!(windows) || !config_dir.is_absolute() || !state_dir.is_absolute() {
        return false;
    }
    let is_linux = cfg!(not(target_os = "macos"));
    if is_linux && programs.into_iter().any(systemd_refuses) {
        return false;
    }
    let installed = installed_user_service_paths(config_dir);
    let names = |text: &str, path: &Path| {
        text.contains(&systemd_word(path)) || text.contains(&plist_string(path))
    };
    let is_ours = |unit: &PathBuf| {
        let is_watcher = unit.to_string_lossy().contains("watch");
        fs::read_to_string(unit).is_ok_and(|text| match is_watcher {
            true => names(&text, config_dir) && names(&text, state_dir),
            false => names(&text, db),
        })
    };
    if !installed.iter().all(is_ours) || !service_manager::works() {
        return false;
    }
    let dir = user_service_dir(config_dir);
    !is_linux
        || ["tapekeepd.service", "tapekeep-watch.service"]
            .iter()
            .all(|name| is_free_or_at(name, &dir))
}

fn is_free_or_at(unit: &str, dir: &Path) -> bool {
    let question = ["show", "--property=FragmentPath", "--value", unit];
    service_manager::ask(&question).is_ok_and(|out| {
        let said = String::from_utf8_lossy(&out.stdout);
        let known = Path::new(said.trim()).parent().map(Path::to_path_buf);
        let same = |known: PathBuf| fs::canonicalize(known).ok() == fs::canonicalize(dir).ok();
        out.status.success() && known.is_none_or(same)
    })
}

// why: both systems call a service started before its program has done anything
pub(crate) async fn service_records(state_dir: &Path, unit: &str) -> bool {
    let end = Instant::now() + START_LIMIT;
    let mut asked = Instant::now();
    while Instant::now() < end {
        if is_recording(state_dir) == Some(true) {
            return true;
        }
        if asked.elapsed() > Duration::from_secs(1) {
            if service_has_ended(unit) {
                return false;
            }
            asked = Instant::now();
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
    true
}

pub(crate) const WATCHER_LOG: &str = "watcher.log";
pub(crate) const REPLACING_PID: &str = "TAPEKEEP_REPLACING_PID";
const WATCHER_PID: &str = "watcher.pid";
const WATCHER_LOCK: &str = "watcher.lock";
const START_LIMIT: Duration = Duration::from_secs(10);
const REGISTER_LIMIT: Duration = Duration::from_secs(5);
const STOP_LIMIT: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_millis(100);
const LINES_OF_THE_LOG: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Detached {
    pub pid: u32,
    pub every: u64,
}

impl Detached {
    fn read(state_dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(state_dir.join(WATCHER_PID)).ok()?;
        // why: without the line break at its end, the file is still being written
        let (pid, every) = text.strip_suffix('\n')?.split_once('\n')?;
        Some(Self {
            pid: pid.parse().ok()?,
            every: every.parse().ok()?,
        })
    }
}

// why: the system drops this lock with the process, so a number in the file counts only while the lock is held
pub(crate) struct Registered {
    state_dir: PathBuf,
    _lock: File,
}

fn replacing_pid_from_env() -> Option<u32> {
    std::env::var(REPLACING_PID).ok()?.trim().parse().ok()
}

impl Registered {
    pub async fn take(state_dir: &Path, every: u64) -> anyhow::Result<Self> {
        Self::take_with_replacing(state_dir, every, replacing_pid_from_env()).await
    }

    async fn take_with_replacing(
        state_dir: &Path,
        every: u64,
        replacing_pid: Option<u32>,
    ) -> anyhow::Result<Self> {
        fs::create_dir_all(state_dir)?;
        let end = Instant::now() + REGISTER_LIMIT;
        loop {
            forget_dead_watcher(state_dir);
            let lock = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(state_dir.join(WATCHER_LOCK))?;
            match lock.try_lock() {
                Ok(()) => {
                    let text = format!("{}\n{every}\n", std::process::id());
                    fs::write(state_dir.join(WATCHER_PID), text)?;
                    return Ok(Self {
                        state_dir: state_dir.to_path_buf(),
                        _lock: lock,
                    });
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
                // why: once another watcher holds the lock and wrote its pid, waiting would let a racing `up` loser hijack the lock when `down` stops the winner; only an explicit self-restart handoff waits for the predecessor pid it is replacing
                Err(TryLockError::WouldBlock)
                    if Instant::now() > end
                        || Detached::read(state_dir)
                            .is_some_and(|holder| replacing_pid != Some(holder.pid)) =>
                {
                    anyhow::bail!("another background recorder is running already")
                }
                Err(TryLockError::WouldBlock) => {}
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.state_dir.join(WATCHER_PID));
    }
}

// why: whoever only shares the lock is never taken for a living watcher, and a new one can't begin in the meantime
fn forget_dead_watcher(state_dir: &Path) {
    if let Ok(lock) = File::open(state_dir.join(WATCHER_LOCK))
        && lock.try_lock_shared().is_ok()
    {
        let _ = fs::remove_file(state_dir.join(WATCHER_PID));
    }
}

pub(crate) async fn detached(state_dir: &Path) -> Result<Option<Detached>, CliError> {
    let end = Instant::now() + REGISTER_LIMIT;
    while is_locked(&state_dir.join(WATCHER_LOCK)) == Some(true) {
        if let Some(watcher) = Detached::read(state_dir) {
            return Ok(Some(watcher));
        }
        if Instant::now() > end {
            return Err(CliError::new(
                E_INTERNAL,
                format!(
                    "Tapekeep records in the background, but {} does not say which process it is",
                    state_dir.join(WATCHER_PID).display()
                ),
                "End the process `tapekeep watch` yourself and run this again.",
            ));
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
    Ok(None)
}

pub(crate) async fn stop_detached(state_dir: &Path) -> Result<Option<Detached>, CliError> {
    let Some(watcher) = detached(state_dir).await? else {
        forget_dead_watcher(state_dir);
        return Ok(None);
    };
    let mut signaled = HashSet::from([watcher.pid]);
    let mut active = watcher.pid;
    end_process(active);
    let end = Instant::now() + STOP_LIMIT;
    // why: the watcher lets go of `collector.lock` before this one, so the next one can record at once
    while is_locked(&state_dir.join(WATCHER_LOCK)) == Some(true) {
        // why: if a racing watcher took the lock after the first one exited, stop it too instead of timing out
        if let Some(current) = Detached::read(state_dir)
            && signaled.insert(current.pid)
        {
            end_process(current.pid);
            active = current.pid;
        }
        if Instant::now() > end {
            return Err(CliError::new(
                E_INTERNAL,
                format!("the background recorder (process {active}) did not stop"),
                "Wait a moment and run this again, or end that process yourself.",
            ));
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
    forget_dead_watcher(state_dir);
    // why: Windows gives a program's file free a moment after everything else, and uninstall deletes it next
    if cfg!(windows) {
        tokio::time::sleep(LOOK_AGAIN * 3).await;
    }
    Ok(Some(watcher))
}

pub(crate) async fn start_detached(
    program: &Path,
    config_dir: &Path,
    state_dir: &Path,
    every: u64,
) -> Result<Detached, CliError> {
    if let Some(watcher) = detached(state_dir).await? {
        return Ok(watcher);
    }
    let log_path = state_dir.join(WATCHER_LOG);
    let (mut child, log_start) =
        spawn_detached(program, config_dir, state_dir, every).map_err(|e| {
            not_recorded(&format!(
                "`{} watch` could not be started: {e:#}",
                program.display()
            ))
        })?;
    let began = Instant::now();
    loop {
        let has_ended = !matches!(child.try_wait(), Ok(None));
        let watcher = detached(state_dir).await?;
        if has_ended {
            // why: two starts at the same moment leave one watcher, and the other one ends
            return watcher.ok_or_else(|| {
                let said = log_since(&log_path, log_start);
                let lines: Vec<&str> = said.trim().lines().collect();
                let last = lines[lines.len().saturating_sub(LINES_OF_THE_LOG)..].join("\n");
                not_recorded(&match last.as_str() {
                    "" => "the recorder ended at once and said nothing".into(),
                    last => format!("the recorder ended at once:\n{last}"),
                })
            });
        }
        let is_late = began.elapsed() > START_LIMIT;
        match watcher {
            // why: while another Tapekeep still imports, this one waits and takes over
            Some(watcher) if is_late || is_recording(state_dir) == Some(true) => {
                // why: if another `up` won the lock first, do not leave our losing child alive to race `down`
                if watcher.pid != child.id() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Ok(watcher);
            }
            None if is_late => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(not_recorded("the recorder did not begin in time"));
            }
            _ => tokio::time::sleep(LOOK_AGAIN).await,
        }
    }
}

fn spawn_detached(
    program: &Path,
    config_dir: &Path,
    state_dir: &Path,
    every: u64,
) -> anyhow::Result<(Child, u64)> {
    let (config_dir, state_dir) = (absolute(config_dir)?, absolute(state_dir)?);
    let log = File::options()
        .create(true)
        .append(true)
        .open(state_dir.join(WATCHER_LOG))?;
    let log_start = log.metadata()?.len();
    let mut watcher = Command::new(program);
    outlive_ctrl_c(&mut watcher);
    let child = watcher
        .arg("--config-dir")
        .arg(config_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["watch", "--interval-secs", &every.to_string()])
        // why: Windows deletes no folder that a running program works in
        .current_dir(&state_dir)
        .env(STARTED_BY, StartedBy::UP)
        .env_remove(REPLACING_PID)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    Ok((child, log_start))
}

fn not_recorded(why: &str) -> CliError {
    CliError::new(
        E_SERVICE_UNAVAILABLE,
        format!("new chats are NOT recorded in the background: {why}"),
        "Run `tapekeep watch` and keep it open. What is written while it is closed is saved the next time it runs. Your archive stays open until `tapekeep down`.",
    )
}

pub(crate) fn tell_about_logout() {
    if stops_at_logout() {
        println!(
            "\nWhen you log out of this computer, the recording stops until you log in again. To keep it running: loginctl enable-linger"
        );
    }
}

pub(crate) struct Installed(Option<PathBuf>);

impl Installed {
    pub fn now() -> Self {
        // why: Linux adds this to the name of a program that was removed while it runs
        let is_known =
            |exe: &PathBuf| exe.exists() || exe.to_string_lossy().ends_with(" (deleted)");
        Self(std::env::current_exe().ok().filter(is_known))
    }

    // why: an update takes the program away for a moment, too
    pub async fn check(&self, cfg: &ClientConfig) -> Result<(), CliError> {
        if self.is_gone(cfg) {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if self.is_gone(cfg) {
                return Err(CliError::new(
                    E_INTERNAL,
                    "Tapekeep was uninstalled, so this recorder stops. Nothing is recorded any more",
                    "To record again, install Tapekeep and start it.",
                ));
            }
        }
        Ok(())
    }

    fn is_gone(&self, cfg: &ClientConfig) -> bool {
        let has_no_server = cfg
            .local_archive
            .as_deref()
            .is_none_or(|db| life(db) == Life::Stopped);
        self.0.as_deref().is_some_and(|exe| !exe.exists()) && has_no_server
    }
}

pub(crate) fn stops_at_logout() -> bool {
    cfg!(target_os = "linux")
        && Command::new("loginctl")
            .args(["show-user", &system_user_name(), "--property=Linger"])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "Linger=no")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registered_take_bails_fast_unless_replacing_the_active_holder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path();
        let holder = Registered::take_with_replacing(state_dir, 5, None)
            .await
            .expect("first holder takes lock");
        let holder_pid = std::process::id();

        let started = Instant::now();
        let err = Registered::take_with_replacing(state_dir, 5, None)
            .await
            .err()
            .expect("racing watcher must bail");
        assert!(err.to_string().contains("running already"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "racing watcher waited too long: {:?}",
            started.elapsed()
        );

        let wrong_pid = holder_pid.wrapping_add(1).max(1);
        let err = Registered::take_with_replacing(state_dir, 5, Some(wrong_pid))
            .await
            .err()
            .expect("mismatched handoff must bail");
        assert!(err.to_string().contains("running already"), "{err}");

        let path = state_dir.to_path_buf();
        let handoff = tokio::spawn(async move {
            Registered::take_with_replacing(&path, 5, Some(holder_pid)).await
        });
        tokio::time::sleep(Duration::from_millis(250)).await;
        drop(holder);

        let next = handoff
            .await
            .expect("handoff join")
            .expect("replacement takes lock after predecessor drops it");
        assert_eq!(
            Detached::read(state_dir),
            Some(Detached {
                pid: std::process::id(),
                every: 5,
            })
        );
        drop(next);
    }
}
