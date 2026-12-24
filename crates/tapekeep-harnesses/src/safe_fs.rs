use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use tapekeep_redact::TraceIgnore;
use thiserror::Error;

pub const MAX_SAFE_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_GIT_CONFIG_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum SafeFsError {
    #[error("unsafe path component in '{0}'")]
    UnsafePath(String),
    #[error("symlink, non-regular file, FIFO, or hardlink rejected at '{0}': {1}")]
    RejectedFile(String, String),
    #[error("NOT saved: this chat's file has {} MB, and Tapekeep reads at most {} MB. If the file was smaller before, only that part is in the archive", .size_bytes.div_ceil(1 << 20), .max_bytes >> 20)]
    FileTooLarge { size_bytes: u64, max_bytes: u64 },
    #[error("I/O error on '{0}': {1}")]
    Io(String, std::io::Error),
}

#[derive(Debug, Clone, Copy)]
pub struct FileIdentity {
    pub dev_id: u64,
    pub inode: u64,
    pub size_bytes: u64,
    pub mtime_ns: i64,
}

pub fn open_regular_under(
    base_dir: &Path,
    rel_path: &Path,
    max_bytes: u64,
) -> Result<(File, FileIdentity), SafeFsError> {
    if rel_path.is_absolute() {
        return Err(SafeFsError::UnsafePath(rel_path.display().to_string()));
    }
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_os_string()),
            Component::CurDir => {}
            _ => return Err(SafeFsError::UnsafePath(rel_path.display().to_string())),
        }
    }
    if parts.is_empty() {
        return Err(SafeFsError::UnsafePath(rel_path.display().to_string()));
    }

    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let base_meta = std::fs::symlink_metadata(base_dir)
            .map_err(|e| SafeFsError::Io(base_dir.display().to_string(), e))?;
        if base_meta.file_type().is_symlink() || !base_meta.is_dir() {
            return Err(SafeFsError::RejectedFile(
                base_dir.display().to_string(),
                "base directory is symlink or non-directory".into(),
            ));
        }

        let mut cur = base_dir.to_path_buf();
        for seg in &parts[..parts.len() - 1] {
            cur.push(seg);
            let meta = std::fs::symlink_metadata(&cur)
                .map_err(|e| SafeFsError::Io(rel_path.display().to_string(), e))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SafeFsError::RejectedFile(
                    rel_path.display().to_string(),
                    "symlink or non-directory intermediate component".into(),
                ));
            }
        }
        cur.push(&parts[parts.len() - 1]);

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&cur)
            .map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP) {
                    SafeFsError::RejectedFile(
                        rel_path.display().to_string(),
                        "symlink leaf rejected".into(),
                    )
                } else {
                    SafeFsError::Io(rel_path.display().to_string(), err)
                }
            })?;

        let meta = file
            .metadata()
            .map_err(|e| SafeFsError::Io(rel_path.display().to_string(), e))?;
        if !meta.file_type().is_file() {
            return Err(SafeFsError::RejectedFile(
                rel_path.display().to_string(),
                "not a regular file (FIFO/socket/device/dir rejected)".into(),
            ));
        }
        if meta.nlink() != 1 {
            return Err(SafeFsError::RejectedFile(
                rel_path.display().to_string(),
                format!("hardlink count {} != 1 rejected", meta.nlink()),
            ));
        }
        if meta.uid() != base_meta.uid() {
            return Err(SafeFsError::RejectedFile(
                rel_path.display().to_string(),
                format!("owner uid {} != base uid {}", meta.uid(), base_meta.uid()),
            ));
        }
        let size_bytes = meta.size();
        if size_bytes > max_bytes {
            return Err(SafeFsError::FileTooLarge {
                size_bytes,
                max_bytes,
            });
        }
        let mtime_ns = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());

        Ok((
            file,
            FileIdentity {
                dev_id: meta.dev(),
                inode: meta.ino(),
                size_bytes,
                mtime_ns,
            },
        ))
    }

    #[cfg(not(unix))]
    {
        let full = base_dir.join(rel_path);
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| SafeFsError::Io(full.display().to_string(), e))?;
        if !meta.file_type().is_file() {
            return Err(SafeFsError::RejectedFile(
                full.display().to_string(),
                "symlink or non-regular file".into(),
            ));
        }
        if meta.len() > max_bytes {
            return Err(SafeFsError::FileTooLarge {
                size_bytes: meta.len(),
                max_bytes,
            });
        }
        let failed = |e| SafeFsError::Io(full.display().to_string(), e);
        let file = File::open(&full).map_err(failed)?;
        let meta = file.metadata().map_err(failed)?;
        let mtime_ns = meta
            .modified()
            .map_err(failed)?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        let (dev_id, inode) = volume_and_file_id(&file).map_err(failed)?;
        Ok((
            file,
            FileIdentity {
                dev_id,
                inode,
                size_bytes: meta.len(),
                mtime_ns,
            },
        ))
    }
}

