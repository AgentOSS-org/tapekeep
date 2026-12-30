use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::mcp_config::{self, CLIENTS, McpClient, WRITTEN_CONFIGS};
use crate::quoting::{plist_string, systemd_program};
use crate::service_manager;

pub(crate) const RECEIPT: &str = ".tapekeep-receipt";
const PATH_MARK: &str = ":$PATH\" # added by the Tapekeep installer";
const CONFIG_FILES: &[&str] = &["redact.toml", "traceignore"];
const CONFIG_PREFIXES: &[&str] = &["config.toml.new-"];
const STATE_FILES: &[&str] = &[
    "allowlist-stops.json",
    "chats-without-folder.json",
    "closed-folders.json",
    "collector.lock",
    "flush.req",
    "import.lock",
    "last-poll-errors.json",
    "last-update",
    "last-update-check",
    WRITTEN_CONFIGS,
    "older-chats.json",
    "tapekeepd.log",
    "tapekeepd.pid",
    "traceignore-left-out.json",
    "up.lock",
    "update.lock",
    "watcher.lock",
    "watcher.log",
    "watcher.pid",
];
const STATE_PREFIXES: &[&str] = &["amp-chats", "client.db", "local-archive.db"];

#[derive(Debug, Serialize)]
pub struct Kept {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub removed: Vec<String>,
    pub kept: Vec<Kept>,
    pub mcp_backups: Vec<String>,
}

pub struct Uninstaller<'a> {
    pub home: &'a Path,
    pub exe: &'a Path,
    pub dry_run: bool,
    pub report: Report,
}

pub(crate) fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_plain(path: &Path, dir: bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| if dir { m.is_dir() } else { m.is_file() })
}

pub(crate) fn read_plain(path: &Path) -> Option<String> {
    is_plain(path, false)
        .then(|| fs::read_to_string(path).ok())
        .flatten()
}

pub(crate) fn sha256_of(path: &Path) -> Option<String> {
    let digest = Sha256::digest(fs::read(path).ok()?);
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

// why: the program itself may be gone already, but its folder still says which one was meant
fn resolved(program: &Path) -> PathBuf {
    let in_its_folder = || {
        let folder = fs::canonicalize(program.parent()?).ok()?;
        Some(folder.join(program.file_name()?))
    };
    fs::canonicalize(program)
        .ok()
        .or_else(in_its_folder)
        .unwrap_or_else(|| program.to_path_buf())
}

fn is_our_path_line(line: &[u8], bin_dir: &Path) -> bool {
    let Some(quoted) = std::str::from_utf8(line).ok().and_then(|line| {
        line.trim_end_matches('\n')
            .strip_prefix("export PATH=\"")?
            .strip_suffix(PATH_MARK)
    }) else {
        return false;
    };
    let mut dir = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        dir.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    let dir = Path::new(&dir);
    let same = |a: &Path, b: &Path| fs::canonicalize(a).ok().zip(fs::canonicalize(b).ok());
    dir == bin_dir || same(dir, bin_dir).is_some_and(|(a, b)| a == b)
}

#[cfg(windows)]
fn drop_from_user_path(dir: &Path) {
    let dir = dir.display().to_string().replace('\'', "''");
    let script = format!(
        "$kept = [Environment]::GetEnvironmentVariable('Path', 'User') -split ';' | Where-Object {{ $_ -and $_ -ne '{dir}' }}; \
         [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')"
    );
    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output();
}

// why: a matching name proves nothing, so a binary is ours only when the receipt lists its exact digest
pub(crate) fn receipt_lists(bin: &Path) -> bool {
    let Some(name) = bin.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(receipt) = bin.parent().and_then(|dir| read_plain(&dir.join(RECEIPT))) else {
        return false;
    };
    is_plain(bin, false)
        && sha256_of(bin).is_some_and(|sha| {
            receipt
                .lines()
                .any(|l| l.split_whitespace().eq([sha.as_str(), name]))
        })
}

// why: a running Windows program can only be renamed, so an update leaves the old one under such a name
fn left_by_an_update(dir: &Path) -> Vec<PathBuf> {
    let is_ours = |name: &str| {
        ["tapekeep", "tapekeepd"].iter().any(|bin| {
            [".exe.old-", ".exe.new", ".install."]
                .iter()
                .any(|kind| name.starts_with(&format!(".{bin}{kind}")))
        }) || name.starts_with(&format!("{RECEIPT}."))
    };
    fs::read_dir(dir).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .flatten()
                .filter(|e| is_ours(&e.file_name().to_string_lossy()))
                .map(|e| e.path())
                .collect()
        },
    )
}

