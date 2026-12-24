use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

pub const STARTED_BY: &str = "TAPEKEEP_STARTED_BY";
// why: the service files that 1.0.0 to 1.0.2 wrote stay in place after an update
const OLD_SERVICE_VARIABLE: &str = "TAPEKEEPD_SERVICE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartedBy {
    Service,
    Up,
    Hand,
}

impl StartedBy {
    pub const SERVICE: &str = "service";
    pub const UP: &str = "up";

    pub fn named(name: &str) -> Self {
        match name {
            Self::SERVICE => Self::Service,
            Self::UP => Self::Up,
            _ => Self::Hand,
        }
    }

    pub fn of_this_process() -> Self {
        Self::told(
            std::env::var(STARTED_BY).ok().as_deref(),
            std::env::var_os(OLD_SERVICE_VARIABLE).is_some(),
        )
    }

    fn told(name: Option<&str>, is_old_service: bool) -> Self {
        match name {
            Some(name) => Self::named(name),
            None if is_old_service => Self::Service,
            None => Self::Hand,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Service => Self::SERVICE,
            Self::Up => Self::UP,
            Self::Hand => "hand",
        }
    }
}
pub const MAX_NONCE_CHARS: usize = 128;
const MAX_FILE_BYTES: u64 = 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct ServerFile {
    pub pid: u32,
    pub address: SocketAddr,
    pub started_by: StartedBy,
    key: String,
}

impl fmt::Debug for ServerFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerFile")
            .field("pid", &self.pid)
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl ServerFile {
    pub fn path(db: &Path) -> io::Result<PathBuf> {
        beside(db, ".server")
    }

    pub fn write(db: &Path, address: SocketAddr, started_by: StartedBy) -> io::Result<Self> {
        let file = Self {
            pid: std::process::id(),
            address,
            started_by,
            key: random_hex()?,
        };
        let path = Self::path(db)?;
        let mut unfinished = path.clone().into_os_string();
        unfinished.push(format!(".new-{}", file.pid));
        let _ = fs::remove_file(&unfinished);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let written = options.open(&unfinished).and_then(|mut out| {
            out.write_all(file.text().as_bytes())?;
            fs::rename(&unfinished, &path)
        });
        if written.is_err() {
            let _ = fs::remove_file(&unfinished);
        }
        written.map(|()| file)
    }

    pub fn read(db: &Path) -> Option<Self> {
        let path = Self::path(db).ok()?;
        let mut options = OpenOptions::new();
        let file = refuse_links(options.read(true)).open(path).ok()?;
        if !is_private_and_mine(&file.metadata().ok()?) {
            return None;
        }
        let mut text = String::new();
        file.take(MAX_FILE_BYTES).read_to_string(&mut text).ok()?;
        let mut lines = text.lines();
        Some(Self {
            pid: lines.next()?.parse().ok()?,
            address: lines.next()?.parse().ok()?,
            key: lines.next().filter(|key| key.len() == 64)?.into(),
            started_by: StartedBy::named(lines.next().unwrap_or_default()),
        })
    }

    // why: a newer server of the same archive may have written its own file by now
    pub fn remove(&self, db: &Path) {
        if Self::read(db).as_ref() == Some(self)
            && let Ok(path) = Self::path(db)
        {
            let _ = fs::remove_file(path);
        }
    }

    pub fn reachable_at(&self) -> SocketAddr {
        let mut address = self.address;
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            });
        }
        address
    }

    pub fn prove(&self, nonce: &str, asked_at: SocketAddr) -> String {
        hex::encode(self.mac(nonce, asked_at).finalize().into_bytes())
    }

    pub fn is_proven_by(&self, proof: &str, nonce: &str) -> bool {
        hex::decode(proof).is_ok_and(|proof| {
            self.mac(nonce, self.reachable_at())
                .verify_slice(&proof)
                .is_ok()
        })
    }

    // why: with the address in it, a stranger cannot pass the question on to our server elsewhere
    fn mac(&self, nonce: &str, asked_at: SocketAddr) -> Hmac<Sha256> {
        let asked_at = SocketAddr::new(asked_at.ip().to_canonical(), asked_at.port());
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(self.key.as_bytes())
            .unwrap_or_else(|_| unreachable!("HMAC takes a key of any length"));
        mac.update(format!("tapekeepd\n{asked_at}\n{nonce}").as_bytes());
        mac
    }

    fn text(&self) -> String {
        let run_by = self.started_by.name();
        format!("{}\n{}\n{}\n{run_by}\n", self.pid, self.address, self.key)
    }
}

// why: the archive can be named through links, and both sides must find the same file
fn beside(db: &Path, suffix: &str) -> io::Result<PathBuf> {
    let mut path = fs::canonicalize(db)?.into_os_string();
    path.push(suffix);
    Ok(path.into())
}

const LOCK: &str = ".server.lock";

// why: the system drops the lock with the process, so it tells on every system whether a server lives
pub fn lock(db: &Path) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = refuse_links(&mut options).open(beside(db, LOCK)?)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    Running,
    Stopped,
    // why: some network folders cannot lock, and there "no lock" must not mean "no server"
    Unknown,
}

