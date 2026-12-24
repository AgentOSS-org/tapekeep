use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use tapekeep_schema::E_INTERNAL;

use crate::collect::server_id;
use crate::{
    CliError, ClientConfig, config_file_mtime, map_anyhow_error, save_config, saved_config,
};

// why: both installers delete `config.toml.new-*` when they remove the settings
const LOCK: &str = "config.toml.new-lock";
const WAIT: Duration = Duration::from_secs(10);
const TRY_AGAIN: Duration = Duration::from_millis(20);
pub(crate) const READ_WAIT: Duration = Duration::from_secs(1);
pub(crate) const SAVE_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Server {
    Chosen,
    AsSaved,
}

pub(crate) struct Saved {
    pub path: PathBuf,
    pub config: ClientConfig,
    pub changed_at: Option<SystemTime>,
}

// why: another Tapekeep may have saved since `before` was read, and its changes must stay
pub(crate) fn save_changes(
    config_dir: &Path,
    before: &ClientConfig,
    after: &ClientConfig,
    server: Server,
) -> Result<Saved, CliError> {
    let _lock = lock(config_dir, WAIT)?;
    save(config_dir, before, after, server).map_err(map_anyhow_error)
}

fn save(
    config_dir: &Path,
    before: &ClientConfig,
    after: &ClientConfig,
    server: Server,
) -> anyhow::Result<Saved> {
    let config = match saved_config(config_dir)? {
        Some(now) => merged(before, after, &now, server),
        None => after.clone(),
    };
    Ok(Saved {
        path: save_config(config_dir, &config)?,
        changed_at: config_file_mtime(config_dir),
        config,
    })
}

// why: on Windows an editor or a virus scanner that has a file open can keep others from reading or replacing it
pub(crate) fn is_in_use(e: &io::Error) -> bool {
    const REFUSED: [i32; 3] = [5, 32, 33];
    cfg!(windows) && e.raw_os_error().is_some_and(|code| REFUSED.contains(&code))
}

pub(crate) fn while_in_use<T>(
    wait: Duration,
    mut action: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let end = Instant::now() + wait;
    loop {
        match action() {
            Err(e) if is_in_use(&e) && Instant::now() < end => std::thread::sleep(TRY_AGAIN),
            done => return done,
        }
    }
}

fn lock(config_dir: &Path, wait: Duration) -> Result<File, CliError> {
    let path = config_dir.join(LOCK);
    let made = fs::create_dir_all(config_dir).and_then(|()| File::create(&path));
    let lock = made.map_err(|e| map_anyhow_error(format!("create {}: {e}", path.display())))?;
    let end = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => {}
            Err(TryLockError::Error(e)) => return Err(no_locks_in(config_dir, &e)),
            Err(TryLockError::WouldBlock) if Instant::now() >= end => {
                return Err(CliError::new(
                    E_INTERNAL,
                    format!(
                        "another tapekeep command has been saving the settings in {} for {} seconds, so nothing was saved",
                        config_dir.display(),
                        wait.as_secs()
                    ),
                    "Try again. If it stays like this, look for a tapekeep command that hangs, end it and repeat yours.",
                ));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(TRY_AGAIN),
        }
    }
}

fn no_locks_in(folder: &Path, reason: &io::Error) -> CliError {
    CliError::new(
        E_INTERNAL,
        format!(
            "the folder {} does not support file locks, so nothing was saved ({reason})",
            folder.display()
        ),
        "Some network drives have no file locks. Use a folder on a local drive: --config-dir for the settings, --state-dir for the rest.",
    )
}