#[cfg(windows)]
fn volume_and_file_id(file: &File) -> std::io::Result<(u64, u64)> {
    let info = winapi_util::file::information(file)?;
    Ok((info.volume_serial_number(), info.file_index()))
}

#[cfg(not(any(unix, windows)))]
fn volume_and_file_id(_file: &File) -> std::io::Result<(u64, u64)> {
    Ok((0, 0))
}

pub fn open_regular_path(path: &Path, max_bytes: u64) -> Result<(File, FileIdentity), SafeFsError> {
    let parent = path
        .parent()
        .ok_or_else(|| SafeFsError::UnsafePath(path.display().to_string()))?;
    let name = path
        .file_name()
        .ok_or_else(|| SafeFsError::UnsafePath(path.display().to_string()))?;
    open_regular_under(parent, Path::new(name), max_bytes)
}

#[derive(Debug, Clone)]
pub struct ResolvedRepo {
    pub repo_root: PathBuf,
    pub repo_slug: Option<String>,
}

const RULED_OUT: &str = "excluded by .traceignore: ";
pub const NO_FOLDER: &str = "excluded because its log names no folder";
pub const UNCLEAR_FOLDER: &str =
    "excluded because it went on in a folder that its log does not name";
const CLOSED: &str = "excluded because this may not be opened: ";

// why: a folder we may not enter can hold a `.traceignore`, so its chats stay out until we can look
pub fn closed_path_and_folder(repo_slug: Option<&str>) -> Option<(&str, &str)> {
    repo_slug?.strip_prefix(CLOSED)?.split_once('\0')
}

pub fn rule_file_and_folder(repo_slug: Option<&str>) -> Option<(&str, &str)> {
    repo_slug?.strip_prefix(RULED_OUT)?.split_once('\0')
}

pub fn is_left_out(repo_slug: Option<&str>) -> bool {
    repo_slug.is_some_and(|slug| {
        slug.starts_with(RULED_OUT)
            || slug.starts_with(CLOSED)
            || [NO_FOLDER, UNCLEAR_FOLDER].contains(&slug)
    })
}

pub fn is_left_out_by_rule(folder: &Path, file: &Path) -> bool {
    let reason = why_left_out(folder);
    rule_file_and_folder(reason.as_deref()).is_some_and(|(now, _)| Path::new(now) == file)
}

pub fn is_left_out_as_closed(folder: &Path, closed: &Path) -> bool {
    let reason = why_left_out(folder);
    closed_path_and_folder(reason.as_deref()).is_some_and(|(now, _)| Path::new(now) == closed)
}

pub fn is_still_closed(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(".traceignore")).is_err_and(|e| is_denied(&e))
        || (path.ends_with(".traceignore") && is_closed_file(path))
}

pub(crate) fn is_closed_file(path: &Path) -> bool {
    matches!(open_regular_path(path, u64::MAX), Err(SafeFsError::Io(_, e)) if is_denied(&e))
}

