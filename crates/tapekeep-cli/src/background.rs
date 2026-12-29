use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tapekeep_schema::E_SERVICE_UNAVAILABLE;
use tapekeep_schema::own_server::{Life, life};

use crate::onboarding::CliError;
use crate::{ClientConfig, E_INTERNAL, system_user_name};

// why: only the lock tells the truth, a service can be installed and still not run
pub(crate) fn is_recording(state_dir: &Path) -> Option<bool> {
    match File::open(state_dir.join("collector.lock")) {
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
    let (open, service) = match is_team(cfg) {
        true => ("tapekeep watch", "tapekeep service install --enable"),
        false => ("tapekeep up", "tapekeep up --background"),
    };
    match is_recording(state_dir) {
        Some(true) => "yes".into(),
        None => format!("unknown. It is certain while `{open}` is open"),
        Some(false) if cfg!(windows) => {
            format!("no. New chats are saved only while `{open}` is open")
        }
        Some(false) => {
            let needs = if cfg!(target_os = "macos") {
                ""
            } else {
                ", where systemd runs"
            };
            format!(
                "no. New chats are saved only while `{open}` is open, or in the background after `{service}`{needs}"
            )
        }
    }
}

pub(crate) fn after_the_start(is_enabled: bool, is_json: bool) -> Result<(), CliError> {
    if !is_enabled {
        return Err(CliError::new(
            E_SERVICE_UNAVAILABLE,
            "new chats are NOT recorded in the background here, because the service could not be started",
            "Run `tapekeep up` and keep it open. What is written while it is closed is saved the next time it runs. Your archive stays open until `tapekeep down`.",
        ));
    }
    if !is_json && stops_at_logout() {
        println!(
            "\nWhen you log out of this computer, the recording stops until you log in again. To keep it running: loginctl enable-linger"
        );
    }
    Ok(())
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
                    "Tapekeep was uninstalled, so this window stops. Nothing is recorded any more",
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