fn merged(
    before: &ClientConfig,
    after: &ClientConfig,
    now: &ClientConfig,
    server: Server,
) -> ClientConfig {
    macro_rules! changed {
        ($field:ident) => {
            if after.$field == before.$field {
                now.$field.clone()
            } else {
                after.$field.clone()
            }
        };
    }
    macro_rules! list {
        ($field:ident) => {
            merged_list(&before.$field, &after.$field, &now.$field)
        };
    }
    let mut out = ClientConfig {
        client_id: changed!(client_id),
        host_label: changed!(host_label),
        namespace: changed!(namespace),
        server_url: changed!(server_url),
        token: changed!(token),
        read_token: changed!(read_token),
        local_archive: changed!(local_archive),
        older_archive: changed!(older_archive),
        older_port: changed!(older_port),
        send_from: changed!(send_from),
        capture_all_repos: changed!(capture_all_repos),
        allowed_repos: list!(allowed_repos),
        workspace_roots: list!(workspace_roots),
        harness_dirs: merged_folders(before, after, now),
        feedback_enabled: changed!(feedback_enabled),
        feedback_url: changed!(feedback_url),
        amp_chats: changed!(amp_chats),
        amp_program: changed!(amp_program),
        auto_update: changed!(auto_update),
    };
    // why: a token and the choice of repos belong to one server and must never reach another
    if [after, now]
        .iter()
        .any(|cfg| server_id(cfg) != server_id(before))
    {
        let whole = match server {
            Server::Chosen => after,
            Server::AsSaved => now,
        };
        out.namespace.clone_from(&whole.namespace);
        out.server_url.clone_from(&whole.server_url);
        out.token.clone_from(&whole.token);
        out.read_token.clone_from(&whole.read_token);
        out.local_archive.clone_from(&whole.local_archive);
        out.older_archive.clone_from(&whole.older_archive);
        out.older_port = whole.older_port;
        out.send_from = whole.send_from;
        out.capture_all_repos = whole.capture_all_repos;
        out.allowed_repos.clone_from(&whole.allowed_repos);
    }
    out
}