// why: a rule above a closed folder may leave its chats out already, and then opening it helps nobody
pub fn is_left_out_from_above(closed: &Path) -> bool {
    let folder = match closed.parent() {
        Some(parent) if closed.ends_with(".traceignore") => parent,
        _ => closed,
    };
    rule_file_and_folder(why_left_out(folder).as_deref()).is_some()
}

pub(crate) fn is_denied(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
}

pub fn resolve_repo_context(cwd: &Path) -> Option<ResolvedRepo> {
    if let Some(reason) = why_left_out(cwd) {
        return Some(ResolvedRepo {
            repo_root: cwd.to_path_buf(),
            repo_slug: Some(reason),
        });
    }
    let mut cur = cwd.to_path_buf();
    for _ in 0..32 {
        let dot_git = cur.join(".git");
        if dot_git.exists() {
            let git_dir = resolve_git_common_dir(&cur, &dot_git)?;
            let repo_slug = read_origin_slug(&git_dir);
            return Some(ResolvedRepo {
                repo_root: cur,
                repo_slug,
            });
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

fn resolve_git_common_dir(repo_root: &Path, dot_git: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(dot_git).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    if meta.is_dir() {
        return Some(dot_git.to_path_buf());
    }
    if meta.is_file() {
        let (mut f, _) = open_regular_under(repo_root, Path::new(".git"), 4096).ok()?;
        let mut s = String::new();
        f.read_to_string(&mut s).ok()?;
        let raw = s.trim().strip_prefix("gitdir:")?.trim();
        let gitdir = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            repo_root.join(raw)
        };
        let commondir_file = gitdir.join("commondir");
        if let Ok((mut cf, _)) = open_regular_path(&commondir_file, 4096) {
            let mut rel = String::new();
            if cf.read_to_string(&mut rel).is_ok() {
                let target = rel.trim();
                let resolved = if Path::new(target).is_absolute() {
                    PathBuf::from(target)
                } else {
                    gitdir.join(target)
                };
                return Some(resolved);
            }
        }
        return Some(gitdir);
    }
    None
}

fn read_origin_slug(git_dir: &Path) -> Option<String> {
    let config_path = git_dir.join("config");
    let (mut f, _) = open_regular_path(&config_path, MAX_GIT_CONFIG_BYTES as u64).ok()?;
    let mut content = String::new();
    f.read_to_string(&mut content).ok()?;

    let mut in_origin = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_origin = line.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if in_origin
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            return normalize_git_remote_url(v.trim());
        }
    }
    None
}

pub fn normalize_git_remote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(".git").trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains("://")
        && let Some((left, path)) = trimmed.split_once(':')
    {
        let host = left.rsplit('@').next().unwrap_or(left);
        let clean_path = path.trim_start_matches('/');
        if !host.is_empty() && !clean_path.is_empty() {
            return Some(format!("{}/{}", host.to_ascii_lowercase(), clean_path));
        }
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let host = parsed.host_str()?.to_ascii_lowercase();
        let path = parsed.path().trim_matches('/');
        if !path.is_empty() {
            return Some(format!("{host}/{path}"));
        }
    }
    None
}

