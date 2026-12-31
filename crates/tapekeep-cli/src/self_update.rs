use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use clap::ValueEnum;
use semver::Version;
use tapekeep_redact::load_or_create_placeholder_key;
use tapekeep_schema::own_server::{STARTED_BY, StartedBy};

use crate::amp::{end_family, told_to_stop};
use crate::background::{Registered, detached, start_detached, stop_detached};
use crate::first_run;
use crate::local_server::{Places, Start, UP, stop};
use crate::onboarding::CliError;
use crate::own_server::{OwnServer, running_program};
use crate::quoting;
use crate::save_changes::{Server, save_changes};
use crate::service_manager;
use crate::uninstall::{RECEIPT, exe_name, read_plain, receipt_lists, sha256_of};
use crate::{
    Client, ClientConfig, E_INTERNAL, E_INVALID_INPUT, E_SERVER_UNREACHABLE, build_pinned_client,
    installed_user_service_paths, load_config, lock_the_start, map_anyhow_error, outlive_ctrl_c,
};

const INSTALL_SH: &str = include_str!("../install/install.sh");
const INSTALL_PS1: &str = include_str!("../install/install.ps1");
const LAST_CHECK: &str = "last-update-check";
const LAST_UPDATE: &str = "last-update";
const LOCK: &str = "update.lock";
const ONE_DAY: Duration = Duration::from_secs(24 * 60 * 60);
const SERVICE_WAIT: Duration = Duration::from_secs(15);

// why: a service manager starts the watcher again only when it ends with an error
const RESTART_ME: i32 = 75;

type Result<T> = std::result::Result<T, CliError>;