pub fn config_is_ours(dir: &Path) -> bool {
    read_plain(&dir.join("config.toml")).is_some_and(|text| {
        text.lines().any(|l| {
            l.strip_prefix("client_id = \"cli_")
                .and_then(|id| id.strip_suffix('"'))
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
    })
}

pub fn state_is_ours(dir: &Path) -> bool {
    read_plain(&dir.join("redact-placeholder.key")).is_some_and(|text| {
        let key = text.trim();
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

impl Uninstaller<'_> {
    fn bin_dir(&self) -> PathBuf {
        self.exe
            .parent()
            .filter(|dir| dir.join(RECEIPT).is_file())
            .map_or_else(|| self.home.join(".local/bin"), Path::to_path_buf)
    }

    fn keep(&mut self, path: &Path, reason: impl Into<String>) {
        self.report.kept.push(Kept {
            path: path.display().to_string(),
            reason: reason.into(),
        });
    }

    fn delete(&self, path: &Path) -> std::io::Result<()> {
        // why: Windows cannot delete the program that is running, but it can move it out of the way
        if cfg!(windows) && path == self.exe {
            let name = format!("tapekeep-removed-{}.exe", std::process::id());
            return fs::rename(path, std::env::temp_dir().join(name));
        }
        fs::remove_file(path)
    }

    fn remove(&mut self, path: &Path) {
        if !self.dry_run
            && let Err(e) = self.delete(path)
        {
            self.keep(path, format!("could not be removed: {e}"));
            return;
        }
        self.report.removed.push(path.display().to_string());
    }

    fn service_is_ours(&self, unit: &Path, bin: &str) -> bool {
        let Some(text) = read_plain(unit) else {
            return false;
        };
        let bin = exe_name(bin);
        let runs = |dir: &Path| {
            let path = dir.join(&bin);
            let named = text.contains(&format!("ExecStart={} ", systemd_program(&path)))
                || text.contains(&plist_string(&path));
            named && (!present(&path) || receipt_lists(&path) || self.exe.parent() == Some(dir))
        };
        let ours = text.contains("Description=Tapekeep ")
            || text.contains("<string>org.agentoss.tapekeep.");
        ours && (runs(&self.bin_dir()) || self.exe.parent().is_some_and(runs))
    }

    pub fn services(&mut self, units: &[PathBuf]) {
        let mut goes_on = false;
        for unit in units.iter().filter(|u| present(u)) {
            let name = unit.file_name().unwrap_or_default();
            let is_watch = name.to_string_lossy().contains("watch");
            if !self.service_is_ours(unit, if is_watch { "tapekeep" } else { "tapekeepd" }) {
                self.keep(unit, "not written by this install");
                continue;
            }
            if !self.dry_run {
                let stop = if cfg!(target_os = "macos") {
                    ["unload".as_ref(), "-w".as_ref(), unit.as_os_str()]
                } else {
                    ["disable".as_ref(), "--now".as_ref(), name]
                };
                goes_on |=
                    service_manager::ask(&stop).is_err_and(|e| e.kind() == ErrorKind::TimedOut);
            }
            self.remove(unit);
            if !self.dry_run && !cfg!(target_os = "macos") {
                service_manager::does(&["daemon-reload"]);
            }
        }
        if goes_on {
            eprintln!("{}", service_manager::GOES_ON);
        }
    }

    pub fn completions(&mut self) {
        for (path, first_line) in [
            (
                ".local/share/bash-completion/completions/tapekeep",
                "_tapekeep_completions() {",
            ),
            (
                ".local/share/zsh/site-functions/_tapekeep",
                "#compdef tapekeep",
            ),
            (
                ".config/fish/completions/tapekeep.fish",
                "complete -c tapekeep -f",
            ),
        ] {
            let path = self.home.join(path);
            if !present(&path) {
                continue;
            }
            if read_plain(&path).is_some_and(|t| t.lines().next() == Some(first_line)) {
                self.remove(&path);
            } else {
                self.keep(&path, "not generated by `tapekeep completions`");
            }
        }
    }

    // why: this comes before `binaries`, because the receipt there proves which program is ours
    pub fn mcp_entries(&mut self, state_dir: &Path, env: impl Fn(&str) -> Option<OsString>) {
        let installed = self.bin_dir().join(exe_name("tapekeep"));
        let mut programs = vec![resolved(self.exe)];
        if !present(&installed) || receipt_lists(&installed) {
            programs.push(resolved(&installed));
        }
        let is_ours = |program: &str| {
            let program = Path::new(program);
            program.is_absolute() && programs.contains(&resolved(program))
        };
        let usual = CLIENTS.map(|c| (c, c.config_path(self.home, |_| None)));
        let moved = CLIENTS.map(|c| (c, c.config_path(self.home, &env)));
        let written = mcp_config::written_configs(state_dir);
        let mut seen: Vec<(McpClient, PathBuf)> = Vec::new();
        let mut files: Vec<(McpClient, PathBuf)> = Vec::new();
        for (client, path) in usual.into_iter().chain(moved).chain(written) {
            // why: a linked file is changed where it is, so that the link stays
            let Ok(real) = fs::canonicalize(&path) else {
                continue;
            };
            if !seen.contains(&(client, real.clone())) {
                let is_linked = !is_plain(&path, false);
                files.push((client, if is_linked { real.clone() } else { path }));
                seen.push((client, real));
            }
        }
        let mut is_done = true;
        for (client, path) in files {
            is_done &= self.mcp_entry(client, &path, is_ours);
            let backup = mcp_config::backup_of(&path);
            if is_plain(&backup, false) {
                self.report.mcp_backups.push(backup.display().to_string());
            }
        }
        if is_done && !self.dry_run && fs::remove_file(state_dir.join(WRITTEN_CONFIGS)).is_ok() {
            let _ = fs::remove_dir(state_dir);
        }
    }

    fn mcp_entry(
        &mut self,
        client: McpClient,
        path: &Path,
        is_ours: impl Fn(&str) -> bool,
    ) -> bool {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                self.keep(path, format!("could not be read: {e}. If it has a `tapekeep` entry, take that out yourself"));
                return false;
            }
        };
        let rest = match mcp_config::without_entry(client, &text, is_ours) {
            Ok(Some(rest)) => rest,
            Ok(None) => return true,
            Err(_) if !mcp_config::names_tapekeep(&text) => return true,
            Err(_) => {
                self.keep(path, "it is not in a form Tapekeep can edit safely; take its `tapekeep` entry out yourself");
                return false;
            }
        };
        if !self.dry_run {
            // why: without a backup the file was not there before Tapekeep wrote it
            let is_only_ours = rest.trim().is_empty() && !present(&mcp_config::backup_of(path));
            let changed = if is_only_ours {
                fs::remove_file(path)
            } else if rest.is_empty() && client != McpClient::Codex {
                mcp_config::put_in_place(path, "{}\n")
            } else {
                mcp_config::put_in_place(path, &rest)
            };
            if let Err(e) = changed {
                self.keep(
                    path,
                    format!("its `tapekeep` entry could not be taken out: {e}"),
                );
                return false;
            }
        }
        let name = client.display_name();
        let removed = format!("the tapekeep entry for {name} in {}", path.display());
        self.report.removed.push(removed);
        true
    }

    pub fn binaries(&mut self) {
        let dir = self.bin_dir();
        let mut left = false;
        for name in ["tapekeep", "tapekeepd"] {
            let bin = dir.join(exe_name(name));
            if !present(&bin) {
                continue;
            }
            let ours = receipt_lists(&bin);
            if ours {
                self.remove(&bin);
            } else {
                self.keep(
                    &bin,
                    "not installed by the Tapekeep installer, or changed since; remove it with the tool that installed it",
                );
            }
            left |= present(&bin) && !(ours && self.dry_run);
        }
        for file in left_by_an_update(&dir) {
            if !self.dry_run
                && let Err(e) = self.delete(&file)
            {
                self.keep(&file, format!("could not be removed: {e}"));
            }
        }
        let receipt = dir.join(RECEIPT);
        if !left && !self.dry_run && is_plain(&receipt, false) {
            #[cfg(windows)]
            if read_plain(&receipt).is_some_and(|t| t.lines().any(|l| l == "# path-added")) {
                drop_from_user_path(&dir);
            }
            let _ = fs::remove_file(receipt);
        }
        if !left {
            self.path_line(&dir);
        }
    }

    // why: only the line that the installer marked is ours, and a copy stays until the shell's file is whole again
    fn path_line(&mut self, bin_dir: &Path) {
        for name in [
            ".bashrc",
            ".bash_profile",
            ".bash_login",
            ".profile",
            ".zshrc",
        ] {
            let file = self.home.join(name);
            let Ok(text) = fs::read(&file) else { continue };
            let rest: Vec<&[u8]> = text
                .split_inclusive(|b| *b == b'\n')
                .filter(|line| !is_our_path_line(line, bin_dir))
                .collect();
            let rest = rest.concat();
            if rest == text {
                continue;
            }
            if !is_plain(&file, false) {
                self.keep(
                    &file,
                    "its PATH line is in a linked or non-regular shell file",
                );
                continue;
            }
            if !self.dry_run {
                let mut copy = file.clone().into_os_string();
                copy.push(".before-tapekeep-uninstall");
                let copy = PathBuf::from(copy);
                if present(&copy) || fs::copy(&file, &copy).is_err() {
                    self.keep(&file, "its PATH line could not be taken out");
                    continue;
                }
                if let Err(e) = fs::write(&file, rest) {
                    let copy = copy.display();
                    self.keep(
                        &file,
                        format!("its PATH line could not be taken out ({e}); the file as it was is {copy}"),
                    );
                    continue;
                }
                let _ = fs::remove_file(copy);
            }
            let removed = format!("the PATH line in {}", file.display());
            self.report.removed.push(removed);
        }
    }

    pub fn purge(&mut self, config_dir: &Path, state_dir: &Path) {
        self.purge_dir(
            config_dir,
            "config.toml",
            config_is_ours(config_dir),
            CONFIG_FILES,
            CONFIG_PREFIXES,
        );
        self.purge_dir(
            state_dir,
            "redact-placeholder.key",
            state_is_ours(state_dir),
            STATE_FILES,
            STATE_PREFIXES,
        );
    }

    // why: the marker file goes last so an interrupted purge can prove ownership again on the next run
    fn purge_dir(
        &mut self,
        dir: &Path,
        marker: &str,
        ours: bool,
        files: &[&str],
        prefixes: &[&str],
    ) {
        if !present(dir) {
            return;
        }
        if !is_plain(dir, true) || !ours {
            self.keep(
                dir,
                format!("no Tapekeep {marker} inside, so it may not be ours"),
            );
            return;
        }
        if self.dry_run {
            self.report.removed.push(dir.display().to_string());
            return;
        }
        let names = |d: &Path| -> Vec<PathBuf> {
            fs::read_dir(d).map_or_else(
                |_| Vec::new(),
                |entries| entries.flatten().map(|e| e.path()).collect(),
            )
        };
        let mut stuck = Vec::new();
        let mut delete = |path: &Path| {
            if let Err(e) = fs::remove_file(path) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                stuck.push(format!("{name} could not be deleted: {e}"));
            }
        };
        for path in names(dir) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if !path.is_dir()
                && (files.contains(&&*name) || prefixes.iter().any(|p| name.starts_with(p)))
            {
                delete(&path);
            }
        }
        let spool = dir.join("spool");
        if !prefixes.is_empty() && is_plain(&spool, true) {
            for path in names(&spool) {
                let name = path.to_string_lossy();
                if name.ends_with(".zst") || name.ends_with(".zst.tmp") {
                    delete(&path);
                }
            }
            let _ = fs::remove_dir(&spool);
        }
        if !stuck.is_empty() {
            let stuck = stuck.join("; ");
            self.keep(
                dir,
                format!("{stuck}. A Tapekeep that still runs uses its files: close its window, then delete this folder"),
            );
            return;
        }
        let _ = fs::remove_file(dir.join(marker));
        if fs::remove_dir(dir).is_ok() {
            self.report.removed.push(dir.display().to_string());
        } else {
            self.keep(dir, "Tapekeep data removed, files it did not create remain");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_config::{McpEntry, TokenSource};

    fn add_entry(client: McpClient, exe: &Path, path: &Path) {
        let exe = exe.to_str().unwrap();
        let url = "http://127.0.0.1:7620";
        McpEntry::new(client, exe, url, None, &TokenSource::Saved)
            .unwrap()
            .write(path)
            .unwrap();
    }

    fn take_out(home: &Path, exe: &Path, state_dir: &Path, dry_run: bool) -> Report {
        let mut job = Uninstaller {
            home,
            exe,
            dry_run,
            report: Report::default(),
        };
        job.mcp_entries(state_dir, |_| None);
        job.report
    }

    #[test]
    fn mcp_entries_of_this_install_go_and_later_edits_stay() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let (exe, state) = (home.join("tapekeep"), home.join("state"));
        fs::write(&exe, "program").unwrap();
        let claude = home.join(".claude.json");
        fs::write(&claude, "{\"theme\": \"dark\"}").unwrap();
        for client in CLIENTS {
            add_entry(client, &exe, &client.config_path(&home, |_| None));
        }
        let moved = home.join("elsewhere/config.toml");
        add_entry(McpClient::Codex, &exe, &moved);
        mcp_config::remember_config(&state, McpClient::Codex, &moved).unwrap();
        let edited = fs::read_to_string(&claude)
            .unwrap()
            .replace("dark", "light");
        fs::write(&claude, &edited).unwrap();

        let would = take_out(&home, &exe, &state, true);
        assert_eq!(would.removed.len(), 7, "{would:?}");
        assert_eq!(fs::read_to_string(&claude).unwrap(), edited);
        assert!(moved.is_file() && state.is_dir());

        let done = take_out(&home, &exe, &state, false);
        assert_eq!(done.removed, would.removed);
        assert!(done.kept.is_empty(), "{done:?}");
        let backup = mcp_config::backup_of(&claude);
        assert_eq!(done.mcp_backups, [backup.display().to_string()]);
        assert!(fs::read_to_string(&backup).unwrap().contains("dark"));
        let left: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&claude).unwrap()).unwrap();
        assert_eq!(left, serde_json::json!({ "theme": "light" }));
        assert!(!moved.exists() && !state.exists());
        assert!(!home.join(".cursor/mcp.json").exists());
        assert!(take_out(&home, &exe, &state, false).removed.is_empty());
    }

    #[test]
    fn mcp_entries_of_another_install_stay() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let (exe, other) = (home.join("tapekeep"), home.join("other/tapekeep"));
        let config = McpClient::Cursor.config_path(&home, |_| None);
        add_entry(McpClient::Cursor, &other, &config);
        let before = fs::read_to_string(&config).unwrap();
        let gemini = McpClient::GeminiCli.config_path(&home, |_| None);
        fs::create_dir_all(gemini.parent().unwrap()).unwrap();
        fs::write(&gemini, "// my own note about tapekeep\n{}").unwrap();

        let report = take_out(&home, &exe, &home.join("state"), false);
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(fs::read_to_string(&config).unwrap(), before);
        assert_eq!(report.kept.len(), 1, "{report:?}");
        assert_eq!(report.kept[0].path, gemini.display().to_string());
    }

    #[test]
    fn both_installers_remove_the_same_files() {
        let install = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install");
        let prefixes = CONFIG_PREFIXES.iter().chain(STATE_PREFIXES);
        let mut names: Vec<String> = prefixes.map(|p| format!("{p}*")).collect();
        names.extend(
            CONFIG_FILES
                .iter()
                .chain(STATE_FILES)
                .map(|f| f.to_string()),
        );
        for installer in ["install.sh", "install.ps1"] {
            let text = fs::read_to_string(install.join(installer)).unwrap();
            let words: Vec<&str> = text
                .split(|c: char| c.is_whitespace() || "'\"(),@".contains(c))
                .collect();
            for name in &names {
                assert!(words.contains(&name.as_str()), "{installer} leaves {name}");
            }
        }
    }
}