// why: a person who left out a whole folder means the repos in it too, so every folder above counts
fn why_left_out(folder: &Path) -> Option<String> {
    // why: old chats name folders that are gone, and a link leads to a place with rules of its own
    let real = folder.ancestors().find_map(|above| {
        let real = std::fs::canonicalize(above).ok()?;
        Some(real.join(folder.strip_prefix(above).ok()?))
    });
    let real = real.filter(|real| real != folder);
    let mut closed = None;
    for place in [Some(folder), real.as_deref()].into_iter().flatten() {
        for above in place.ancestors() {
            let below = place.strip_prefix(above).unwrap_or(place);
            let path = above.join(".traceignore");
            let is_out = match read_rules(&path) {
                Ok(rules) => rules.is_some_and(|r| r.is_ignored(&below.to_string_lossy())),
                Err(NoRules::Closed(path)) => {
                    let (path, folder) = (path.display(), folder.display());
                    closed.get_or_insert_with(|| format!("{CLOSED}{path}\0{folder}"));
                    false
                }
                // why: a rule file we cannot read must exclude the repo, not capture it
                Err(NoRules::Unclear(_)) => {
                    unreadable().insert(path.clone());
                    true
                }
            };
            if is_out {
                let (file, folder) = (path.display(), folder.display());
                return Some(format!("{RULED_OUT}{file}\0{folder}"));
            }
        }
    }
    closed
}

enum NoRules {
    Closed(PathBuf),
    Unclear(String),
}

fn read_rules(path: &Path) -> Result<Option<TraceIgnore>, NoRules> {
    use std::io::ErrorKind;
    let unclear = |e: &dyn std::fmt::Display| NoRules::Unclear(e.to_string());
    if let Err(e) = std::fs::symlink_metadata(path) {
        return match e.kind() {
            ErrorKind::PermissionDenied => {
                let dir = path.parent().unwrap_or(path);
                let outermost = dir.ancestors().filter(|d| is_still_closed(d)).last();
                Err(NoRules::Closed(outermost.unwrap_or(dir).to_path_buf()))
            }
            ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::InvalidInput
            | ErrorKind::InvalidFilename => Ok(None),
            _ => Err(unclear(&e)),
        };
    }
    let mut file = match open_regular_path(path, 64 * 1024) {
        Ok((file, _)) => file,
        Err(SafeFsError::Io(_, e)) if is_denied(&e) => {
            return Err(NoRules::Closed(path.to_path_buf()));
        }
        Err(e) => return Err(unclear(&e)),
    };
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| unclear(&e))?;
    // why: Windows can save text with two bytes a letter, and each rule in it would name nothing
    if text.contains('\0') {
        return Err(unclear(&"it is not saved as UTF-8 text"));
    }
    let rules = TraceIgnore::from_lines(&text).map_err(|e| unclear(&e))?;
    Ok(Some(rules))
}

