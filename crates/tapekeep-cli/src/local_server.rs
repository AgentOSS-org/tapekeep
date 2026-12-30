use std::fs::{self, File, TryLockError};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tapekeep_schema::own_server::{Life, STARTED_BY, ServerFile, StartedBy, life};
use tapekeep_schema::{UPGRADE_LOCK, UPGRADE_NOTICE};

use crate::first_run;
use crate::onboarding::CliError;
use crate::own_server::{
    OwnServer, is_address_taken, is_taken, own_server, read_health, running_program,
};
use crate::quoting::{plist_string, systemd_word};
use crate::uninstall::sha256_of;
use crate::{
    Client, E_INVALID_INPUT, Url, installed_user_service_paths, log_since, other_server_error,
    outlive_ctrl_c, service_manager, stop_services,
};

pub(crate) const DEFAULT_PORT: u16 = 7620;
pub(crate) const UP: &str = "tapekeep up";
pub(crate) const INSTALL: &str = "tapekeep service install --enable --with-local-daemon";
const START_LIMIT: Duration = Duration::from_secs(60);
const START_NOTICE: Duration = Duration::from_secs(5);
const NAME_LIMIT: Duration = Duration::from_secs(5);
const NAMELESS_WAIT: Duration = Duration::from_secs(1);
const SERVICE_WAIT: Duration = Duration::from_millis(500);
const STOP_LIMIT: Duration = Duration::from_secs(10);
const STOP_WAIT: Duration = Duration::from_millis(100);
const LAST_MOMENT: Duration = Duration::from_secs(2);
const HEALTH_WAIT: Duration = Duration::from_secs(3);
const UPGRADING: &str = "The archive is being upgraded, this can take a few minutes. The server answers when that is finished.";

pub(crate) struct Places<'a> {
    pub config_dir: &'a Path,
    pub db_path: &'a Path,
    pub saved_url: Option<&'a str>,
    pub command: &'a str,
}

