use std::io::{BufRead, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use url::Url;

use crate::local_server::DEFAULT_PORT;
use crate::onboarding::CliError;
use crate::own_server::own_server;
use crate::{
    Client, ClientConfig, E_INVALID_INPUT, PROTOCOL_HEADER, PROTOCOL_VERSION, map_anyhow_error,
    quoting, resolve_tapekeepd_bin,
};

const COUNT_LIMIT: Duration = Duration::from_secs(5);

// why: `connect` drops the token of the archive on this computer, and only that one can count its sessions
pub(crate) struct OldArchive {
    pub db: PathBuf,
    pub port: u16,
    read_token: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct OlderSessions {
    archive: PathBuf,
    count: Option<u64>,
    url: String,
    start_command: Option<String>,
}

impl OldArchive {
    pub fn of(cfg: &ClientConfig, state_dir: &Path) -> Option<Self> {
        let db = match &cfg.local_archive {
            Some(db) => db.clone(),
            // why: somebody who lost the settings still worked alone when an archive is here
            None if cfg.server_url.is_none() || cfg.is_unnamed_local_archive() => {
                usual_archive(state_dir)
            }
            None => return None,
        };
        let url = cfg.server_url.as_deref().and_then(|u| Url::parse(u).ok());
        db.exists().then(|| Self {
            db,
            port: url.and_then(|url| url.port()).unwrap_or(DEFAULT_PORT),
            read_token: cfg.read_token.clone(),
        })
    }

    pub fn left_by(before: &ClientConfig, now: &ClientConfig, state_dir: &Path) -> Option<Self> {
        let is_still_used = Self::of(now, state_dir).is_some();
        Self::of(before, state_dir).filter(|_| !is_still_used)
    }

    pub fn left_for_a_team(cfg: &ClientConfig) -> Option<Self> {
        let db = cfg.older_archive.clone().filter(|db| db.exists())?;
        let team = Url::parse(team_of(cfg)?).ok()?;
        let mut port = cfg.older_port.unwrap_or(DEFAULT_PORT);
        // why: a tunnel can give the team's server the port that the old archive had
        if is_on_this_computer(&team) && team.port_or_known_default() == Some(port) {
            port += 1;
        }
        Some(Self {
            db,
            port,
            read_token: None,
        })
    }

    pub async fn look(&self, http: &Client) -> Option<OlderSessions> {
        let server = own_server(http, &self.db).await.map(|own| own.address);
        let count = match (server, &self.read_token) {
            (Some(address), Some(token)) => count_sessions(http, address, token).await,
            _ => None,
        };
        let address = server.unwrap_or_else(|| (Ipv4Addr::LOCALHOST, self.port).into());
        (count != Some(0)).then(|| OlderSessions {
            archive: self.db.clone(),
            count,
            url: format!("http://{address}/sessions"),
            start_command: server.is_none().then(|| self.how_to_start(address)),
        })
    }

    fn how_to_start(&self, address: SocketAddr) -> String {
        quoting::command(&[
            &resolve_tapekeepd_bin(None).to_string_lossy(),
            "--db",
            &self.db.to_string_lossy(),
            "serve",
            "--listen",
            &address.to_string(),
        ])
    }
}

impl OlderSessions {
    pub fn how_to_look(&self) -> String {
        match &self.start_command {
            Some(start) => format!("run this and open {}\n  {start}", self.url),
            None => format!("open {}", self.url),
        }
    }

    pub fn stays_here(&self, what_goes: &str) -> String {
        let first = match self.count {
            Some(1) => "1 older session stays on this computer. Your team can't see it.".into(),
            Some(n) => {
                format!("Your {n} older sessions stay on this computer. Your team can't see them.")
            }
            None => "Your older sessions stay on this computer. Your team can't see them.".into(),
        };
        let look = self.how_to_look();
        format!(
            "{first}\n\
             {what_goes}\n\
             To look at the old ones, {look}\n\
             Don't run `tapekeep up` for that: it stops sending to your team."
        )
    }
}

pub(crate) fn usual_archive(state_dir: &Path) -> PathBuf {
    state_dir.join("local-archive.db")
}

fn is_on_this_computer(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub(crate) fn what_goes_to(cfg: &ClientConfig, team: &str) -> String {
    let repos = &cfg.allowed_repos;
    if cfg.capture_all_repos {
        format!(
            "From now on, new messages go to {team}. A chat that is open now is split: its beginning stays here."
        )
    } else if repos.is_empty() {
        format!("Nothing goes to {team} until you name a repo with `--allow-repo`.")
    } else {
        format!(
            "From now on, new messages from {} go to {team}, and nothing from other repos. A chat that is open now is split: its beginning stays here.",
            repos.join(", ")
        )
    }
}

pub(crate) fn command_to_leave(cfg: &ClientConfig, state_dir: &Path, db: Option<&Path>) -> String {
    let mut command = vec!["tapekeep", "up", "--leave-team"];
    let db = db.or(cfg.older_archive.as_deref());
    let db = db.filter(|db| *db != usual_archive(state_dir));
    let db = db.map(Path::to_string_lossy);
    if let Some(db) = &db {
        command.extend(["--db", db]);
    }
    quoting::command(&command)
}

async fn count_sessions(http: &Client, address: SocketAddr, token: &str) -> Option<u64> {
    let request = http
        .get(format!("http://{address}/v1/session-counts"))
        .bearer_auth(token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .timeout(COUNT_LIMIT);
    let answer = request.send().await.ok()?.error_for_status().ok()?;
    let counts: serde_json::Value = answer.json().await.ok()?;
    counts["main"]["total"].as_u64()
}

pub(crate) fn team_of(cfg: &ClientConfig) -> Option<&str> {
    let has_token = cfg.token.as_deref().is_some_and(|t| !t.trim().is_empty());
    let is_local = cfg.local_archive.is_some() || cfg.is_unnamed_local_archive();
    cfg.server_url.as_deref().filter(|_| has_token && !is_local)
}

pub(crate) fn is_yes(
    question: &str,
    keyboard: &mut dyn BufRead,
    screen: &mut dyn Write,
) -> Result<bool, CliError> {
    let mut answer = String::new();
    write!(screen, "{question}")
        .and_then(|()| screen.flush())
        .and_then(|()| keyboard.read_line(&mut answer))
        .map_err(map_anyhow_error)?;
    let answer = answer.trim().to_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes"))
}

pub(crate) fn may_leave_team(
    cfg: &ClientConfig,
    leave: &str,
    is_told_to: bool,
    keyboard: Option<&mut dyn BufRead>,
    screen: &mut dyn Write,
) -> Result<bool, CliError> {
    let Some(team) = team_of(cfg) else {
        return Ok(true);
    };
    let what = format!(
        "This stops sending to {team}. New messages stay on this computer. To go back, run `tapekeep connect` with your team's tokens."
    );
    if is_told_to {
        eprintln!("{what}");
        return Ok(true);
    }
    let Some(keyboard) = keyboard else {
        return Err(CliError::new(
            E_INVALID_INPUT,
            what,
            format!("Nothing has changed yet. If you want this, run `{leave}`."),
        ));
    };
    let question = format!("{what}\nStop sending to your team? [y/N] ");
    let is_yes = is_yes(&question, keyboard, screen)?;
    if !is_yes {
        let _ = writeln!(
            screen,
            "Nothing has changed. New messages still go to {team}."
        );
    }
    Ok(is_yes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_a_team() -> ClientConfig {
        ClientConfig {
            server_url: Some("https://traces.example.com".into()),
            token: Some("tk_ing_team".into()),
            ..ClientConfig::default()
        }
    }

    fn answer(cfg: &ClientConfig, typed: &str) -> (bool, String) {
        let mut screen = Vec::new();
        let may = may_leave_team(cfg, "", false, Some(&mut typed.as_bytes()), &mut screen);
        (may.unwrap(), String::from_utf8(screen).unwrap())
    }

    #[test]
    fn only_a_clear_yes_leaves_the_team() {
        for (typed, leaves) in [
            ("\n", false),
            ("", false),
            ("n\n", false),
            ("what?\n", false),
            ("y\n", true),
            ("YES\r\n", true),
        ] {
            let (may, screen) = answer(&in_a_team(), typed);
            assert_eq!(may, leaves, "{typed:?}");
            assert!(screen.starts_with("This stops sending to https://traces.example.com. "));
            assert_eq!(screen.contains("Nothing has changed."), !leaves);
        }
    }

    #[test]
    fn nobody_is_asked_without_a_team() {
        let mut only_reads = in_a_team();
        only_reads.token = None;
        let mut local = in_a_team();
        local.local_archive = Some("/data/a.db".into());
        for cfg in [ClientConfig::default(), only_reads, local] {
            assert_eq!(answer(&cfg, "\n"), (true, String::new()));
        }
    }
}