fn unreadable() -> std::sync::MutexGuard<'static, BTreeSet<PathBuf>> {
    static FOUND: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    FOUND.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn unreadable_rule_files() -> Vec<(PathBuf, String)> {
    let mut found = unreadable();
    let why = |path: &PathBuf| match read_rules(path) {
        Err(NoRules::Unclear(why)) => Some((path.clone(), why)),
        _ => None,
    };
    let still: Vec<_> = found.iter().filter_map(why).collect();
    *found = still.iter().map(|(path, _)| path.clone()).collect();
    still
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn traceignore_excludes_matching_folders_and_fails_closed() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src/secret/deep")).unwrap();
        let excluded = |cwd: &str| {
            let repo = resolve_repo_context(&root.join(cwd));
            is_left_out(repo.and_then(|r| r.repo_slug).as_deref())
        };
        assert!(!excluded("src"));
        std::fs::write(root.join(".traceignore"), "# folders\nsecret/\n").unwrap();
        assert!(excluded("src/secret") && excluded("src/secret/deep"));
        assert!(!excluded("") && !excluded("src"));
        std::fs::write(root.join(".traceignore"), "*\n").unwrap();
        assert!(excluded("") && excluded("src"));
        std::fs::write(root.join(".traceignore"), "[broken\n").unwrap();
        assert!(excluded("src"));
    }

    #[test]
    fn rules_above_a_repo_count_and_nothing_below_brings_back() {
        let dir = tempdir().unwrap();
        // why: the temporary folder may itself be reached through a link
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("work/clients/acme/api");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(root.join("work/open/.git")).unwrap();
        let slug = |folder: &Path| resolve_repo_context(folder).and_then(|r| r.repo_slug);
        let is_out = |folder: &str| {
            let (slug, rules) = (slug(&root.join(folder)), root.join("work/.traceignore"));
            rule_file_and_folder(slug.as_deref()).is_some_and(|(f, _)| Path::new(f) == rules)
        };
        let write = |file: &str, text: &[u8]| std::fs::write(root.join(file), text).unwrap();
        for rule in [
            "*",
            "clients",
            "/clients/",
            "acme/api",
            "clients/acme # why",
        ] {
            write("work/.traceignore", rule.as_bytes());
            for folder in ["", "/src", "/gone/since"] {
                assert!(
                    is_out(&format!("work/clients/acme/api{folder}")),
                    "{rule} {folder}"
                );
            }
            assert_eq!(is_out("work/open"), rule == "*", "{rule}");
            write("work/clients/acme/api/.traceignore", b"!*\n!src\n");
            assert!(is_out("work/clients/acme/api/src"), "{rule}");
            std::fs::remove_file(repo.join(".traceignore")).unwrap();
        }
        let broken: [&[u8]; 3] = [b"clients\n\xff\xfe", b"[x", b"s\0e\0c\0r\0e\0t\0\n\0"];
        for text in broken {
            write("work/.traceignore", text);
            assert!(is_out("work/open") && is_out("work/clients/acme/api"));
            let named = |list: Vec<(PathBuf, String)>| {
                list.iter()
                    .any(|(p, _)| *p == root.join("work/.traceignore"))
            };
            assert!(named(unreadable_rule_files()));
            write("work/.traceignore", b"clients");
            assert!(!named(unreadable_rule_files()));
            assert!(!is_out("work/open"));
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("work/clients"), root.join("link")).unwrap();
            assert!(is_out("link/acme/api") && is_out("link/acme/gone"));
        }
    }

    #[test]
    fn normalizes_ssh_and_https_remotes_stripping_credentials() {
        assert_eq!(
            normalize_git_remote_url("git@github.com:Acme-AI/tapekeep.git").as_deref(),
            Some("github.com/Acme-AI/tapekeep")
        );
        assert_eq!(
            normalize_git_remote_url("https://ghp_secret@github.com/Acme-AI/tapekeep.git")
                .as_deref(),
            Some("github.com/Acme-AI/tapekeep")
        );
    }

    #[test]
    fn identity_shows_when_a_file_changed_or_was_replaced() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let look = || open_regular_path(&log, 1024).unwrap().1;

        std::fs::write(&log, b"{}\n").unwrap();
        let first = look();
        assert!(first.mtime_ns > 0 && first.inode != 0);

        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        let file = std::fs::OpenOptions::new().write(true).open(&log).unwrap();
        file.set_modified(later).unwrap();
        drop(file);
        let touched = look();
        assert!(touched.mtime_ns > first.mtime_ns);
        assert_eq!((touched.dev_id, touched.inode), (first.dev_id, first.inode));

        let other = dir.path().join("other.jsonl");
        std::fs::write(&other, b"[]\n").unwrap();
        std::fs::rename(&other, &log).unwrap();
        assert_ne!(look().inode, first.inode);
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_under_rejects_symlinks_and_hardlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let target = dir.path().join("real.jsonl");
        std::fs::write(&target, b"{}\n").unwrap();

        assert!(open_regular_under(dir.path(), Path::new("real.jsonl"), 1024).is_ok());

        symlink(&target, dir.path().join("sym.jsonl")).unwrap();
        let err = open_regular_under(dir.path(), Path::new("sym.jsonl"), 1024).unwrap_err();
        assert!(matches!(err, SafeFsError::RejectedFile(_, _)));

        std::fs::hard_link(&target, dir.path().join("hard.jsonl")).unwrap();
        let err2 = open_regular_under(dir.path(), Path::new("hard.jsonl"), 1024).unwrap_err();
        assert!(matches!(err2, SafeFsError::RejectedFile(_, _)));
    }
}