fn failed(e: impl Into<anyhow::Error>) -> CliError {
    map_anyhow_error(e.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Auto {
    On,
    Off,
}

struct Installed {
    program: PathBuf,
    version: Version,
    is_complete: bool,
}

impl Installed {
    fn read(program: PathBuf) -> Result<Self> {
        let receipt = program
            .parent()
            .and_then(|dir| read_plain(&dir.join(RECEIPT)));
        let (Some(receipt), true) = (receipt, receipt_lists(&program)) else {
            return Err(not_from_our_installer());
        };
        let version = receipt
            .lines()
            .find_map(|l| l.strip_prefix("# tapekeep-receipt v1 "))
            .and_then(parse_version)
            .ok_or_else(not_from_our_installer)?;
        let daemon = daemon_beside(&program);
        if fs::symlink_metadata(&daemon).is_ok() && !receipt_lists(&daemon) {
            return Err(not_from_our_installer());
        }
        // why: until both programs are in place, the receipt lists the old ones next to the new ones
        let listed = receipt.lines().filter(|l| !l.starts_with('#')).count();
        Ok(Self {
            is_complete: listed == 2 && daemon.is_file(),
            program,
            version,
        })
    }
}

fn daemon_beside(program: &Path) -> PathBuf {
    program.with_file_name(exe_name("tapekeepd"))
}

fn parse_version(tag: &str) -> Option<Version> {
    Version::parse(tag.trim().strip_prefix('v')?).ok()
}

fn install_command(more: &str) -> String {
    if cfg!(windows) {
        let more = more
            .replace("--version", "-Version")
            .replace("--bin-dir", "-BinDir");
        format!("& ([scriptblock]::Create((irm https://get.tapekeep.dev/install.ps1))){more}")
    } else if more.is_empty() {
        "curl -fsSL https://get.tapekeep.dev/install.sh | sh".into()
    } else {
        format!("curl -fsSL https://get.tapekeep.dev/install.sh | sh -s --{more}")
    }
}

fn not_from_our_installer() -> CliError {
    CliError::new(
        E_INVALID_INPUT,
        "this Tapekeep was not put here by its installer, or was changed since, so it does not replace itself",
        format!(
            "Update it the way you installed it. Or move it away and run: {}",
            install_command("")
        ),
    )
}

// why: tests need their own signing key, and a released program must never take another installer
fn scripts(config_dir: &Path) -> (String, String) {
    #[cfg(debug_assertions)]
    {
        let dir = config_dir.join("test-installers");
        if dir.exists() {
            let read = |name| fs::read_to_string(dir.join(name)).unwrap_or_default();
            return (read("install.sh"), read("install.ps1"));
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = config_dir;
    (INSTALL_SH.into(), INSTALL_PS1.into())
}

// why: the built-in installer checks the signatures, so there is only one place that does
fn run_installer(config_dir: &Path, program: &Path, args: [&str; 2], show: bool) -> Result<Output> {
    let dir = program.parent().unwrap_or(Path::new("."));
    let shown = |show: bool| {
        if show {
            Stdio::inherit()
        } else {
            Stdio::piped()
        }
    };
    let (sh, ps1) = scripts(config_dir);
    if cfg!(windows) {
        let folder = std::env::temp_dir().join(format!("tapekeep-update-{}", crate::new_ulid()));
        fs::create_dir(&folder).map_err(failed)?;
        let script = folder.join("install.ps1");
        let done = fs::write(&script, ps1).and_then(|()| {
            Command::new("powershell")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&script)
                .arg("-BinDir")
                .arg(dir)
                .args(args.iter().filter(|a| !a.is_empty()))
                // why: started from PowerShell 7, Windows PowerShell would look in the folders of the newer one and not find Get-FileHash
                .env_remove("PSModulePath")
                .stdin(Stdio::null())
                .stdout(shown(show))
                .stderr(Stdio::piped())
                .output()
        });
        let _ = fs::remove_dir_all(&folder);
        return done.map_err(failed);
    }
    let mut child = Command::new("/bin/sh")
        .args(["-s", "--", "--bin-dir"])
        .arg(dir)
        .args(args.iter().filter(|a| !a.is_empty()))
        .stdin(Stdio::piped())
        .stdout(shown(show))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(sh.as_bytes());
    }
    child.wait_with_output().map_err(failed)
}

fn said(done: &Output) -> String {
    let text = String::from_utf8_lossy(&done.stderr);
    text.trim().trim_start_matches("error: ").to_string()
}

fn newest(config_dir: &Path, program: &Path) -> Result<Version> {
    let flag = if cfg!(windows) {
        "-PrintLatest"
    } else {
        "--print-latest"
    };
    let done = run_installer(config_dir, program, [flag, ""], false)?;
    if !done.status.success() {
        let why = said(&done);
        let (code, hint) = if why.contains("signature") {
            (
                E_INTERNAL,
                "The list of versions was not signed by us, or was damaged on the way. Try again later, and write to contact@agentoss.org if it stays like this.",
            )
        } else {
            (
                E_SERVER_UNREACHABLE,
                "Check your network and try again later.",
            )
        };
        let what = format!("could not find out the newest version, nothing was changed: {why}");
        return Err(CliError::new(code, what, hint));
    }
    let tag = String::from_utf8_lossy(&done.stdout).trim().to_string();
    parse_version(&tag).ok_or_else(|| {
        CliError::new(
            E_INTERNAL,
            format!("the download server names no version Tapekeep understands: {tag:?}"),
            format!("Install the newest version with: {}", install_command("")),
        )
    })
}

// why: somebody who went back to an older version must not get the newer one again the next day
#[derive(Default)]
struct LastUpdate {
    version: Option<Version>,
    is_said: bool,
}

impl LastUpdate {
    fn read(state_dir: &Path) -> Self {
        let text = read_plain(&state_dir.join(LAST_UPDATE)).unwrap_or_default();
        Self {
            version: text.lines().next().and_then(parse_version),
            is_said: text.lines().nth(1).is_some(),
        }
    }

    fn write(state_dir: &Path, version: &Version, is_said: bool) {
        let more = if is_said { "said\n" } else { "" };
        let _ = fs::write(state_dir.join(LAST_UPDATE), format!("v{version}\n{more}"));
    }

    fn went_back(&self, installed: &Version, latest: &Version) -> bool {
        let last = self.version.as_ref();
        last.is_some_and(|last| installed < last && latest <= last)
    }
}

// why: an update that is killed after it stopped the server leaves this note, so the next one starts it again
fn note_stopped_server(lock: &mut fs::File, note: &str) -> io::Result<()> {
    lock.set_len(0)?;
    lock.rewind()?;
    lock.write_all(note.as_bytes())
}

fn stopped_server(lock: &mut fs::File) -> Option<(StartedBy, u16)> {
    let mut note = String::new();
    lock.read_to_string(&mut note).ok()?;
    let (started_by, port) = note.trim().split_once(' ')?;
    Some((StartedBy::named(started_by), port.parse().ok()?))
}

pub(crate) fn forget_stopped_server(state_dir: &Path) {
    let lock = fs::File::options().write(true).open(state_dir.join(LOCK));
    let _ = lock.and_then(|mut lock| note_stopped_server(&mut lock, ""));
}

fn whats_new(version: &Version) -> String {
    format!("What's new: https://github.com/AgentOSS-org/tapekeep/releases/tag/v{version}")
}

pub(crate) struct Update<'a> {
    pub config_dir: &'a Path,
    pub state_dir: &'a Path,
    pub json: bool,
    pub in_service: bool,
}

impl Update<'_> {
    fn say(&self, text: &str) {
        let _ = if self.json {
            writeln!(io::stderr(), "{text}")
        } else {
            writeln!(io::stdout(), "{text}")
        };
    }

    pub async fn set_auto(&self, auto: Auto) -> Result<()> {
        let is_on = auto == Auto::On;
        if is_on && cfg!(windows) {
            return Err(CliError::new(
                E_INVALID_INPUT,
                "automatic updates need the background service, and Tapekeep has none on Windows yet",
                "Run `tapekeep update` from time to time.",
            ));
        }
        if is_on {
            Installed::read(std::env::current_exe().map_err(failed)?)?;
        }
        let before = load_config(self.config_dir).map_err(map_anyhow_error)?;
        let mut cfg = before.clone();
        cfg.auto_update = is_on;
        save_changes(self.config_dir, &before, &cfg, Server::AsSaved)?;
        let has_watcher =
            self.watcher_unit().is_some() || detached(self.state_dir).await?.is_some();
        if self.json {
            self.print_json(&serde_json::json!({ "auto_update": is_on }));
        } else if !is_on {
            self.say("Automatic updates are off. `tapekeep update` still works.");
        } else {
            self.say("Automatic updates are on: what records in the background looks once a day and installs a newer signed version.");
            if !has_watcher {
                self.say(&format!(
                    "Nothing records in the background yet, so nothing happens until you run `{UP}`."
                ));
            }
            self.say_if_service_is_old();
        }
        Ok(())
    }

    fn watcher_unit(&self) -> Option<PathBuf> {
        installed_user_service_paths(self.config_dir)
            .into_iter()
            .find(|unit| unit.to_string_lossy().contains("watch"))
    }

    // why: a service file from 1.0.0 to 1.0.2 doesn't tell the watcher that it is one, so it never starts itself again
    fn say_if_service_is_old(&self) {
        let unit = self.watcher_unit().and_then(|unit| read_plain(&unit));
        if unit.is_some_and(|text| !text.contains(STARTED_BY)) {
            self.say(&format!(
                "The background service was set up by an older Tapekeep and goes on with that version. Renew it once: `tapekeep down`, then `{UP}`."
            ));
        }
    }

    fn print_json(&self, value: &serde_json::Value) {
        let text = serde_json::to_string_pretty(value).unwrap_or_default();
        let _ = writeln!(io::stdout(), "{text}");
    }

    pub async fn run(&self, check: bool) -> Result<()> {
        let started = SystemTime::now();
        let program = std::env::current_exe().map_err(failed)?;
        let mut only_update = if check {
            None
        } else {
            fs::create_dir_all(self.state_dir).map_err(failed)?;
            // why: an uninstall deletes this folder only if it holds this key, and `up` may never have run
            load_or_create_placeholder_key(&self.state_dir.join("redact-placeholder.key"))
                .map_err(failed)?;
            let mut options = fs::File::options();
            options.read(true).write(true).create(true).truncate(false);
            let lock = options.open(self.state_dir.join(LOCK)).map_err(failed)?;
            lock.try_lock().map_err(|_| {
                CliError::new(
                    E_INVALID_INPUT,
                    "another update is running",
                    "Wait until it is done, then run `tapekeep update --check`.",
                )
            })?;
            Some(lock)
        };
        let installed = Installed::read(program)?;
        let latest = newest(self.config_dir, &installed.program)?;
        let is_newer =
            latest > installed.version || (latest == installed.version && !installed.is_complete);
        let last = LastUpdate::read(self.state_dir);
        let went_back = is_newer && last.went_back(&installed.version, &latest);
        let installs = is_newer && !check && !(went_back && self.in_service);
        let left_out = format!(
            "Automatic updates leave v{latest} out, because you went back to v{}. They go on with the next version.",
            installed.version
        );
        let mut records_again = false;
        // why: an old signed list could otherwise bring back a version with a known fault
        if latest < installed.version {
            self.say(&format!(
                "You have v{}, and the download server names the older v{latest}. Nothing was changed.",
                installed.version
            ));
        } else if !is_newer {
            self.say(&format!(
                "v{latest} is the newest version, and you have it."
            ));
        } else if check {
            self.say(&format!(
                "v{latest} is available, you have v{}. `tapekeep update` installs it.",
                installed.version
            ));
            self.say(&whats_new(&latest));
            if went_back {
                self.say(&left_out);
            }
        } else if installs {
            records_again = self.install_and_record(&installed, &latest).await?;
            self.say(&whats_new(&latest));
        } else if !last.is_said {
            self.say(&left_out);
            if let Some(version) = &last.version {
                LastUpdate::write(self.state_dir, version, true);
            }
        }
        // why: a list that a cache serves late names an older version, and must not erase the one somebody left
        let is_known = last.version.as_ref().is_some_and(|last| *last > latest);
        if installs || (!check && latest == installed.version && !is_known) {
            LastUpdate::write(self.state_dir, &latest, false);
        }
        let mut restarted = false;
        if let Some(lock) = &mut only_update {
            restarted = self
                .restart_server(&installed, &latest, started, lock)
                .await?;
            self.say_if_service_is_old();
        }
        if self.json {
            self.print_json(&serde_json::json!({
                "installed": format!("v{}", if installs { &latest } else { &installed.version }),
                "latest": format!("v{latest}"),
                "newer": is_newer,
                "updated": installs,
                "server_restarted": restarted,
                "watcher_restarted": records_again,
            }));
        }
        Ok(())
    }

    // why: Windows can't replace a program that runs, and an old recorder would go on beside the new server
    async fn install_and_record(&self, installed: &Installed, latest: &Version) -> Result<bool> {
        // why: an automatic update is a child of the recorder, which starts itself again
        let running = match self.in_service {
            true => None,
            false => detached(self.state_dir).await?,
        };
        let Some(watcher) = running else {
            return self.install(installed, latest).map(|()| false);
        };
        // why: Ctrl+C ends the download, and must not end this program before it records again
        let interrupted = tokio::spawn(told_to_stop());
        tokio::task::yield_now().await;
        stop_detached(self.state_dir).await?;
        let done = self.install(installed, latest);
        let started = start_detached(
            &installed.program,
            self.config_dir,
            self.state_dir,
            watcher.every,
        )
        .await;
        if interrupted.is_finished() {
            std::process::exit(130);
        }
        tokio::spawn(async move {
            let _ = interrupted.await;
            std::process::exit(130);
        });
        match (done, started) {
            (Err(e), Err(not_started)) => {
                self.say(&not_started.message);
                Err(e)
            }
            (Err(e), Ok(_)) | (Ok(()), Err(e)) => Err(e),
            (Ok(()), Ok(_)) => {
                self.say("The recording in the background goes on with the new version.");
                Ok(true)
            }
        }
    }

    fn install(&self, installed: &Installed, latest: &Version) -> Result<()> {
        let flag = if cfg!(windows) {
            "-UpdateTo"
        } else {
            "--update-to"
        };
        let done = run_installer(
            self.config_dir,
            &installed.program,
            [flag, &format!("v{latest}")],
            !self.json,
        )?;
        if done.status.success() {
            return Ok(());
        }
        let is_whole = Installed::read(installed.program.clone())
            .is_ok_and(|now| now.is_complete && now.version == installed.version);
        Err(CliError::new(
            E_INTERNAL,
            format!("the update to v{latest} failed: {}", said(&done)),
            if is_whole {
                format!("You still have v{}, unchanged.", installed.version)
            } else {
                "Run `tapekeep update` again to finish it.".into()
            },
        ))
    }

    async fn restart_server(
        &self,
        installed: &Installed,
        latest: &Version,
        started: SystemTime,
        lock: &mut fs::File,
    ) -> Result<bool> {
        let cfg = load_config(self.config_dir).map_err(map_anyhow_error)?;
        let default_db = self.state_dir.join("local-archive.db");
        let db = cfg.local_archive.as_deref().unwrap_or(&default_db);
        let daemon = daemon_beside(&installed.program);
        let (Some(on_disk), true) = (sha256_of(&daemon), db.exists()) else {
            return Ok(false);
        };
        let http = build_pinned_client().map_err(map_anyhow_error)?;
        let _only_up = lock_the_start(self.state_dir).map_err(failed)?;
        let stopped = stopped_server(lock);
        let running = running_program(&http, db).await;
        if running.as_ref().is_some_and(|(_, runs)| *runs == on_disk) {
            note_stopped_server(lock, "").map_err(failed)?;
            return Ok(false);
        }
        let own = running.map(|(own, _)| own);
        let Some((started_by, port)) = own.map(|o| (o.started_by, o.address.port())).or(stopped)
        else {
            return Ok(false);
        };
        let note = |by: &str| format!("{by} {port}\n");
        let done = match (started_by, own) {
            (StartedBy::Service, _) => {
                note_stopped_server(lock, &note(StartedBy::SERVICE)).map_err(failed)?;
                self.restart_service(&http, db, &on_disk).await
            }
            (StartedBy::Up, _) if !self.in_service => {
                note_stopped_server(lock, &note(StartedBy::UP)).map_err(failed)?;
                self.start_again(&http, own, port, db, &daemon, &cfg).await
            }
            (_, None) => return Ok(false),
            (_, Some(own)) => {
                self.say(&format!(
                    "The server at http://{} still runs the old version. {}",
                    own.address,
                    if own.started_by == StartedBy::Up {
                        "`tapekeep update` restarts it."
                    } else {
                        "If you started `tapekeepd` yourself, restart it the same way. Otherwise run `tapekeep down` and then `tapekeep up`."
                    }
                ));
                return Ok(false);
            }
        };
        match done {
            Ok(()) => {
                note_stopped_server(lock, "").map_err(failed)?;
                self.say(&format!(
                    "The server runs again at http://127.0.0.1:{port} with the new version."
                ));
                Ok(true)
            }
            Err(e) => Err(self.how_to_go_back(&e, installed, latest, db, started)),
        }
    }

    async fn start_again(
        &self,
        http: &Client,
        own: Option<OwnServer>,
        port: u16,
        db: &Path,
        daemon: &Path,
        cfg: &ClientConfig,
    ) -> anyhow::Result<()> {
        if let Some(own) = own
            && !stop(own, db).await
        {
            anyhow::bail!("the old one (process {}) did not stop", own.pid);
        }
        let places = Places {
            config_dir: self.config_dir,
            db_path: db,
            saved_url: cfg.url_of_archive(db),
            command: UP,
        };
        // why: a server that stops gives up its archive before its port
        places.refuse_stranger(http, port).await?;
        let start = Start {
            places: &places,
            daemon_bin: daemon,
            log_path: &self.state_dir.join("tapekeepd.log"),
            port,
        };
        start.run(http).await.map(|_| ())
    }

    async fn restart_service(&self, http: &Client, db: &Path, on_disk: &str) -> anyhow::Result<()> {
        let unit = installed_user_service_paths(self.config_dir)
            .into_iter()
            .find(|unit| !unit.to_string_lossy().contains("watch"));
        let Some(unit) = unit else {
            anyhow::bail!("its service file is gone");
        };
        if service_manager::is_silent() {
            anyhow::bail!("your computer's service manager doesn't answer");
        }
        if cfg!(target_os = "macos") {
            for verb in ["unload", "load"] {
                let args = [OsStr::new(verb), OsStr::new("-w"), unit.as_os_str()];
                still_working(service_manager::ask(&args))?;
            }
        } else {
            let name = unit.file_name().unwrap_or_default();
            // why: systemd refuses a service that was started five times within ten seconds
            still_working(service_manager::ask(&[OsStr::new("reset-failed"), name]))?;
            let done = still_working(service_manager::ask(&[OsStr::new("restart"), name]))?;
            if let Some(done) = done
                && !done.status.success()
            {
                anyhow::bail!("{}", said(&done));
            }
        }
        let end = Instant::now() + SERVICE_WAIT;
        while Instant::now() < end {
            if let Some((_, runs)) = running_program(http, db).await
                && runs == on_disk
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!(
            "its service did not answer within {} seconds; with a big archive the upgrade can take minutes, and `tapekeep stats` works as soon as it is done",
            SERVICE_WAIT.as_secs()
        )
    }

    fn how_to_go_back(
        &self,
        why: &anyhow::Error,
        installed: &Installed,
        latest: &Version,
        db: &Path,
        started: SystemTime,
    ) -> CliError {
        let mut steps = vec!["tapekeep down".to_string()];
        if *latest > installed.version {
            let dir = installed.program.parent().unwrap_or(Path::new("."));
            let dir = dir.display().to_string();
            let dir = match cfg!(windows) {
                true => format!("'{}'", dir.replace('\'', "''")),
                false => quoting::command(&[&dir]),
            };
            steps.push(install_command(&format!(
                " --version v{} --bin-dir {dir}",
                installed.version
            )));
        }
        if let Some(copy) = copy_made_since(db, started) {
            let [db, copy] = [db, &copy].map(|path| path.display().to_string());
            steps.push(quoting::command(&[
                "tapekeepd",
                "--db",
                &db,
                "restore",
                &copy,
            ]));
        }
        steps.push(UP.into());
        CliError::new(
            E_SERVER_UNREACHABLE,
            format!("v{latest} is installed, but its server did not start: {why:#}"),
            format!(
                "Try `{UP}` first. To go back to the version before, run these in order:\n  {}",
                steps.join("\n  ")
            ),
        )
    }
}

// why: a server may need longer to stop than the service manager's time limit, and then it starts all the same
fn still_working(asked: io::Result<Output>) -> io::Result<Option<Output>> {
    match asked {
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(None),
        asked => asked.map(Some),
    }
}

fn copy_made_since(db: &Path, started: SystemTime) -> Option<PathBuf> {
    let start = format!("{}.pre-v", db.file_name()?.to_string_lossy());
    let is_new_copy = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let made = fs::metadata(path).and_then(|m| m.modified());
        name.starts_with(&start) && name.ends_with(".bak") && made.is_ok_and(|made| made >= started)
    };
    let files = fs::read_dir(db.parent()?).ok()?;
    files.flatten().map(|f| f.path()).find(is_new_copy)
}