fn merged_list<T: Clone + PartialEq>(before: &[T], after: &[T], now: &[T]) -> Vec<T> {
    let is_kept = |item: &&T| after.contains(item) || !before.contains(item);
    let mut out: Vec<T> = now.iter().filter(is_kept).cloned().collect();
    for item in after {
        if !before.contains(item) && !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

fn merged_folders(
    before: &ClientConfig,
    after: &ClientConfig,
    now: &ClientConfig,
) -> BTreeMap<String, Vec<PathBuf>> {
    let of = |cfg: &ClientConfig, harness: &str| -> Vec<PathBuf> {
        cfg.harness_dirs.get(harness).cloned().unwrap_or_default()
    };
    let harnesses = now.harness_dirs.keys().chain(after.harness_dirs.keys());
    let folders = harnesses.map(|h| {
        let folders = merged_list(&of(before, h), &of(after, h), &of(now, h));
        (h.clone(), folders)
    });
    folders.filter(|(_, folders)| !folders.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team(url: &str, token: &str) -> ClientConfig {
        ClientConfig {
            server_url: Some(url.into()),
            token: Some(token.into()),
            allowed_repos: vec!["acme/api".into()],
            ..ClientConfig::default()
        }
    }

    fn pair(cfg: &ClientConfig) -> (Option<&str>, Option<&str>, Option<&str>, bool) {
        let read = cfg.read_token.as_deref();
        let all = cfg.capture_all_repos;
        (cfg.server_url.as_deref(), cfg.token.as_deref(), read, all)
    }

    #[test]
    fn a_token_and_the_choice_of_repos_stay_with_their_server() {
        let before = team("https://a.example", "a1");
        let mut to_b = team("https://b.example", "b1");
        to_b.client_id.clone_from(&before.client_id);
        let mut new_read_token = before.clone();
        new_read_token.read_token = Some("a-read".into());
        let b = (Some("https://b.example"), Some("b1"), None, false);
        for (after, now, server) in [
            (&to_b, &new_read_token, Server::Chosen),
            (&new_read_token, &to_b, Server::AsSaved),
        ] {
            assert_eq!(pair(&merged(&before, after, now, server)), b);
        }

        let mut own = ClientConfig {
            server_url: Some("http://127.0.0.1:7620".into()),
            local_archive: Some("/data/archive.db".into()),
            token: Some("own".into()),
            capture_all_repos: true,
            ..before.clone()
        };
        own.allowed_repos.clear();
        let all = merged(&own, &own, &to_b, Server::Chosen);
        assert_eq!(pair(&all), pair(&own));
        assert!(all.allowed_repos.is_empty());
        let mut with_folder = own.clone();
        let folder = vec![PathBuf::from("/data/work")];
        with_folder.harness_dirs.insert("codex".into(), folder);
        let kept = merged(&own, &with_folder, &to_b, Server::AsSaved);
        assert_eq!(pair(&kept), b);
        assert_eq!(kept.harness_dirs, with_folder.harness_dirs);
    }

    #[test]
    fn the_border_stays_with_the_server_whoever_saves_last() {
        let own = team("http://127.0.0.1:8273", "own");
        let mut joined = team("https://team.example", "t");
        joined.older_archive = Some("/data/archive.db".into());
        joined.older_port = Some(8273);
        joined.send_from = Some(chrono::Utc::now());
        let mut with_repo = own.clone();
        with_repo.allowed_repos.push("acme/web".into());
        for (after, now, server) in [
            (&joined, &with_repo, Server::Chosen),
            (&with_repo, &joined, Server::AsSaved),
        ] {
            let out = merged(&own, after, now, server);
            assert_eq!(pair(&out), pair(&joined));
            assert_eq!(out.send_from, joined.send_from);
            assert_eq!(out.older_archive, joined.older_archive);
            assert_eq!(out.older_port, joined.older_port);
        }
    }

    #[test]
    fn nothing_is_saved_while_another_program_keeps_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path(), WAIT).unwrap();
        let began = Instant::now();
        let said = lock(dir.path(), Duration::from_secs(1)).unwrap_err();
        assert!(said.to_string().contains("nothing was saved"), "{said}");
        assert!(began.elapsed() >= Duration::from_secs(1));
        drop(held);
        lock(dir.path(), Duration::ZERO).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_another_program_has_open_is_waited_for() {
        use crate::load_config;
        use std::os::windows::fs::OpenOptionsExt;

        const NOTHING: u32 = 0;
        const READ_AND_WRITE: u32 = 3;
        let dir = tempfile::tempdir().unwrap();
        let path = save_config(dir.path(), &ClientConfig::default()).unwrap();
        let open = |share| {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(share)
                .open(&path)
        };
        for (share, repo) in [(NOTHING, "acme/a"), (READ_AND_WRITE, "acme/b")] {
            let held = open(share).unwrap();
            let began = Instant::now();
            let closes = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                drop(held);
            });
            let before = load_config(dir.path()).unwrap();
            let mut after = before.clone();
            after.allowed_repos.push(repo.into());
            save_changes(dir.path(), &before, &after, Server::Chosen).unwrap();
            assert!(began.elapsed() >= Duration::from_millis(300));
            closes.join().unwrap();
        }
        let both = load_config(dir.path()).unwrap();
        assert_eq!(both.allowed_repos, ["acme/a", "acme/b"]);

        let held = open(READ_AND_WRITE).unwrap();
        let said = save_changes(
            dir.path(),
            &both,
            &team("https://a.example", "a"),
            Server::Chosen,
        );
        let said = said.err().unwrap().to_string();
        assert!(
            said.contains("config.toml be replaced, so nothing was saved"),
            "{said}"
        );
        drop(held);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        assert_eq!(
            load_config(dir.path()).unwrap().allowed_repos,
            both.allowed_repos
        );
    }

    #[cfg(unix)]
    #[test]
    fn settings_that_cannot_be_read_are_not_taken_for_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        assert!(saved_config(dir.path()).unwrap().is_none());
        std::os::unix::fs::symlink("config.toml", dir.path().join("config.toml")).unwrap();
        let new = ClientConfig::default();
        assert!(saved_config(dir.path()).is_err());
        assert!(save_changes(dir.path(), &new, &new, Server::Chosen).is_err());
    }

    #[test]
    fn a_folder_without_file_locks_is_named() {
        let said = no_locks_in(Path::new("/data/net"), &ErrorKind::Unsupported.into());
        let text = "the folder /data/net does not support file locks, so nothing was saved";
        assert!(said.to_string().starts_with(text), "{said}");
        assert!(said.hint.contains("--config-dir"), "{}", said.hint);
    }

    #[test]
    fn a_new_port_of_the_same_archive_keeps_a_new_token() {
        let mut before = team("http://127.0.0.1:7620", "old");
        before.local_archive = Some("/data/archive.db".into());
        let (mut moved, mut new_token) = (before.clone(), before.clone());
        moved.server_url = Some("http://127.0.0.1:7999".into());
        new_token.token = Some("new".into());
        let out = merged(&before, &moved, &new_token, Server::Chosen);
        let both = (Some("http://127.0.0.1:7999"), Some("new"), None, false);
        assert_eq!(pair(&out), both);
    }

    #[test]
    fn only_what_was_removed_goes_away() {
        let list = |items: &str| items.chars().collect::<Vec<_>>();
        let merge = |before, after, now| merged_list(&list(before), &list(after), &list(now));
        assert_eq!(merge("ab", "b", "abc"), list("bc"));
        assert_eq!(merge("a", "ax", "ay"), list("ayx"));
        assert_eq!(merge("a", "ax", "ax"), list("ax"));
        assert_eq!(merge("ab", "ab", "b"), list("b"));
    }
}