impl Places<'_> {
    pub async fn running(&self, http: &Client) -> Option<OwnServer> {
        own_server(http, self.db_path).await
    }

    fn started_at_login(&self) -> Option<(PathBuf, u16)> {
        let in_unit = format!("--db {} serve", systemd_word(self.db_path));
        let in_plist = plist_string(self.db_path);
        installed_user_service_paths(self.config_dir)
            .into_iter()
            .find_map(|path| {
                let text = fs::read_to_string(&path).ok()?;
                if !text.contains(&in_unit) && !text.contains(&in_plist) {
                    return None;
                }
                let (_, listen) = text.split_once("127.0.0.1:")?;
                let end = listen.find(|c: char| !c.is_ascii_digit());
                let port = listen.get(..end.unwrap_or(listen.len()))?.parse().ok()?;
                Some((path, port))
            })
    }

    pub async fn known_port(&self, http: &Client) -> Option<u16> {
        let saved = self.saved_url.and_then(|u| Url::parse(u).ok());
        let running = self.running(http).await.map(|own| own.address.port());
        running
            .or_else(|| saved.and_then(|u| u.port_or_known_default()))
            .or_else(|| self.started_at_login().map(|(_, port)| port))
            .or_else(|| ServerFile::read(self.db_path).map(|file| file.address.port()))
    }

    // why: a unit with the old port would start a second server at the next login
    pub fn starts_elsewhere_at_login(&self, port: u16) -> bool {
        self.started_at_login().is_some_and(|(_, old)| old != port)
    }

    pub fn starts_at_login(&self) -> bool {
        self.started_at_login().is_some()
    }

    // why: Ctrl+C leaves the server running, so after an update the old program would go on answering
    pub async fn stop_outdated(
        &self,
        http: &Client,
        port: u16,
        daemon_bin: &Path,
    ) -> Result<Option<StartedBy>, CliError> {
        let Some(on_disk) = sha256_of(&in_path(daemon_bin)) else {
            return Ok(None);
        };
        let Some((own, runs)) = running_program(http, self.db_path).await else {
            return Ok(None);
        };
        // why: a server without a hash is older than the hash itself
        if !own.is_on(port) || runs == on_disk {
            return Ok(None);
        }
        if own.started_by == StartedBy::Service
            && let Some((unit, _)) = self.started_at_login()
        {
            stop_services(vec![unit]);
        }
        if !stop(own, self.db_path).await {
            return Err(CliError::new(
                E_INVALID_INPUT,
                format!(
                    "the server at http://{} runs another version of `tapekeepd`, and it did not stop",
                    own.address
                ),
                format!(
                    "End that `tapekeepd` (process {}) and run `{}` again.",
                    own.pid, self.command
                ),
            ));
        }
        // why: a server that stops gives up its archive before its port
        self.refuse_stranger(http, port).await?;
        Ok(Some(own.started_by))
    }

    // why: the answer only words the message; what answers is never sent a token
    pub async fn refuse_stranger(&self, http: &Client, port: u16) -> Result<(), CliError> {
        let is_ours = async || self.running(http).await.is_some_and(|own| own.is_on(port));
        let url = format!("http://127.0.0.1:{port}/healthz");
        let began = Instant::now();
        loop {
            if !is_taken(port) || is_ours().await {
                return Ok(());
            }
            let answer = http.get(&url).timeout(HEALTH_WAIT).send().await.ok();
            // why: a server that is just closing its port gives no answer
            let is_silent = answer.is_none();
            let health = match answer {
                Some(resp) => read_health(resp).await.unwrap_or_default(),
                None => serde_json::Value::Null,
            };
            if !is_taken(port) || is_ours().await {
                return Ok(());
            }
            let file = ServerFile::read(self.db_path);
            let is_running = life(self.db_path) == Life::Running;
            // why: a server of this archive that stops gives up its name first, then the archive, then the port
            let patience = match &file {
                None if is_running => STOP_LIMIT,
                Some(file) if is_running && file.address.port() == port => Duration::ZERO,
                _ if is_silent || is_lasting_server(&health) => LAST_MOMENT,
                _ => Duration::ZERO,
            };
            if began.elapsed() < patience {
                tokio::time::sleep(STOP_WAIT).await;
                continue;
            }
            return Err(match file {
                None if is_running => self.has_no_name(),
                Some(file) if is_running && file.address.port() == port => {
                    self.does_not(file.pid, file.address, "answer")
                }
                _ => {
                    let free = (port..=u16::MAX).skip(1).find(|p| !is_taken(*p));
                    other_server_error(port, free.unwrap_or(DEFAULT_PORT), &health, self.command)
                }
            });
        }
    }

    fn does_not(&self, pid: u32, address: SocketAddr, what: &str) -> CliError {
        CliError::new(
            E_INVALID_INPUT,
            format!("this archive already has a server at http://{address}, and it did not {what}"),
            format!(
                "End that `tapekeepd` (process {pid}) and run this again, or keep its address: `{} --port {}`.",
                self.command,
                address.port()
            ),
        )
    }

    fn has_no_name(&self) -> CliError {
        let path = ServerFile::path(self.db_path).unwrap_or_default();
        CliError::new(
            E_INVALID_INPUT,
            format!(
                "this archive already has a server, but {} does not say which one",
                path.display()
            ),
            format!("End that `tapekeepd` and run `{}` again.", self.command),
        )
    }

    pub async fn move_to(&self, http: &Client, port: u16) -> Result<Option<SocketAddr>, CliError> {
        self.refuse_stranger(http, port).await?;
        let old = self.running(http).await.filter(|own| !own.is_on(port));
        if let Some((unit, unit_port)) = self.started_at_login()
            && unit_port != port
        {
            stop_services(vec![unit]);
        }
        let old = match old {
            Some(old) => old,
            // why: a server that is just starting or stopping holds the archive but proves nothing yet
            None => match self.settled(http).await? {
                Some(own) if !own.is_on(port) => own,
                _ => return Ok(None),
            },
        };
        if !stop(old, self.db_path).await {
            return Err(self.does_not(old.pid, old.address, "stop"));
        }
        Ok(Some(old.address))
    }

    async fn settled(&self, http: &Client) -> Result<Option<OwnServer>, CliError> {
        let mut end = Instant::now() + STOP_LIMIT;
        let mut upgrading = false;
        while life(self.db_path) == Life::Running {
            let own = self.running(http).await;
            if own.is_some() {
                return Ok(own);
            }
            // why: a server holds the archive during its upgrade too, and that can take minutes
            if is_upgrading(self.db_path) {
                if !upgrading {
                    first_run::say(UPGRADING);
                    upgrading = true;
                }
                end = Instant::now() + STOP_LIMIT;
            }
            if Instant::now() > end {
                return Err(match ServerFile::read(self.db_path) {
                    Some(file) => self.does_not(file.pid, file.address, "answer"),
                    None => self.has_no_name(),
                });
            }
            tokio::time::sleep(STOP_WAIT).await;
        }
        Ok(None)
    }

    // why: the service cannot take a port that a server started by hand still holds
    pub async fn hand_over_to_service(&self, http: &Client) -> Option<StartedBy> {
        let own = self.running(http).await;
        let own = own.filter(|own| own.started_by != StartedBy::Service)?;
        stop(own, self.db_path).await;
        Some(own.started_by)
    }
}

// why: without a `tapekeepd` beside `tapekeep`, only its name is known and the system looks it up in PATH
fn in_path(program: &Path) -> PathBuf {
    let is_name = program.components().count() == 1;
    let path = std::env::var_os("PATH").filter(|_| is_name);
    path.iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(program))
        .find(|file| file.is_file())
        .unwrap_or_else(|| program.to_path_buf())
}