pub fn life(db: &Path) -> Life {
    let open = |path| refuse_links(OpenOptions::new().read(true)).open(path);
    match beside(db, LOCK).and_then(open) {
        Ok(lock) => match lock.try_lock_shared() {
            Ok(()) => Life::Stopped,
            Err(TryLockError::WouldBlock) => Life::Running,
            Err(TryLockError::Error(_)) => Life::Unknown,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Life::Stopped,
        Err(_) => Life::Unknown,
    }
}

#[cfg(unix)]
pub fn ask_to_stop(pid: u32) {
    use rustix::process::{Pid, Signal, kill_process};
    // why: 0 and negative numbers stand for whole groups of programs
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0);
    if let Some(pid) = pid.and_then(Pid::from_raw) {
        let _ = kill_process(pid, Signal::TERM);
    }
}

pub fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(hex::encode(bytes))
}

// why: in a shared folder anyone could leave a link here, or a pipe that never answers
#[cfg(unix)]
fn refuse_links(options: &mut OpenOptions) -> &mut OpenOptions {
    use rustix::fs::OFlags;
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed())
}

#[cfg(not(unix))]
fn refuse_links(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

// why: whoever owns the folder can swap the archive too, so only the user who runs this command counts
#[cfg(unix)]
fn is_private_and_mine(file: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let me = rustix::process::geteuid().as_raw();
    file.is_file() && file.uid() == me && file.mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn is_private_and_mine(file: &fs::Metadata) -> bool {
    file.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("my archive.db");
        fs::write(&db, "").unwrap();
        (dir, db)
    }

    fn at(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    #[test]
    fn a_proof_holds_for_one_question_one_address_and_one_start() {
        let (_dir, db) = archive();
        let ours = ServerFile::write(&db, at("127.0.0.1:7620"), StartedBy::Hand).unwrap();
        let read = ServerFile::read(&db).unwrap();
        assert_eq!(read, ours);
        let proof = ours.prove("a", at("127.0.0.1:7620"));
        assert!(read.is_proven_by(&proof, "a"));
        assert!(read.is_proven_by(&ours.prove("a", at("[::ffff:127.0.0.1]:7620")), "a"));
        assert!(!read.is_proven_by(&proof, "b"));
        for elsewhere in ["127.0.0.1:7621", "127.0.0.2:7620", "[::1]:7620"] {
            assert!(!read.is_proven_by(&ours.prove("a", at(elsewhere)), "a"));
        }
        for wrong in ["", "00", "not hex"] {
            assert!(!read.is_proven_by(wrong, "a"));
        }
        let next = ServerFile::write(&db, at("127.0.0.1:7620"), StartedBy::Service).unwrap();
        assert!(!next.is_proven_by(&proof, "a"));
        assert_eq!(
            ServerFile::read(&db).unwrap().started_by,
            StartedBy::Service
        );
        ours.remove(&db);
        assert!(ServerFile::read(&db).is_some());
        next.remove(&db);
        assert!(ServerFile::read(&db).is_none());
    }

    #[test]
    fn a_service_from_before_the_update_command_still_counts_as_one() {
        assert_eq!(StartedBy::told(None, true), StartedBy::Service);
        assert_eq!(StartedBy::told(None, false), StartedBy::Hand);
        assert_eq!(StartedBy::told(Some("up"), true), StartedBy::Up);
        assert_eq!(StartedBy::told(Some("service"), false), StartedBy::Service);
    }

    #[test]
    fn a_server_for_every_address_is_asked_on_this_computer() {
        let (_dir, db) = archive();
        let file = ServerFile::write(&db, at("0.0.0.0:7620"), StartedBy::Hand).unwrap();
        assert_eq!(file.reachable_at(), at("127.0.0.1:7620"));
        assert!(!file.is_proven_by(&file.prove("a", at("192.0.2.5:7620")), "a"));
    }

    #[test]
    fn unfinished_or_open_files_count_as_none() {
        let (_dir, db) = archive();
        assert!(ServerFile::read(&db).is_none());
        ServerFile::write(&db, at("127.0.0.1:7620"), StartedBy::Hand).unwrap();
        let path = ServerFile::path(&db).unwrap();
        assert!(!format!("{:?}", ServerFile::read(&db)).contains("key"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode));
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            mode(0o644).unwrap();
            assert!(ServerFile::read(&db).is_none());
            mode(0o600).unwrap();
            let moved = db.with_extension("moved");
            fs::rename(&path, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &path).unwrap();
            assert!(ServerFile::read(&db).is_none());
            fs::rename(&moved, &path).unwrap();
        }
        let whole = fs::read_to_string(&path).unwrap();
        for end in 0..whole.len() - "\nhand\n".len() {
            fs::write(&path, &whole[..end]).unwrap();
            assert!(ServerFile::read(&db).is_none(), "{end}");
        }
    }

    #[test]
    fn the_lock_shows_a_running_server() {
        let (_dir, db) = archive();
        assert_eq!(life(&db), Life::Stopped);
        let held = lock(&db).unwrap();
        assert!(held.is_some() && lock(&db).unwrap().is_none());
        assert_eq!(life(&db), Life::Running);
        drop(held);
        assert_eq!(life(&db), Life::Stopped);
        #[cfg(unix)]
        {
            let lock = beside(&db, LOCK).unwrap();
            fs::remove_file(&lock).unwrap();
            std::os::unix::fs::symlink(&lock, &lock).unwrap();
            assert_eq!(life(&db), Life::Unknown);
        }
    }
}