type Stamp = (u64, Option<SystemTime>);

fn stamp(program: &Path) -> Option<Stamp> {
    let file = fs::metadata(program).ok()?;
    Some((file.len(), file.modified().ok()))
}

pub(crate) struct Watcher<'a> {
    config_dir: &'a Path,
    state_dir: &'a Path,
    program: PathBuf,
    started_as: Option<Stamp>,
    runs_as: StartedBy,
    is_updated: bool,
    update: Option<Child>,
}

impl Drop for Watcher<'_> {
    fn drop(&mut self) {
        if let Some(mut update) = self.update.take() {
            end_family(update.id(), "TERM");
            let _ = update.wait();
        }
    }
}

impl<'a> Watcher<'a> {
    pub fn new(config_dir: &'a Path, state_dir: &'a Path) -> Self {
        let program = std::env::current_exe().unwrap_or_default();
        Self {
            config_dir,
            state_dir,
            started_as: stamp(&program),
            program,
            runs_as: StartedBy::of_this_process(),
            is_updated: false,
            update: None,
        }
    }

    pub fn go_on(&mut self, cfg: &ClientConfig) -> bool {
        // why: collecting goes on beside a slow download, and the new version starts only when the update is done
        if let Some(update) = &mut self.update {
            if matches!(update.try_wait(), Ok(None)) {
                return true;
            }
            self.update = None;
        } else if self.runs_as != StartedBy::Hand && cfg.auto_update && self.is_due() {
            self.start_update();
            return true;
        }
        let now = stamp(&self.program);
        if self.is_updated || now.is_none() || now == self.started_as {
            return true;
        }
        self.is_updated = true;
        if self.runs_as == StartedBy::Hand {
            first_run::say(
                "\nTapekeep was updated. This window still runs the old version: press Ctrl+C and start it again.",
            );
        }
        self.runs_as == StartedBy::Hand
    }