pub(crate) fn restarted(started_by: StartedBy) -> &'static str {
    match started_by {
        StartedBy::Hand => {
            "Restarted tapekeepd to match this version of Tapekeep. Options you gave it yourself no longer apply."
        }
        _ => "Restarted tapekeepd to match this version of Tapekeep.",
    }
}

fn is_lasting_server(health: &serde_json::Value) -> bool {
    let field = |name: &str| health[name].as_str().unwrap_or_default();
    field("service") == "tapekeepd" && !field("backend").ends_with("-demo")
}

// why: a server that the login service just stopped is gone already, and its number may be reused
pub(crate) async fn stop(own: OwnServer, db: &Path) -> bool {
    let is_there = || match life(db) {
        Life::Running => true,
        Life::Stopped => false,
        Life::Unknown => is_address_taken(own.address),
    };
    if is_there() && ServerFile::read(db).is_some_and(|file| file.pid == own.pid) {
        end_process(own.pid);
    }
    let end = Instant::now() + STOP_LIMIT;
    while is_there() && Instant::now() < end {
        tokio::time::sleep(STOP_WAIT).await;
    }
    // why: Windows gives a program's file free a moment after everything else, and uninstall deletes it next
    if cfg!(windows) {
        tokio::time::sleep(STOP_WAIT * 3).await;
    }
    !is_there()
}

pub(crate) struct Start<'a> {
    pub places: &'a Places<'a>,
    pub daemon_bin: &'a Path,
    pub log_path: &'a Path,
    pub port: u16,
}

impl Start<'_> {
    fn spawn(&self, log: &fs::File) -> anyhow::Result<Child> {
        let mut daemon = Command::new(self.daemon_bin);
        outlive_ctrl_c(&mut daemon);
        daemon
            .arg("--db")
            .arg(self.places.db_path)
            .args(["serve", "--listen", &format!("127.0.0.1:{}", self.port)])
            .env(STARTED_BY, StartedBy::UP)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log.try_clone()?))
            .spawn()
            .with_context(|| format!("spawn {}", self.daemon_bin.display()))
    }

    pub async fn run(&self, http: &Client) -> anyhow::Result<u32> {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path)
            .with_context(|| format!("open {}", self.log_path.display()))?;
        let mut log_start = log.metadata()?.len();
        let mut child = self.spawn(&log)?;
        let mut patience = Patience::new();
        let mut upgrading = false;
        loop {
            let has_ended = child.try_wait()?.is_some();
            if let Some(own) = self.places.running(http).await
                && own.is_on(self.port)
            {
                if upgrading {
                    first_run::say("The archive is upgraded.");
                }
                return Ok(own.pid);
            }
            // why: an interrupted `up` can leave a server that was still starting until now
            if has_ended && life(self.places.db_path) == Life::Running {
                if let Some(old) = self.places.move_to(http, self.port).await? {
                    first_run::tell(&moved(old, self.port));
                    log_start = log.metadata()?.len();
                    child = self.spawn(&log)?;
                    patience = Patience::new();
                }
                continue;
            }
            let said = log_since(self.log_path, log_start);
            if !upgrading && let Some(notice) = said.lines().find(|l| l.starts_with(UPGRADE_NOTICE))
            {
                first_run::say(notice);
                upgrading = true;
            }
            // why: a big archive is copied before its upgrade, which takes minutes
            let given_up = has_ended
                || (!upgrading && patience.is_over(http, self.places.db_path, self.port).await);
            if given_up && upgrading {
                bail!("the archive was not upgraded:\n{}", said.trim());
            }
            if given_up {
                if !has_ended {
                    give_up_on(&mut child);
                }
                let said = match said.trim() {
                    "" => format!("It wrote nothing to {}.", self.log_path.display()),
                    said => said.into(),
                };
                let what = if has_ended {
                    "did not start correctly"
                } else {
                    "was stopped, because it did not answer"
                };
                bail!(
                    "the local server {what} on http://127.0.0.1:{}\n{said}",
                    self.port
                );
            }
            tokio::time::sleep(STOP_WAIT).await;
        }
    }
}

