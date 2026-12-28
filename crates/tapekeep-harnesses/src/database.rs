use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OpenFlags};

use crate::HarnessError;
use crate::safe_fs::{FileIdentity, SafeFsError, open_regular_path};

// why: SQLite opens a database, its -wal and its -shm by name, so a folder above them must not be swapped meanwhile
pub(crate) fn open_database(path: &Path, seen: &FileIdentity) -> Result<Connection, HarnessError> {
    open_with(path, seen, |real| {
        let conn = Connection::open_with_flags(
            real,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 100;")?;
        // why: the other two files are opened with the first read
        conn.query_row("PRAGMA schema_version", [], |_| Ok(()))?;
        Ok(conn)
    })
}

#[cfg(unix)]
fn open_with<T>(
    path: &Path,
    seen: &FileIdentity,
    open: impl Fn(&Path) -> rusqlite::Result<T>,
) -> Result<T, HarnessError> {
    const ATTEMPTS: usize = 12;

    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(TIMES_ARE_SURE_AFTER);
        }
        let real = without_links(path)?;
        let now = SystemTime::now();
        let before = folders_above(&real)?;
        if !stayed_in_place(&before, &before, now) {
            continue;
        }
        let opened = open(&real);
        let file = open_regular_path(&real, u64::MAX);
        if folders_above(&real).is_ok_and(|after| stayed_in_place(&before, &after, now)) {
            return if is_same_file(&file?.1, seen) {
                Ok(opened?)
            } else {
                Err(replaced(path))
            };
        }
    }
    Err(replaced(path))
}

// why: Windows does not rename or delete a folder while something in it is open without leave to delete
#[cfg(windows)]
fn open_with<T>(
    path: &Path,
    seen: &FileIdentity,
    open: impl Fn(&Path) -> rusqlite::Result<T>,
) -> Result<T, HarnessError> {
    use std::os::windows::fs::OpenOptionsExt;

    const SHARE_READ_AND_WRITE: u32 = 0x1 | 0x2;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let real = without_links(path)?;
    let _held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_AND_WRITE)
        .custom_flags(BACKUP_SEMANTICS)
        .open(real.parent().unwrap_or(&real))?;
    let opened = open(&real);
    if !is_same_file(&open_regular_path(&real, u64::MAX)?.1, seen) {
        return Err(replaced(path));
    }
    Ok(opened?)
}

fn is_same_file(now: &FileIdentity, seen: &FileIdentity) -> bool {
    (now.dev_id, now.inode) == (seen.dev_id, seen.inode)
}

fn replaced(path: &Path) -> HarnessError {
    let why = "the file or a folder above it was replaced while it was opened";
    SafeFsError::RejectedFile(path.display().to_string(), why.into()).into()
}