    pub fn restart_if_updated(&self, registered: Option<Registered>) -> io::Result<()> {
        if !self.is_updated || self.runs_as == StartedBy::Hand {
            return Ok(());
        }
        eprintln!("tapekeep watch: Tapekeep was updated, starting again with the new version");
        if self.runs_as == StartedBy::Service {
            std::process::exit(RESTART_ME);
        }
        let mut again = Command::new(&self.program);
        again.args(std::env::args_os().skip(1));
        #[cfg(unix)]
        {
            again.env_remove(crate::background::REPLACING_PID);
            drop(registered);
            Err(std::os::unix::process::CommandExt::exec(&mut again))
        }
        #[cfg(not(unix))]
        {
            outlive_ctrl_c(&mut again);
            // why: tell the replacement watcher which predecessor pid is intentionally handing off `watcher.lock`
            again.env(
                crate::background::REPLACING_PID,
                std::process::id().to_string(),
            );
            let started = again.spawn();
            // why: `down` must find one of the two at any moment, so the new one is up before this one lets go
            std::thread::sleep(Duration::from_secs(1));
            drop(registered);
            started.map(|_| ())
        }
    }

    fn is_due(&self) -> bool {
        let last = fs::metadata(self.state_dir.join(LAST_CHECK)).and_then(|m| m.modified());
        last.map_or(true, |last| {
            last.elapsed().map_or(true, |ago| ago > ONE_DAY)
        })
    }

    fn start_update(&mut self) {
        // why: noted before the try, so a download server that is down is asked once a day too
        if fs::write(self.state_dir.join(LAST_CHECK), "").is_err() {
            return;
        }
        let mut update = Command::new(&self.program);
        outlive_ctrl_c(&mut update);
        update
            .arg("--config-dir")
            .arg(self.config_dir)
            .arg("--state-dir")
            .arg(self.state_dir)
            .args(["update", "--in-service"])
            .env_remove(STARTED_BY)
            .stdin(Stdio::null());
        match update.spawn() {
            Ok(child) => self.update = Some(child),
            Err(e) => eprintln!("tapekeep watch: could not look for an update: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_ordered_with_their_previews() {
        let order = [
            "v0.9.0",
            "v1.0.0-rc.1",
            "v1.0.0-rc.2",
            "v1.0.0-rc.10",
            "v1.0.0",
            "v1.0.1",
            "v1.10.0",
        ];
        for pair in order.windows(2) {
            assert!(parse_version(pair[0]).unwrap() < parse_version(pair[1]).unwrap());
        }
        for wrong in ["", "latest", "1.0.0", "v1", "v1.0.0; rm"] {
            assert!(parse_version(wrong).is_none(), "{wrong}");
        }
    }
}