// why: a server that `up` started but could not recognize must not stay behind
fn give_up_on(child: &mut Child) {
    end_process(child.id());
    let end = Instant::now() + STOP_LIMIT;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < end {
        std::thread::sleep(STOP_WAIT);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn end_process(pid: u32) {
    // why: small Linux images have no program `kill`
    #[cfg(unix)]
    tapekeep_schema::own_server::ask_to_stop(pid);
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

pub(crate) async fn stop_server_of(http: &Client, db: &Path) -> Result<Option<u32>, CliError> {
    match own_server(http, db).await {
        Some(own) if stop(own, db).await => return Ok(Some(own.pid)),
        None if life(db) != Life::Running => return Ok(None),
        _ => {}
    }
    let which = ServerFile::read(db).map_or_else(String::new, |f| format!(" (process {})", f.pid));
    Err(CliError::new(
        E_INVALID_INPUT,
        format!("could not stop the server of {}", db.display()),
        format!("Wait a moment and run this again, or end that `tapekeepd`{which} yourself."),
    ))
}

pub(crate) struct Patience {
    began: Instant,
    nameless_since: Option<Instant>,
    is_told: bool,
}

impl Patience {
    pub fn new() -> Self {
        Self {
            began: Instant::now(),
            nameless_since: None,
            is_told: false,
        }
    }

    pub async fn is_over(&mut self, http: &Client, db: &Path, port: u16) -> bool {
        let waited = self.began.elapsed();
        if waited > START_NOTICE && !self.is_told {
            first_run::say("The server is still starting. Waiting up to a minute for it.");
            self.is_told = true;
        }
        if !answers_without_a_name(http, db, port).await {
            self.nameless_since = None;
        } else if self.nameless_since.is_none() {
            self.nameless_since = Some(Instant::now());
        }
        waited > START_LIMIT
            || self
                .nameless_since
                .is_some_and(|t| t.elapsed() > NAME_LIMIT)
    }
}

// why: a server that could not write its file is ready, but nobody will ever recognize it
async fn answers_without_a_name(http: &Client, db: &Path, port: u16) -> bool {
    if life(db) != Life::Running || ServerFile::read(db).is_some() {
        return false;
    }
    let asked = http.get(format!("http://127.0.0.1:{port}/healthz"));
    asked.timeout(NAMELESS_WAIT).send().await.is_ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceStart {
    Up,
    Ended,
    Silent,
}

// why: a second server beside a service that is only slow would fight with it for the archive
pub(crate) async fn service_starts(
    http: &Client,
    db: &Path,
    port: u16,
    unit: &str,
) -> ServiceStart {
    let mut patience = Patience::new();
    let mut asked = Instant::now();
    let mut upgrading = false;
    loop {
        let own = own_server(http, db).await;
        if own.is_some_and(|own| own.is_on(port)) {
            if upgrading {
                first_run::say("The archive is upgraded.");
            }
            return ServiceStart::Up;
        }
        if asked.elapsed() > SERVICE_WAIT {
            if service_has_ended(unit) && life(db) != Life::Running {
                return ServiceStart::Ended;
            }
            asked = Instant::now();
        }
        if !upgrading && is_upgrading(db) {
            first_run::say(UPGRADING);
            upgrading = true;
        }
        if !upgrading && patience.is_over(http, db, port).await {
            return ServiceStart::Silent;
        }
        tokio::time::sleep(STOP_WAIT).await;
    }
}

fn is_upgrading(db: &Path) -> bool {
    let mut path = db.as_os_str().to_os_string();
    path.push(UPGRADE_LOCK);
    File::open(path).is_ok_and(|f| matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

// why: both systems start a failed service again after some seconds, and `launchctl load` can fail without saying so
pub(crate) fn service_has_ended(unit: &str) -> bool {
    if cfg!(target_os = "macos") {
        let label = unit.trim_end_matches(".plist");
        return service_manager::ask(&["list", label]).is_ok_and(|out| {
            let said = String::from_utf8_lossy(&out.stdout);
            !out.status.success() || launchctl_shows_an_end(&said)
        });
    }
    service_manager::ask(&["is-active", "--quiet", unit]).is_ok_and(|out| !out.status.success())
}

fn launchctl_shows_an_end(said: &str) -> bool {
    !said.contains("\"PID\"") && !said.contains("\"LastExitStatus\" = 0;")
}

pub(crate) fn moved(old: SocketAddr, port: u16) -> String {
    format!(
        "Moved the server from http://{old} to http://127.0.0.1:{port}. Tools you set up with the old address need the new one."
    )
}

pub(crate) fn needs_enable_to_move(old: u16, port: u16) -> CliError {
    CliError::new(
        E_INVALID_INPUT,
        format!(
            "this archive's server uses port {old}, and only a started service can move it to {port}"
        ),
        "Add `--enable` to move it now, or leave out `--port` to keep its address.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_service_has_ended_when_it_has_no_process_and_a_bad_exit() {
        let job = |lines: &str| format!("{{\n\t\"Label\" = \"org.example\";\n{lines}}};\n");
        let failed = "\t\"LastExitStatus\" = 256;\n";
        let fine = "\t\"LastExitStatus\" = 0;\n";
        let runs = "\t\"PID\" = 4711;\n";
        assert!(launchctl_shows_an_end(&job(failed)));
        assert!(!launchctl_shows_an_end(&job(fine)));
        assert!(!launchctl_shows_an_end(&job(&format!("{failed}{runs}"))));
    }
}