fn without_links(path: &Path) -> std::io::Result<PathBuf> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return std::path::absolute(path);
    };
    let folder = std::fs::canonicalize(folder)?;
    // why: SQLite does not take the long form that Windows gives a real name
    let short = folder
        .to_str()
        .and_then(|f| f.strip_prefix(r"\\?\"))
        .filter(|f| f.as_bytes().get(1) == Some(&b':'))
        .map(PathBuf::from);
    Ok(short.unwrap_or(folder).join(name))
}

// why: file times move in steps of up to 10 ms, so a second change this soon could keep the same time
#[cfg(unix)]
const TIMES_ARE_SURE_AFTER: Duration = Duration::from_millis(30);

#[cfg(unix)]
struct Folder {
    place: (u64, u64),
    is_folder: bool,
    changed_at: SystemTime,
}

#[cfg(unix)]
fn folders_above(file: &Path) -> std::io::Result<Vec<Folder>> {
    use std::os::unix::fs::MetadataExt;

    let folders = file.ancestors().skip(1);
    folders
        .map(|folder| {
            let meta = std::fs::symlink_metadata(folder)?;
            let secs = u64::try_from(meta.ctime()).unwrap_or(0);
            let nanos = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
            Ok(Folder {
                place: (meta.dev(), meta.ino()),
                is_folder: meta.is_dir(),
                changed_at: SystemTime::UNIX_EPOCH + Duration::new(secs, nanos),
            })
        })
        .collect()
}

// why: a rename changes the time of the folder and of the one above it. Only one of the two has to stay, as many
// folders change without a rename: /tmp always, and the database's own when SQLite makes a file in it
#[cfg(unix)]
fn stayed_in_place(before: &[Folder], after: &[Folder], began_at: SystemTime) -> bool {
    let is_unchanged = |n: usize| {
        let at = before[n].changed_at;
        let is_sure = began_at
            .duration_since(at)
            .map_or(true, |age| age >= TIMES_ARE_SURE_AFTER);
        is_sure && at == after[n].changed_at
    };
    before.len() == after.len()
        && before
            .iter()
            .zip(after)
            .all(|(b, a)| a.is_folder && a.place == b.place)
        && (1..before.len()).all(|n| is_unchanged(n) || is_unchanged(n - 1))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn database(folder: &Path, says: &str) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let path = folder.join("chats.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; CREATE TABLE t (says TEXT); INSERT INTO t VALUES ('{says}');"
        ))
        .unwrap();
        // why: the text then stands in the -wal file only
        std::mem::forget(conn);
        path
    }

    fn says(conn: &Connection) -> String {
        conn.query_row("SELECT says FROM t", [], |r| r.get(0))
            .unwrap()
    }

    fn identity(path: &Path) -> FileIdentity {
        open_regular_path(path, u64::MAX).unwrap().1
    }

    #[test]
    fn a_database_and_its_newest_messages_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(&dir.path().join("a/b"), "mine");
        let conn = open_database(&path, &identity(&path)).unwrap();
        assert_eq!(says(&conn), "mine");
        assert!(conn.execute("INSERT INTO t VALUES ('x')", []).is_err());
    }

    #[test]
    fn another_file_in_the_same_place_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(&dir.path().join("a"), "mine");
        let other = database(&dir.path().join("b"), "theirs");
        let refused = open_database(&path, &identity(&other));
        assert!(refused.is_err_and(|e| e.to_string().contains("was replaced")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_above_the_folder_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        database(&dir.path().join("disk/tool/chats"), "mine");
        std::os::unix::fs::symlink(dir.path().join("disk/tool"), dir.path().join("tool")).unwrap();
        let path = dir.path().join("tool/chats/chats.db");
        let conn = open_database(&path, &identity(&path)).unwrap();
        assert_eq!(says(&conn), "mine");
    }

    #[cfg(unix)]
    struct Swapped {
        chats: PathBuf,
        link: PathBuf,
        aside: PathBuf,
    }

    #[cfg(unix)]
    impl Swapped {
        fn in_folder(root: &Path) -> (PathBuf, Self) {
            let path = database(&root.join("mine/chats"), "mine");
            database(&root.join("theirs"), "theirs");
            let link = root.join("mine/link");
            std::os::unix::fs::symlink(root.join("theirs"), &link).unwrap();
            let (chats, aside) = (root.join("mine/chats"), root.join("mine/aside"));
            (path, Self { chats, link, aside })
        }

        fn swap(&self) {
            std::fs::rename(&self.chats, &self.aside).unwrap();
            std::fs::rename(&self.link, &self.chats).unwrap();
        }

        fn put_back(&self) {
            std::fs::rename(&self.chats, &self.link).unwrap();
            std::fs::rename(&self.aside, &self.chats).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_while_sqlite_opens_the_file_is_noticed() {
        for is_put_back in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (path, folder) = Swapped::in_folder(dir.path());
            let seen = identity(&path);
            let read_wrong = std::cell::Cell::new(false);
            let refused = open_with(&path, &seen, |real| {
                if !folder.chats.is_symlink() {
                    folder.swap();
                }
                let says = says(&Connection::open(real)?);
                read_wrong.set(read_wrong.get() || says == "theirs");
                if is_put_back {
                    folder.put_back();
                }
                Ok(says)
            });
            assert!(refused.is_err(), "{refused:?}");
            assert!(read_wrong.get());
            if !is_put_back {
                folder.put_back();
            }
            assert_eq!(says(&open_database(&path, &seen).unwrap()), "mine");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_other_programs_use_all_the_time_is_fine() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let path = database(&home.join("tool/chats"), "mine");
        let seen = identity(&path);
        let is_over = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while !is_over.load(Ordering::Relaxed) {
                    std::fs::write(home.join("other"), "x").unwrap();
                    std::fs::remove_file(home.join("other")).unwrap();
                }
            });
            let opened = open_database(&path, &seen).map(|conn| says(&conn));
            is_over.store(true, Ordering::Relaxed);
            assert_eq!(opened.unwrap(), "mine");
        });
    }
}
