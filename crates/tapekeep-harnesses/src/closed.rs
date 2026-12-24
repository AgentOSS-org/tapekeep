use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapekeep_schema::HarnessKind;

use crate::DiscoveredSource;
use crate::safe_fs::{is_closed_file, is_denied};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedPlace {
    pub harness: HarnessKind,
    pub path: PathBuf,
}

thread_local! {
    static CLOSED: RefCell<BTreeSet<PathBuf>> = const { RefCell::new(BTreeSet::new()) };
}

// why: every tool looks in its own way, and none may pass over a place it was not let into
pub(crate) fn note_closed<T>(look: impl FnOnce() -> T) -> (T, BTreeSet<PathBuf>) {
    let outer = CLOSED.take();
    let found = look();
    (found, CLOSED.replace(outer))
}

fn noted<T>(path: &Path, answer: io::Result<T>) -> io::Result<T> {
    if answer.as_ref().is_err_and(is_denied) {
        let can_be_seen = |p: &&Path| !std::fs::symlink_metadata(p).is_err_and(|e| is_denied(&e));
        let closed = path.ancestors().find(can_be_seen).unwrap_or(path);
        CLOSED.with_borrow_mut(|all| all.insert(closed.components().collect()));
    }
    answer
}

pub(crate) fn is_dir(path: &Path) -> bool {
    noted(path, std::fs::metadata(path)).is_ok_and(|m| m.is_dir())
}

pub(crate) fn is_file(path: &Path) -> bool {
    noted(path, std::fs::metadata(path)).is_ok_and(|m| m.is_file())
}

pub(crate) fn look_at(path: &Path) -> io::Result<Metadata> {
    noted(path, std::fs::symlink_metadata(path))
}

pub(crate) fn list(dir: &Path) -> Vec<PathBuf> {
    let entries = noted(dir, std::fs::read_dir(dir));
    let entries = entries.into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).collect()
}

impl DiscoveredSource {
    pub fn closed_files(&self) -> Vec<PathBuf> {
        // why: SQLite reads no database without the two files beside it
        let names: &[&str] = if self.is_database() {
            &["", "-wal", "-shm"]
        } else {
            &[""]
        };
        let files = names.iter().map(|suffix| {
            let mut path = self.path.clone().into_os_string();
            path.push(suffix);
            PathBuf::from(path)
        });
        files
            .filter(|file| {
                let is_refused = || has_another_owner_than_its_folder(file);
                is_closed_file(file) || (!self.is_database() && is_refused())
            })
            .collect()
    }

    fn is_database(&self) -> bool {
        self.is_shared_database() || self.path.extension().is_some_and(|e| e == "sqlite")
    }
}

// why: such a log is refused, because anybody could have put it there
#[cfg(unix)]
fn has_another_owner_than_its_folder(log: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let owner = |path: &Path| std::fs::symlink_metadata(path).ok().map(|m| m.uid());
    log.parent().and_then(owner) != owner(log)
}

#[cfg(not(unix))]
fn has_another_owner_than_its_folder(_log: &Path) -> bool {
    false
}
