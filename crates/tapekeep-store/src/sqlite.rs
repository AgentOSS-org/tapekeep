use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, named_params, params};
use tapekeep_auth::{OperatorRole, TokenScope, validate_handle};
use tapekeep_schema::observability::SqlQueryResponse;
use tapekeep_schema::{
    BatchEnvelope, IngestAck, SessionLink, ToolCallRecord, UPGRADE_LOCK, UPGRADE_NOTICE,
    Visibility, ZSTD_DICT_V1_ID, derive_tool_call_uid, new_ulid, sha256_bytes,
    zstd_compress_adaptive,
};

use crate::copies::{
    EventCopy, ToolState, count_markers, hides_cut_secret, merge, only_raw_differs,
};
use crate::db::{Db, SqliteDb, Work, done_at_once};
use crate::observability::{
    Backend, Observer, RAISE_SECRET_SEVERITY_SQL, TABLES_DDL, add_measures,
};
use crate::signals::{after_upload, seed_built_ins};
use crate::sql_guard::CheckedQuery;
use crate::sql_run::run_on_sqlite;
use crate::{
    ArchiveStats, ArchiveStore, AuditEntry, CallerContext, CompactReport, CountRow, DisabledUser,
    EnabledUser, FAILED_STATUSES_SQL, FailureAggregate, Family, FamilySql, MAX_EVENTS_PER_PAGE,
    MAX_SESSIONS_PER_PAGE, NewAuditEntry, NewCopy, OperatorRecord, Owner, PRIVATE_ID_MARK,
    PageStart, RESULT_EVENT_SQL, SameCall, SessionCounts, SessionDetail, SessionFilter,
    SessionName, SessionSummary, SpanNumbers, StorageDiagnostics, StoreError, StoredEvent,
    TeamRecord, TokenSummary, UsageRecord, below_a_chat_sql, below_sql, call_id,
    chat_with_failed_sub_agent_sql, count_increments, event_copy, is_result_event,
    markers_in_stored_raw, name_results_sql, parent_joined, repair_tool_counts_sql, search_words,
    tool_counts_sql, tool_status, unknown_start, usage_increase, usage_values,
};

const SQLITE_SETTINGS: &str = "
PRAGMA busy_timeout = 5000;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
";

const SQLITE_SCHEMA_DDL: &str = "
CREATE TABLE IF NOT EXISTS teams (
    team_id        TEXT PRIMARY KEY,
    slug           TEXT NOT NULL UNIQUE,
    display_name   TEXT NOT NULL,
    default_vis    TEXT NOT NULL DEFAULT 'team' CHECK (default_vis IN ('private','team')),
    retention_days INTEGER,
    created_at     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS operators (
    operator_id    TEXT PRIMARY KEY,
    handle         TEXT NOT NULL UNIQUE,
    password_hash  TEXT NOT NULL,
    role           TEXT NOT NULL CHECK (role IN ('owner','admin','member','auditor')),
    created_at     TEXT NOT NULL,
    disabled_at    TEXT
);

CREATE TABLE IF NOT EXISTS operator_teams (
    operator_id    TEXT NOT NULL REFERENCES operators(operator_id),
    team_id        TEXT NOT NULL REFERENCES teams(team_id),
    team_role      TEXT NOT NULL CHECK (team_role IN ('admin','member','viewer')),
    PRIMARY KEY (operator_id, team_id)
);

CREATE TABLE IF NOT EXISTS operator_sessions (
    session_hash   BLOB PRIMARY KEY,
    operator_id    TEXT NOT NULL REFERENCES operators(operator_id),
    created_at     TEXT NOT NULL,
    expires_at     TEXT NOT NULL,
    revoked_at     TEXT,
    ip_prefix      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
    token_id           TEXT PRIMARY KEY,
    token_hash         BLOB NOT NULL UNIQUE,
    token_prefix       TEXT NOT NULL,
    owner_operator_id  TEXT NOT NULL REFERENCES operators(operator_id),
    team_id            TEXT NOT NULL REFERENCES teams(team_id),
    actor_handle       TEXT NOT NULL,
    scope              TEXT NOT NULL CHECK (scope IN ('ingest','read','mcp_read','export','admin')),
    allowed_repos_json TEXT,
    created_at         TEXT NOT NULL,
    expires_at         TEXT,
    revoked_at         TEXT,
    last_used_at       TEXT
);

CREATE TABLE IF NOT EXISTS sessions (
    session_uid             TEXT PRIMARY KEY,
    team_id                 TEXT NOT NULL REFERENCES teams(team_id),
    actor_handle            TEXT NOT NULL,
    visibility              TEXT NOT NULL CHECK (visibility IN ('private','team')),
    harness                 TEXT NOT NULL,
    external_session_id     TEXT NOT NULL,
    parent_session_uid      TEXT,
    parent_link             TEXT,
    parent_call_id          TEXT,
    title                   TEXT NOT NULL DEFAULT '',
    repo_slug               TEXT,
    git_branch              TEXT,
    cwd_hash                TEXT,
    primary_model           TEXT,
    started_at              TEXT NOT NULL,
    ended_at                TEXT NOT NULL,
    event_count             INTEGER NOT NULL DEFAULT 0,
    tool_call_count         INTEGER NOT NULL DEFAULT 0,
    error_count             INTEGER NOT NULL DEFAULT 0,
    input_tokens            INTEGER NOT NULL DEFAULT 0,
    output_tokens           INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens       INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens      INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens        INTEGER NOT NULL DEFAULT 0,
    redactor_version        TEXT NOT NULL,
    ruleset_sha256          TEXT NOT NULL,
    first_ingested_at       TEXT NOT NULL,
    last_ingested_at        TEXT NOT NULL,
    seen_from               TEXT
);
CREATE INDEX IF NOT EXISTS idx_sessions_team_started ON sessions(team_id, started_at DESC, session_uid);
CREATE INDEX IF NOT EXISTS idx_sessions_repo_started ON sessions(team_id, repo_slug, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_actor_started ON sessions(team_id, actor_handle, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_harness_started ON sessions(team_id, harness, started_at DESC);

CREATE TABLE IF NOT EXISTS ingest_batches (
    batch_idempotency_key TEXT PRIMARY KEY,
    token_id              TEXT NOT NULL REFERENCES tokens(token_id),
    team_id               TEXT NOT NULL REFERENCES teams(team_id),
    actor_handle          TEXT NOT NULL,
    client_id             TEXT NOT NULL,
    redactor_version      TEXT NOT NULL,
    ruleset_sha256        TEXT NOT NULL,
    redaction_counts_json TEXT NOT NULL,
    accepted_count        INTEGER NOT NULL,
    dedup_count           INTEGER NOT NULL,
    received_at           TEXT NOT NULL,
    content_sha256        BLOB
);

CREATE TABLE IF NOT EXISTS events (
    event_uid             TEXT PRIMARY KEY,
    session_uid           TEXT NOT NULL REFERENCES sessions(session_uid),
    team_id               TEXT NOT NULL,
    seq_num               INTEGER NOT NULL,
    parent_event_uid      TEXT,
    event_kind            TEXT NOT NULL,
    role                  TEXT,
    model                 TEXT,
    occurred_at           TEXT NOT NULL,
    ingested_at           TEXT NOT NULL,
    text_body             TEXT NOT NULL DEFAULT '',
    raw_zstd              BLOB NOT NULL,
    raw_sha256            BLOB NOT NULL,
    raw_bytes_uncomp      INTEGER NOT NULL,
    zstd_dict_id          INTEGER NOT NULL DEFAULT 0,
    redaction_count       INTEGER NOT NULL DEFAULT 0,
    batch_key             TEXT NOT NULL REFERENCES ingest_batches(batch_idempotency_key)
);
CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_uid, seq_num ASC);
CREATE INDEX IF NOT EXISTS idx_events_session_size ON events(session_uid, raw_bytes_uncomp, LENGTH(raw_zstd));
CREATE INDEX IF NOT EXISTS idx_events_team_occurred ON events(team_id, occurred_at DESC, event_uid);

CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
    text_body,
    content='events',
    content_rowid='rowid'
);

CREATE TRIGGER IF NOT EXISTS events_ai AFTER INSERT ON events BEGIN
    INSERT INTO events_fts(rowid, text_body) VALUES (new.rowid, new.text_body);
END;

CREATE TRIGGER IF NOT EXISTS events_au AFTER UPDATE OF text_body ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, text_body) VALUES ('delete', old.rowid, old.text_body);
    INSERT INTO events_fts(rowid, text_body) VALUES (new.rowid, new.text_body);
END;

CREATE TABLE IF NOT EXISTS tool_calls (
    tool_call_uid      TEXT PRIMARY KEY,
    event_uid          TEXT NOT NULL REFERENCES events(event_uid),
    session_uid        TEXT NOT NULL REFERENCES sessions(session_uid),
    team_id            TEXT NOT NULL,
    harness            TEXT NOT NULL,
    tool_name          TEXT NOT NULL,
    call_id            TEXT,
    status             TEXT NOT NULL,
    exit_code          INTEGER,
    error_fingerprint  TEXT,
    error_summary      TEXT,
    duration_ms        INTEGER,
    occurred_at        TEXT NOT NULL,
    started_session_uid TEXT
);
CREATE INDEX IF NOT EXISTS idx_tool_calls_failures ON tool_calls(team_id, status, error_fingerprint, occurred_at DESC);
CREATE INDEX IF NOT EXISTS idx_tool_calls_session ON tool_calls(session_uid, occurred_at ASC);

CREATE TABLE IF NOT EXISTS usage_tokens (
    usage_dedup_key    TEXT PRIMARY KEY,
    session_uid        TEXT NOT NULL REFERENCES sessions(session_uid),
    event_uid          TEXT NOT NULL REFERENCES events(event_uid),
    team_id            TEXT NOT NULL,
    actor_handle       TEXT NOT NULL,
    harness            TEXT NOT NULL,
    model              TEXT NOT NULL,
    input_tokens       INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens   INTEGER NOT NULL DEFAULT 0,
    occurred_at        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tool_calls_event ON tool_calls(event_uid);
CREATE INDEX IF NOT EXISTS idx_tool_calls_call ON tool_calls(session_uid, call_id);
CREATE INDEX IF NOT EXISTS idx_usage_event ON usage_tokens(event_uid);
CREATE INDEX IF NOT EXISTS idx_usage_team_model ON usage_tokens(team_id, model, occurred_at DESC);

CREATE TABLE IF NOT EXISTS files_touched (
    event_uid          TEXT NOT NULL REFERENCES events(event_uid),
    session_uid        TEXT NOT NULL REFERENCES sessions(session_uid),
    team_id            TEXT NOT NULL,
    path_rel           TEXT NOT NULL,
    op                 TEXT NOT NULL,
    occurred_at        TEXT NOT NULL,
    PRIMARY KEY (event_uid, path_rel, op)
);
CREATE INDEX IF NOT EXISTS idx_files_session ON files_touched(session_uid);
CREATE INDEX IF NOT EXISTS idx_files_team_path ON files_touched(team_id, path_rel, occurred_at DESC);

CREATE TABLE IF NOT EXISTS audit_log (
    audit_seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at        TEXT NOT NULL,
    actor_type         TEXT NOT NULL,
    actor_id           TEXT NOT NULL,
    actor_handle       TEXT NOT NULL,
    action             TEXT NOT NULL,
    target_type        TEXT,
    target_id          TEXT,
    outcome            TEXT NOT NULL,
    detail_json        TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_audit_occurred ON audit_log(occurred_at DESC, audit_seq DESC);
";

pub const CURRENT_SQLITE_SCHEMA_VERSION: i64 = 9;

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let found = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .flatten()
        .any(|c| c == col);
    Ok(found)
}

fn missing_columns(conn: &Connection) -> Result<Vec<&'static str>, StoreError> {
    let mut pending_sql: Vec<&'static str> = Vec::new();
    if !table_has_column(conn, "sessions", "title")? {
        pending_sql.push("ALTER TABLE sessions ADD COLUMN title TEXT NOT NULL DEFAULT ''");
    }
    if !table_has_column(conn, "sessions", "seen_from")? {
        pending_sql.push("ALTER TABLE sessions ADD COLUMN seen_from TEXT");
    }
    if !table_has_column(conn, "sessions", "parent_link")? {
        pending_sql.push("ALTER TABLE sessions ADD COLUMN parent_link TEXT");
    }
    if !table_has_column(conn, "sessions", "parent_call_id")? {
        pending_sql.push("ALTER TABLE sessions ADD COLUMN parent_call_id TEXT");
    }
    if !table_has_column(conn, "tool_calls", "started_session_uid")? {
        pending_sql.push("ALTER TABLE tool_calls ADD COLUMN started_session_uid TEXT");
    }
    if !table_has_column(conn, "ingest_batches", "content_sha256")? {
        pending_sql.push("ALTER TABLE ingest_batches ADD COLUMN content_sha256 BLOB");
    }
    for (column, alter) in [
        (
            "duration_ms",
            "ALTER TABLE events ADD COLUMN duration_ms INTEGER",
        ),
        ("ttft_ms", "ALTER TABLE events ADD COLUMN ttft_ms INTEGER"),
        ("cost_usd", "ALTER TABLE events ADD COLUMN cost_usd REAL"),
        ("span_kind", "ALTER TABLE events ADD COLUMN span_kind TEXT"),
        (
            "cost_estimated",
            "ALTER TABLE events ADD COLUMN cost_estimated INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !table_has_column(conn, "events", column)? {
            pending_sql.push(alter);
        }
    }
    for (table, alter) in [
        (
            "teams",
            "ALTER TABLE teams ADD COLUMN workspace_id TEXT NOT NULL DEFAULT 'default'",
        ),
        (
            "operators",
            "ALTER TABLE operators ADD COLUMN workspace_id TEXT NOT NULL DEFAULT 'default'",
        ),
        (
            "tokens",
            "ALTER TABLE tokens ADD COLUMN workspace_id TEXT NOT NULL DEFAULT 'default'",
        ),
        (
            "sessions",
            "ALTER TABLE sessions ADD COLUMN workspace_id TEXT NOT NULL DEFAULT 'default'",
        ),
        (
            "audit_log",
            "ALTER TABLE audit_log ADD COLUMN workspace_id TEXT NOT NULL DEFAULT 'default'",
        ),
    ] {
        if !table_has_column(conn, table, "workspace_id")? {
            pending_sql.push(alter);
        }
    }
    Ok(pending_sql)
}

fn sqlite_version(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

fn ensure_sqlite_migrations(conn: &Connection) -> Result<(), StoreError> {
    let indexes = [
        crate::PARENT_INDEX_SQL,
        crate::STARTED_INDEX_SQL,
        crate::SPAN_INDEX_SQL,
    ];
    let is_current = sqlite_version(conn)? >= CURRENT_SQLITE_SCHEMA_VERSION;
    if is_current && missing_columns(conn)?.is_empty() {
        for index in indexes {
            conn.execute(index, [])?;
        }
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for stmt in missing_columns(&tx)? {
        tx.execute(stmt, [])?;
    }
    let user_version = sqlite_version(&tx)?;
    if user_version < 3 {
        tx.execute_batch(&repair_tool_counts_sql())?;
    }
    if user_version < 4 {
        tx.execute_batch(crate::LINK_OF_OLD_ROWS_SQL)?;
    }
    if user_version < 8 {
        tx.execute(crate::DROP_OLD_SPAN_INDEX_SQL, [])?;
    }
    if user_version < 9 {
        tx.execute_batch(RAISE_SECRET_SEVERITY_SQL)?;
    }
    if user_version < CURRENT_SQLITE_SCHEMA_VERSION {
        tx.pragma_update(None, "user_version", CURRENT_SQLITE_SCHEMA_VERSION)?;
    }
    for index in indexes {
        tx.execute(index, [])?;
    }
    tx.commit()?;
    Ok(())
}

fn repair_false_tokens(conn: &Connection) -> Result<(), StoreError> {
    let is_false = crate::has_false_tokens_sql();
    let sql = format!("SELECT EXISTS (SELECT 1 FROM sessions WHERE {is_false})");
    if !conn.query_row(&sql, [], |r| r.get(0))? {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch(&crate::repair_false_tokens_sql())?;
    tx.commit()?;
    Ok(())
}

fn create_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(SQLITE_SETTINGS)?;
    if table_has_column(conn, "teams", "team_id")? {
        conn.execute_batch(SQLITE_SCHEMA_DDL)?;
        conn.execute_batch(TABLES_DDL)?;
        return Ok(());
    }
    // why: each commit waits for the disk, and one per table makes a first start take half a minute on a slow one
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch(SQLITE_SCHEMA_DDL)?;
    tx.execute_batch(TABLES_DDL)?;
    tx.commit()?;
    Ok(())
}

fn needs_upgrade(conn: &Connection) -> Result<bool, StoreError> {
    let has_sessions: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
        [],
        |r| r.get(0),
    )?;
    Ok(has_sessions
        && (sqlite_version(conn)? < CURRENT_SQLITE_SCHEMA_VERSION
            || !missing_columns(conn)?.is_empty()))
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

struct Upgrade {
    _only_one: std::fs::File,
}

impl Upgrade {
    // why: a second program that opens the archive meanwhile would delete or keep a half copy
    fn begin(conn: &Connection, path: &Path) -> Result<Option<Self>, StoreError> {
        if !needs_upgrade(conn)? {
            return Ok(None);
        }
        let failed = |e: std::io::Error| {
            StoreError::Conflict(format!("could not start upgrading the archive: {e}"))
        };
        let lock = std::fs::File::create(beside(path, UPGRADE_LOCK)).map_err(failed)?;
        if lock.try_lock().is_err() {
            eprintln!("{UPGRADE_NOTICE}another Tapekeep is already doing it. Waiting for it.");
            lock.lock().map_err(failed)?;
            if !needs_upgrade(conn)? {
                return Ok(None);
            }
        }
        let copy = beside(path, &format!(".pre-v{CURRENT_SQLITE_SCHEMA_VERSION}.bak"));
        if copy.exists() {
            eprintln!(
                "{UPGRADE_NOTICE}this can take a few minutes. There is a backup copy already: {}",
                copy.display()
            );
        } else {
            remove_unfinished_copy(&copy);
            let size = conn
                .query_row(
                    "SELECT (page_count - freelist_count) * page_size
                 FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
                    [],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0)
                .cast_unsigned();
            let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
            let free = fs4::available_space(folder.unwrap_or(Path::new("."))).map_err(failed)?;
            check_room(size, free, path)?;
            eprintln!(
                "{UPGRADE_NOTICE}first a backup copy ({}), this can take a few minutes. The server answers when the upgrade is finished.",
                size_text(size)
            );
            vacuum_into_file(conn, &copy)?;
            eprintln!("Backup copy saved: {}", copy.display());
        }
        Ok(Some(Self { _only_one: lock }))
    }
}

fn check_room(copy: u64, free: u64, path: &Path) -> Result<(), StoreError> {
    // why: the upgrade writes to the archive too, so a copy that just fits would fill the disk
    let needed = copy + copy / 10 + 50_000_000;
    if free >= needed {
        return Ok(());
    }
    Err(StoreError::DiskFull(format!(
        "the archive {} needs an upgrade, and there is not enough free disk space for a backup copy first: {} needed, {} free. Nothing was changed. Free some space and start Tapekeep again.",
        path.display(),
        size_text(needed),
        size_text(free)
    )))
}

fn size_text(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => "less than 1 MB".into(),
        1_000_000..1_000_000_000 => format!("{} MB", bytes / 1_000_000),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn unfinished_copy(dest: &Path) -> PathBuf {
    dest.with_extension("bak.tmp")
}

// why: SQLite would play a leftover journal back into the new copy
fn remove_unfinished_copy(dest: &Path) {
    let tmp = unfinished_copy(dest);
    let _ = std::fs::remove_file(beside(&tmp, "-journal"));
    let _ = std::fs::remove_file(tmp);
}

fn resolved(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    match (
        std::fs::canonicalize(folder.unwrap_or(Path::new("."))),
        path.file_name(),
    ) {
        (Ok(folder), Some(name)) => folder.join(name),
        _ => path.to_path_buf(),
    }
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b))
            && (a.dev(), a.ino()) == (b.dev(), b.ino())
        {
            return true;
        }
    }
    resolved(a) == resolved(b)
}

fn refuse_own_files(conn: &Connection, dest: &Path) -> Result<(), StoreError> {
    let Some(db) = conn.path().filter(|p| !p.is_empty()).map(Path::new) else {
        return Ok(());
    };
    // why: the unfinished copy is deleted before it is written, so it must not be the archive either
    for target in [dest, unfinished_copy(dest).as_path()] {
        for suffix in ["", "-wal", "-shm"] {
            if is_same_file(target, &beside(db, suffix)) {
                return Err(StoreError::Conflict(format!(
                    "a copy at {} would overwrite the archive {} itself. Nothing was changed. Choose another file.",
                    dest.display(),
                    db.display()
                )));
            }
        }
    }
    Ok(())
}

fn vacuum_into_file(conn: &Connection, dest: &Path) -> Result<(), StoreError> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    refuse_own_files(conn, dest)?;
    let tmp = unfinished_copy(dest);
    remove_unfinished_copy(dest);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| StoreError::Postgres(format!("creating the backup copy failed: {e}")))?;
    }
    let tmp_str = tmp
        .to_str()
        .ok_or_else(|| StoreError::Postgres("non-UTF8 backup destination path".into()))?;
    conn.execute("VACUUM INTO ?1", params![tmp_str])?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    // why: after a power cut, a renamed file may be there without its content
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .and_then(|f| f.sync_all())
        .map_err(|e| StoreError::Postgres(format!("saving the backup copy failed: {e}")))?;
    std::fs::rename(&tmp, dest)
        .map_err(|e| StoreError::Postgres(format!("atomic backup rename failed: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

// why: a folder that was there before may be shared, so only a new one becomes private
fn create_private_folder_for(path: &Path) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
}

fn check_is_backup(conn: &Connection, src: &Path) -> Result<(), StoreError> {
    let refuse = |why: &str| {
        StoreError::Conflict(format!(
            "{} cannot be restored: {why}. Nothing was changed.",
            src.display()
        ))
    };
    let unreadable = |e: rusqlite::Error| refuse(&format!("it cannot be read as a database ({e})"));
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(unreadable)?;
    if integrity != "ok" {
        return Err(refuse(&format!("it is damaged ({integrity})")));
    }
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name IN ('teams', 'sessions', 'events', 'operators')",
            [],
            |r| r.get(0),
        )
        .map_err(unreadable)?;
    let version = sqlite_version(conn)?;
    if tables != 4 || version < 1 {
        return Err(refuse("it is not a Tapekeep backup"));
    }
    if version > CURRENT_SQLITE_SCHEMA_VERSION {
        return Err(refuse(
            "a newer Tapekeep made it. Update Tapekeep first, then restore it",
        ));
    }
    Ok(())
}

fn reserve_safety_copy(db_path: &Path, now: DateTime<Utc>) -> Result<PathBuf, StoreError> {
    let time = now.format("%Y%m%dT%H%M%SZ");
    let mut count = 1u32;
    loop {
        let copy = match count {
            1 => beside(db_path, &format!(".pre-restore-{time}.bak")),
            _ => beside(db_path, &format!(".pre-restore-{time}-{count}.bak")),
        };
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&copy);
        match made {
            Ok(_) => return Ok(copy),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => count += 1,
            Err(e) => {
                return Err(StoreError::Conflict(format!(
                    "could not create the safety copy {}: {e}. Nothing was restored.",
                    copy.display()
                )));
            }
        }
    }
}

fn save_before_restore(db_path: &Path) -> Result<Option<PathBuf>, StoreError> {
    if !db_path.is_file() {
        return Ok(None);
    }
    let copy = reserve_safety_copy(db_path, Utc::now())?;
    // why: the newest chats may be only in the -wal file, and SQLite reads that one too
    let saved = Connection::open(db_path)
        .map_err(StoreError::from)
        .and_then(|conn| vacuum_into_file(&conn, &copy));
    if let Err(e) = saved {
        remove_unfinished_copy(&copy);
        let _ = std::fs::remove_file(&copy);
        return Err(StoreError::Conflict(format!(
            "could not make a safety copy of {db}, so nothing was restored: {e}. If that archive is damaged, move it to another folder together with {db}-wal and {db}-shm, then restore again.",
            db = db_path.display()
        )));
    }
    Ok(Some(copy))
}

fn swap_in(restored: &Path, db_path: &Path) -> Result<(), StoreError> {
    // why: SQLite would play a leftover log of the old archive into the restored one
    for suffix in ["-wal", "-shm", "-journal"] {
        let old = beside(db_path, suffix);
        if let Err(e) = std::fs::remove_file(&old)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(StoreError::Conflict(format!(
                "could not remove {}, so nothing was restored: {e}",
                old.display()
            )));
        }
    }
    std::fs::rename(restored, db_path).map_err(|e| {
        StoreError::Conflict(format!(
            "could not put the backup in the place of {}: {e}",
            db_path.display()
        ))
    })
}

const MAX_READERS: usize = 4;

struct Readers {
    idle: Mutex<Vec<Connection>>,
    slots: Arc<tokio::sync::Semaphore>,
}

impl Default for Readers {
    fn default() -> Self {
        Self {
            idle: Mutex::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_READERS)),
        }
    }
}

fn open_reader(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    readers: Arc<Readers>,
    db_path: Option<std::path::PathBuf>,
    observer: Observer,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("db_path", &self.db_path)
            .finish_non_exhaustive()
    }
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        create_private_folder_for(path);
        let mut conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let upgrade = Upgrade::begin(&conn, path)?;
        create_schema(&conn)?;
        ensure_sqlite_migrations(&conn)?;
        repair_false_tokens(&conn)?;
        done_at_once(seed_built_ins(&SqliteDb::new(&mut conn), None))?;
        drop(upgrade);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            readers: Arc::default(),
            db_path: Some(path.to_path_buf()),
            observer: Observer::default(),
        })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        create_schema(&conn)?;
        ensure_sqlite_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            readers: Arc::default(),
            db_path: None,
            observer: Observer::default(),
        })
    }

    pub fn backup_to(&self, dest: &Path) -> Result<(), StoreError> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        vacuum_into_file(&guard, dest)
    }

    pub fn restore_from(
        db_path: &Path,
        src: &Path,
    ) -> Result<Option<std::path::PathBuf>, StoreError> {
        if !src.is_file() {
            return Err(StoreError::NotFound(format!(
                "backup file '{}' does not exist",
                src.display()
            )));
        }
        if std::fs::metadata(src).is_ok_and(|m| m.len() == 0) {
            return Err(StoreError::Conflict(format!(
                "{} cannot be restored: the file is empty. Nothing was changed.",
                src.display()
            )));
        }
        let tmp = beside(db_path, &format!(".restore-{}.tmp", new_ulid()));
        let restored = open_reader(src)
            .and_then(|source| {
                check_is_backup(&source, src)?;
                create_private_folder_for(db_path);
                // why: the source is read whole before anything is written that could be the source itself
                vacuum_into_file(&source, &tmp)
            })
            .and_then(|()| save_before_restore(db_path))
            .and_then(|copy| swap_in(&tmp, db_path).map(|()| copy));
        if restored.is_err() {
            remove_unfinished_copy(&tmp);
            let _ = std::fs::remove_file(&tmp);
        }
        restored
    }

    async fn run_blocking<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard)
        })
        .await
        .map_err(|e| StoreError::Postgres(format!("blocking pool error: {e}")))?
    }

    // why: SQLite waits longer and longer between tries, so a busy server could shut out a command for good
    async fn run_urgent<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        self.run_blocking(move |conn| {
            conn.busy_handler(Some(|tries| {
                std::thread::sleep(std::time::Duration::from_millis(1));
                tries < 30_000
            }))?;
            let done = f(conn);
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            match done {
                Err(StoreError::Sqlite(e)) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
                    Err(StoreError::Conflict("the archive was busy the whole time, so NOTHING was changed. Try again, or stop tapekeepd first.".into()))
                }
                done => done,
            }
        })
        .await
    }

    // why: reads get their own connections, so a slow one holds up neither uploads nor other people
    async fn read<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        if self.db_path.is_none() {
            return self.run_blocking(move |conn| f(conn)).await;
        }
        self.read_with(move |conn| {
            let snapshot = conn.transaction()?;
            f(&snapshot)
        })
        .await
    }

    async fn read_with<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let path = self.db_path.clone().unwrap_or_default();
        let readers = Arc::clone(&self.readers);
        let slot = Arc::clone(&self.readers.slots)
            .acquire_owned()
            .await
            .map_err(|e| StoreError::Postgres(format!("reader pool closed: {e}")))?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let idle = readers.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let mut conn = match idle {
                Some(conn) => conn,
                None => open_reader(&path)?,
            };
            let out = f(&mut conn);
            readers
                .idle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(conn);
            out
        })
        .await
        .map_err(|e| StoreError::Postgres(format!("blocking pool error: {e}")))?
    }
}

fn finish_change<T>(conn: &Connection, done: Result<T, StoreError>) -> Result<T, StoreError> {
    let end = if done.is_ok() { "COMMIT" } else { "ROLLBACK" };
    let ended = conn.execute_batch(end);
    if ended.is_err() && !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    let done = done?;
    ended?;
    Ok(done)
}

fn in_one_change<T>(
    conn: &mut Connection,
    work: impl FnOnce(&mut Connection) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let done = work(conn);
    finish_change(conn, done)
}

#[async_trait]
impl Backend for SqliteStore {
    fn observer(&self) -> &Observer {
        &self.observer
    }

    async fn change<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn Db) -> Work<'a, T> + Send + 'static,
    {
        self.run_blocking(move |conn| {
            in_one_change(conn, |conn| done_at_once(work(&SqliteDb::new(conn))))
        })
        .await
    }

    async fn look<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn Db) -> Work<'a, T> + Send + 'static,
    {
        if self.db_path.is_none() {
            return self
                .run_blocking(move |conn| done_at_once(work(&SqliteDb::new(conn))))
                .await;
        }
        self.read_with(move |conn| {
            conn.execute_batch("BEGIN")?;
            let done = done_at_once(work(&SqliteDb::new(conn)));
            finish_change(conn, done)
        })
        .await
    }

    async fn run_query(
        &self,
        caller: &CallerContext,
        query: CheckedQuery,
        limit: usize,
    ) -> Result<SqlQueryResponse, StoreError> {
        let caller = caller.clone();
        let Some(path) = self.db_path.clone() else {
            return self
                .run_blocking(move |conn| run_on_sqlite(conn, &caller, &query, limit))
                .await;
        };
        // why: a connection of its own, so nothing that the query leaves behind can reach another reader
        tokio::task::spawn_blocking(move || {
            run_on_sqlite(&mut open_reader(&path)?, &caller, &query, limit)
        })
        .await
        .map_err(|e| StoreError::Postgres(format!("blocking pool error: {e}")))?
    }
}

fn append_audit_in_tx(
    tx: &rusqlite::Transaction<'_>,
    entry: &NewAuditEntry,
    now: &str,
) -> Result<i64, rusqlite::Error> {
    tx.execute(
        "INSERT INTO audit_log
         (occurred_at, actor_type, actor_id, actor_handle, action, target_type, target_id, outcome, detail_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            now,
            entry.actor_type,
            entry.actor_id,
            entry.actor_handle,
            entry.action,
            entry.target_type,
            entry.target_id,
            entry.outcome,
            entry.detail_json,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn owns_row(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
    id: &str,
    owner: &Owner,
) -> Result<bool, rusqlite::Error> {
    tx.prepare_cached(sql)?
        .query_row(params![id, owner.team_id, owner.handle], |r| r.get(0))
}

const OWNS_SESSION: &str = "SELECT EXISTS (SELECT 1 FROM sessions
     WHERE session_uid = ?1 AND team_id = ?2 AND actor_handle = ?3)";
const REPO_OF_SESSION: &str = "SELECT repo_slug FROM sessions WHERE session_uid = ?1";
const OWNS_EVENT: &str = "SELECT EXISTS (SELECT 1 FROM events e
     JOIN sessions s ON s.session_uid = e.session_uid
     WHERE e.event_uid = ?1 AND s.team_id = ?2 AND s.actor_handle = ?3)";
const OWNS_USAGE: &str = "SELECT EXISTS (SELECT 1 FROM usage_tokens
     WHERE usage_dedup_key = ?1 AND team_id = ?2 AND actor_handle = ?3)";
const SESSION_TAKEN: &str = "SELECT EXISTS (SELECT 1 FROM sessions
     WHERE session_uid = ?1 AND NOT (team_id = ?2 AND actor_handle = ?3))";
const BATCH_TAKEN: &str = "SELECT EXISTS (SELECT 1 FROM ingest_batches
     WHERE batch_idempotency_key = ?1 AND NOT (team_id = ?2 AND actor_handle = ?3))";

fn maker_still_works(
    tx: &rusqlite::Transaction<'_>,
    maker: &CallerContext,
) -> Result<bool, rusqlite::Error> {
    if crate::runs_on_the_server_itself(maker) {
        return Ok(true);
    }
    let sql = if maker.actor_type == "token" {
        crate::TOKEN_STILL_WORKS
    } else {
        crate::LOGIN_STILL_WORKS
    };
    let works = tx.query_row(sql, params![maker.actor_id], |r| r.get(0));
    Ok(works.optional()?.unwrap_or(false))
}

fn is_disabled(
    tx: &rusqlite::Transaction<'_>,
    team_id: &str,
    handle: &str,
) -> Result<bool, rusqlite::Error> {
    let person = crate::person_id(team_id, handle);
    tx.query_row(crate::IS_DISABLED, params![team_id, handle, person], |r| {
        r.get(0)
    })
}

fn find_person(
    tx: &rusqlite::Transaction<'_>,
    handle: &str,
    wanted: Option<&str>,
) -> Result<(crate::Person, Option<String>), StoreError> {
    let teams = |sql: &str, of: &str| {
        tx.prepare(sql)?
            .query_map(params![of], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()
    };
    let login: Option<String> = tx
        .query_row(
            "SELECT operator_id FROM operators WHERE handle = ?1",
            params![handle],
            |r| r.get(0),
        )
        .optional()?;
    let login_teams = match &login {
        Some(id) => Some(teams(crate::TEAMS_OF_LOGIN, id)?),
        None => None,
    };
    let token_teams = teams(crate::TEAMS_WITH_TOKENS_OF, handle)?;
    let person = crate::person_in_one_team(handle, login_teams, token_teams, wanted)?;
    let login = login.filter(|_| person.has_login);
    Ok((person, login))
}

fn note_upload(conn: &Connection, owner: &Owner, client_id: &str) -> Result<(), StoreError> {
    let now = crate::collectors::stamp(Utc::now());
    conn.prepare_cached(&crate::collectors::NOTE_UPLOAD_SQL.replace('$', "?"))?
        .execute(params![
            owner.team_id,
            owner.handle,
            crate::collectors::client_or_default(client_id),
            now,
        ])?;
    Ok(())
}

fn repos_json(caller: &CallerContext) -> Option<String> {
    let limit = caller.allowed_repos.as_ref()?;
    Some(serde_json::to_string(limit).unwrap_or_else(|_| "[]".into()))
}

fn teams_json(caller: &CallerContext) -> String {
    serde_json::to_string(&caller.team_ids).unwrap_or_else(|_| "[]".into())
}

fn can_read_session(
    caller: &CallerContext,
    team_id: &str,
    actor_handle: &str,
    vis: Visibility,
    repo_slug: Option<&str>,
) -> bool {
    if !caller.team_ids.iter().any(|t| t == team_id) {
        return false;
    }
    if let Some(limit) = &caller.allowed_repos
        && !repo_slug.is_some_and(|repo| limit.iter().any(|r| r == repo))
    {
        return false;
    }
    match vis {
        Visibility::Team => true,
        Visibility::Private => {
            caller.actor_handle == actor_handle || caller.role.can_audit_private()
        }
    }
}

fn readable(table: &str) -> String {
    format!(
        "({table}team_id IN (SELECT value FROM json_each(:teams))
          AND ({table}visibility = 'team' OR {table}actor_handle = :caller OR :can_audit)
          AND (:allowed_repos IS NULL
               OR {table}repo_slug IN (SELECT value FROM json_each(:allowed_repos))))"
    )
}

fn session_row(
    conn: &Connection,
    caller: &CallerContext,
    session_uid: &str,
) -> Result<Option<SessionSummary>, StoreError> {
    let page = "SELECT * FROM sessions WHERE session_uid = :uid";
    Ok(conn
        .prepare_cached(&crate::session_rows_sql(page, readable))?
        .query_row(
            named_params! {
                ":uid": session_uid,
                ":teams": teams_json(caller),
                ":caller": caller.actor_handle,
                ":can_audit": caller.role.can_audit_private(),
                ":allowed_repos": repos_json(caller),
            },
            session_summary,
        )
        .optional()?)
}

fn session_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        session_uid: r.get(0)?,
        team_id: r.get(1)?,
        actor_handle: r.get(2)?,
        visibility: Visibility::parse_str(&r.get::<_, String>(3)?).unwrap_or(Visibility::Private),
        harness: r.get(4)?,
        external_session_id: r.get(5)?,
        parent_session_uid: r.get(6)?,
        parent_link: r
            .get::<_, Option<String>>(23)?
            .and_then(|s| SessionLink::parse_str(&s)),
        parent_call_id: r.get(24)?,
        title: r.get(7)?,
        repo_slug: r.get(8)?,
        git_branch: r.get(9)?,
        primary_model: r.get(10)?,
        started_at: r.get(11)?,
        ended_at: r.get(12)?,
        event_count: r.get(13)?,
        tool_call_count: r.get(14)?,
        error_count: r.get(15)?,
        input_tokens: r.get(16)?,
        output_tokens: r.get(17)?,
        cache_read_tokens: r.get(18)?,
        cache_write_tokens: r.get(19)?,
        reasoning_tokens: r.get(20)?,
        redactor_version: r.get(21)?,
        ruleset_sha256: r.get(22)?,
        signals: Vec::new(),
        avg_score: None,
        duration_ms: None,
        cost_usd: None,
        cost_estimated: false,
    })
}

fn token_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<TokenSummary> {
    let allowed_raw: Option<String> = r.get(6)?;
    let allowed = allowed_raw.and_then(|s| serde_json::from_str(&s).ok());
    Ok(TokenSummary {
        token_id: r.get(0)?,
        token_prefix: r.get(1)?,
        owner_operator_id: r.get(2)?,
        team_id: r.get(3)?,
        actor_handle: r.get(4)?,
        scope: TokenScope::parse_str(&r.get::<_, String>(5)?).unwrap_or(TokenScope::Read),
        allowed_repos: allowed,
        created_at: r.get(7)?,
        expires_at: r.get(8)?,
        revoked_at: r.get(9)?,
        last_used_at: r.get(10)?,
    })
}

#[async_trait]
impl ArchiveStore for SqliteStore {
    async fn ensure_team(
        &self,
        slug: &str,
        display_name: &str,
        default_vis: Visibility,
    ) -> Result<TeamRecord, StoreError> {
        let slug = slug.trim().to_ascii_lowercase();
        let display_name = display_name.to_string();
        self.run_blocking(move |conn| {
            if let Some(existing) = conn
                .query_row(
                    "SELECT team_id, slug, display_name, default_vis, retention_days, created_at
                     FROM teams WHERE slug = ?1",
                    params![slug],
                    |r| {
                        Ok(TeamRecord {
                            team_id: r.get(0)?,
                            slug: r.get(1)?,
                            display_name: r.get(2)?,
                            default_vis: Visibility::parse_str(&r.get::<_, String>(3)?)
                                .unwrap_or(Visibility::Team),
                            retention_days: r.get(4)?,
                            created_at: r.get(5)?,
                        })
                    },
                )
                .optional()?
            {
                return Ok(existing);
            }
            let team_id = format!("tm_{}", new_ulid());
            let now = Utc::now().to_rfc3339();
            in_one_change(conn, |conn| {
                conn.execute(
                    "INSERT INTO teams (team_id, slug, display_name, default_vis, created_at)
                     VALUES (?1,?2,?3,?4,?5)",
                    params![team_id, slug, display_name, default_vis.as_str(), now],
                )?;
                done_at_once(seed_built_ins(&SqliteDb::new(conn), Some(&team_id)))
            })?;
            Ok(TeamRecord {
                team_id,
                slug,
                display_name,
                default_vis,
                retention_days: None,
                created_at: now,
            })
        })
        .await
    }

    async fn list_teams(&self) -> Result<Vec<TeamRecord>, StoreError> {
        self.run_blocking(|conn| {
            let mut stmt = conn.prepare(
                "SELECT team_id, slug, display_name, default_vis, retention_days, created_at
                 FROM teams ORDER BY slug ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(TeamRecord {
                    team_id: r.get(0)?,
                    slug: r.get(1)?,
                    display_name: r.get(2)?,
                    default_vis: Visibility::parse_str(&r.get::<_, String>(3)?)
                        .unwrap_or(Visibility::Team),
                    retention_days: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    async fn create_operator(
        &self,
        handle: &str,
        password_hash: &str,
        role: OperatorRole,
        team_id: &str,
    ) -> Result<OperatorRecord, StoreError> {
        let handle = validate_handle(handle)?;
        let password_hash = password_hash.to_string();
        let team_id = team_id.to_string();
        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            let op_id = format!("op_{}", new_ulid());
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: Option<String> = tx
                .query_row(
                    "SELECT operator_id FROM operators WHERE handle = ?1",
                    params![handle],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Err(StoreError::Conflict(format!(
                    "operator '{handle}' already exists"
                )));
            }
            tx.execute(
                "INSERT INTO operators (operator_id, handle, password_hash, role, created_at)
                 VALUES (?1,?2,?3,?4,?5)",
                params![op_id, handle, password_hash, role.as_str(), now],
            )?;
            let team_role = if role.can_manage_box() {
                "admin"
            } else {
                "member"
            };
            tx.execute(
                "INSERT INTO operator_teams (operator_id, team_id, team_role) VALUES (?1,?2,?3)",
                params![op_id, team_id, team_role],
            )?;
            append_audit_in_tx(
                &tx,
                &NewAuditEntry {
                    actor_type: "system".into(),
                    actor_id: "bootstrap".into(),
                    actor_handle: handle.clone(),
                    action: "operator.create".into(),
                    target_type: Some("operator".into()),
                    target_id: Some(op_id.clone()),
                    outcome: "allow".into(),
                    detail_json: format!(r#"{{"role":"{}"}}"#, role.as_str()),
                },
                &now,
            )?;
            tx.commit()?;
            Ok(OperatorRecord {
                operator_id: op_id,
                handle,
                password_hash,
                role,
                created_at: now,
                disabled_at: None,
                team_ids: vec![team_id],
            })
        })
        .await
    }

    async fn find_operator_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<OperatorRecord>, StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        self.run_blocking(move |conn| {
            let row = conn
                .query_row(
                    "SELECT operator_id, handle, password_hash, role, created_at, disabled_at
                     FROM operators WHERE handle = ?1",
                    params![handle],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((operator_id, handle, password_hash, role_s, created_at, disabled_at)) = row
            else {
                return Ok(None);
            };
            let mut stmt =
                conn.prepare("SELECT team_id FROM operator_teams WHERE operator_id = ?1")?;
            let tids: Vec<String> = stmt
                .query_map(params![operator_id], |r| r.get(0))?
                .filter_map(Result::ok)
                .collect();
            Ok(Some(OperatorRecord {
                operator_id,
                handle,
                password_hash,
                role: OperatorRole::parse_str(&role_s).unwrap_or(OperatorRole::Member),
                created_at,
                disabled_at,
                team_ids: tids,
            }))
        })
        .await
    }

    async fn list_operators(
        &self,
        caller: Option<&CallerContext>,
    ) -> Result<Vec<OperatorRecord>, StoreError> {
        let teams = caller.map(teams_json);
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT operator_id, handle, password_hash, role, created_at, disabled_at
                 FROM operators o
                 WHERE ?1 IS NULL OR EXISTS (
                     SELECT 1 FROM operator_teams ot
                     WHERE ot.operator_id = o.operator_id
                       AND ot.team_id IN (SELECT value FROM json_each(?1)))
                 ORDER BY handle ASC",
            )?;
            let mut out = Vec::new();
            let rows = stmt.query_map(params![teams], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?;
            for row in rows {
                let (operator_id, handle, password_hash, role_s, created_at, disabled_at) = row?;
                out.push(OperatorRecord {
                    operator_id,
                    handle,
                    password_hash,
                    role: OperatorRole::parse_str(&role_s).unwrap_or(OperatorRole::Member),
                    created_at,
                    disabled_at,
                    team_ids: vec![],
                });
            }
            for op in &mut out {
                let mut tstmt =
                    conn.prepare("SELECT team_id FROM operator_teams WHERE operator_id = ?1")?;
                op.team_ids = tstmt
                    .query_map(params![op.operator_id], |r| r.get(0))?
                    .filter_map(Result::ok)
                    .collect();
            }
            Ok(out)
        })
        .await
    }

    async fn reset_operator_password(
        &self,
        handle: &str,
        new_password_hash: &str,
        actor: &CallerContext,
    ) -> Result<(), StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let new_hash = new_password_hash.to_string();
        let actor = actor.clone();
        self.run_urgent(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let op_id: Option<String> = tx
                .query_row(
                    "SELECT operator_id FROM operators WHERE handle = ?1",
                    params![handle],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(op_id) = op_id else {
                return Err(StoreError::NotFound(format!("operator '{handle}'")));
            };
            tx.execute(
                "UPDATE operators SET password_hash = ?2 WHERE operator_id = ?1",
                params![op_id, new_hash],
            )?;
            tx.execute(
                "UPDATE operator_sessions SET revoked_at = ?2 WHERE operator_id = ?1 AND revoked_at IS NULL",
                params![op_id, now],
            )?;
            append_audit_in_tx(
                &tx,
                &NewAuditEntry {
                    actor_type: actor.actor_type,
                    actor_id: actor.actor_id,
                    actor_handle: actor.actor_handle,
                    action: "operator.reset_password".into(),
                    target_type: Some("operator".into()),
                    target_id: Some(op_id),
                    outcome: "allow".into(),
                    detail_json: format!(r#"{{"handle":"{handle}"}}"#),
                },
                &now,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn disable_operator(
        &self,
        handle: &str,
        team_id: Option<&str>,
        also_made_for_others: bool,
        actor: &CallerContext,
    ) -> Result<DisabledUser, StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let wanted = team_id.map(str::to_string);
        let actor = actor.clone();
        self.run_urgent(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (person, login) = find_person(&tx, &handle, wanted.as_deref())?;
            if let Some(op_id) = &login {
                tx.execute(
                    "UPDATE operators SET disabled_at = ?2 WHERE operator_id = ?1",
                    params![op_id, now],
                )?;
                tx.execute(
                    "UPDATE operator_sessions SET revoked_at = ?2 WHERE operator_id = ?1 AND revoked_at IS NULL",
                    params![op_id, now],
                )?;
            }
            let team_ids = serde_json::to_string(&person.team_ids).unwrap_or_else(|_| "[]".into());
            let tokens_revoked = tx.execute(
                "UPDATE tokens SET revoked_at = ?2
                 WHERE actor_handle = ?1 AND revoked_at IS NULL
                   AND team_id IN (SELECT value FROM json_each(?3))",
                params![handle, now, team_ids],
            )? as u64;
            let mut made_for_others = tx
                .prepare(crate::WORKING_TOKENS_MADE_BY)?
                .query_map(params![handle, now], token_summary)?
                .collect::<Result<Vec<_>, _>>()?;
            made_for_others.retain(|t| person.team_ids.contains(&t.team_id));
            if also_made_for_others {
                for token in &mut made_for_others {
                    tx.execute(
                        "UPDATE tokens SET revoked_at = ?2 WHERE token_id = ?1",
                        params![token.token_id, now],
                    )?;
                    token.revoked_at = Some(now.clone());
                    append_audit_in_tx(&tx, &crate::revoked_with_maker(&actor, token, &handle), &now)?;
                }
            }
            append_audit_in_tx(
                &tx,
                &crate::person_entry(
                    "operator.disable",
                    &actor,
                    &handle,
                    login,
                    &person.team_ids,
                    Some(tokens_revoked),
                ),
                &now,
            )?;
            tx.commit()?;
            Ok(DisabledUser {
                had_login: person.has_login,
                tokens_revoked,
                made_for_others,
                same_name_in: person.same_name_in,
            })
        })
        .await
    }

    async fn enable_operator(
        &self,
        handle: &str,
        team_id: Option<&str>,
        actor: &CallerContext,
    ) -> Result<EnabledUser, StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let wanted = team_id.map(str::to_string);
        let actor = actor.clone();
        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (person, login) = find_person(&tx, &handle, wanted.as_deref())?;
            let was_disabled = match &login {
                Some(op_id) => {
                    tx.execute(
                        "UPDATE operators SET disabled_at = NULL
                         WHERE operator_id = ?1 AND disabled_at IS NOT NULL",
                        params![op_id],
                    )? > 0
                }
                None => match person.team_ids.first() {
                    Some(team) => is_disabled(&tx, team, &handle)?,
                    None => false,
                },
            };
            if !was_disabled {
                return Err(crate::person_is_not_disabled(&handle));
            }
            let entry = crate::person_entry(
                "operator.enable",
                &actor,
                &handle,
                login,
                &person.team_ids,
                None,
            );
            append_audit_in_tx(&tx, &entry, &now)?;
            tx.commit()?;
            Ok(EnabledUser {
                has_login: person.has_login,
                team_ids: person.team_ids,
            })
        })
        .await
    }

    async fn create_operator_session(
        &self,
        login: &OperatorRecord,
        session_hash: &[u8],
        expires_at: DateTime<Utc>,
        ip_prefix: &str,
    ) -> Result<(), StoreError> {
        let (op_id, checked) = (login.operator_id.clone(), login.password_hash.clone());
        let sh = session_hash.to_vec();
        let exp = expires_at.to_rfc3339();
        let ip = ip_prefix.to_string();
        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            // why: checking the password takes a moment, and the login can be disabled or changed meanwhile
            let stored = conn.execute(
                "INSERT INTO operator_sessions (session_hash, operator_id, created_at, expires_at, ip_prefix)
                 SELECT ?1, operator_id, ?3, ?4, ?5 FROM operators
                 WHERE operator_id = ?2 AND disabled_at IS NULL AND password_hash = ?6",
                params![sh, op_id, now, exp, ip, checked],
            )?;
            if stored == 0 {
                return Err(crate::login_changed());
            }
            Ok(())
        })
        .await
    }

    async fn verify_operator_session(
        &self,
        session_hash: &[u8],
    ) -> Result<Option<CallerContext>, StoreError> {
        let sh = session_hash.to_vec();
        self.read(move |conn| {
            let now = Utc::now().to_rfc3339();
            let row = conn
                .query_row(
                    "SELECT o.operator_id, o.handle, o.role
                     FROM operator_sessions s
                     JOIN operators o ON o.operator_id = s.operator_id
                     WHERE s.session_hash = ?1
                       AND s.revoked_at IS NULL
                       AND s.expires_at > ?2
                       AND o.disabled_at IS NULL",
                    params![sh, now],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((op_id, handle, role_s)) = row else {
                return Ok(None);
            };
            let mut tstmt =
                conn.prepare("SELECT team_id FROM operator_teams WHERE operator_id = ?1")?;
            let team_ids: Vec<String> = tstmt
                .query_map(params![op_id], |r| r.get(0))?
                .filter_map(Result::ok)
                .collect();
            Ok(Some(CallerContext {
                workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
                actor_type: "operator".into(),
                actor_id: op_id,
                actor_handle: handle,
                role: OperatorRole::parse_str(&role_s).unwrap_or(OperatorRole::Member),
                team_ids,
                token_id: None,
                token_scope: None,
                allowed_repos: None,
            }))
        })
        .await
    }

    async fn revoke_operator_session(&self, session_hash: &[u8]) -> Result<(), StoreError> {
        let sh = session_hash.to_vec();
        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE operator_sessions SET revoked_at = ?2 WHERE session_hash = ?1",
                params![sh, now],
            )?;
            Ok(())
        })
        .await
    }

    async fn revoke_tokens_made_in_other_names(&self) -> Result<Vec<TokenSummary>, StoreError> {
        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found = tx
                .prepare(crate::TOKENS_MADE_IN_OTHER_NAMES)?
                .query_map(params![now], |r| Ok((token_summary(r)?, r.get(11)?)))?
                .collect::<Result<Vec<(TokenSummary, String)>, _>>()?;
            let mut stopped: Vec<TokenSummary> = Vec::new();
            for (mut token, maker) in found {
                if stopped.iter().any(|t| t.token_id == token.token_id) {
                    continue;
                }
                tx.execute(
                    "UPDATE tokens SET revoked_at = ?2 WHERE token_id = ?1",
                    params![token.token_id, now],
                )?;
                let entry = crate::revoked_with_maker(&crate::server_start(), &token, &maker);
                append_audit_in_tx(&tx, &entry, &now)?;
                token.revoked_at = Some(now.clone());
                stopped.push(token);
            }
            tx.commit()?;
            Ok(stopped)
        })
        .await
    }

    async fn insert_token(
        &self,
        spec: crate::NewTokenParams<'_>,
        actor: &CallerContext,
    ) -> Result<TokenSummary, StoreError> {
        let token_id = spec.token_id.to_string();
        let token_hash = spec.token_hash.to_vec();
        let token_prefix = spec.token_prefix.to_string();
        let owner_operator_id = spec.owner_operator_id.to_string();
        let team_id = spec.team_id.to_string();
        let actor_handle = validate_handle(spec.actor_handle)?;
        let scope = spec.scope;
        crate::may_make_token(actor, &actor_handle, scope)?;
        let allowed_vec = spec.allowed_repos.map(|s| s.to_vec());
        let allowed_json = allowed_vec
            .as_ref()
            .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".into()));
        let expires_str = spec.expires_at.map(|d| d.to_rfc3339());
        let actor = actor.clone();

        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !maker_still_works(&tx, &actor)? {
                return Err(crate::maker_is_disabled(&actor));
            }
            if is_disabled(&tx, &team_id, &actor_handle)? {
                return Err(crate::person_is_disabled(&actor_handle));
            }
            tx.execute(
                "INSERT INTO tokens
                 (token_id, token_hash, token_prefix, owner_operator_id, team_id, actor_handle,
                  scope, allowed_repos_json, created_at, expires_at)
                 VALUES (?1,?2,?3,
                         COALESCE((SELECT owner_operator_id FROM tokens WHERE token_id = ?4), ?4),?5,?6,?7,?8,?9,?10)",
                params![
                    token_id,
                    token_hash,
                    token_prefix,
                    owner_operator_id,
                    team_id,
                    actor_handle,
                    scope.as_str(),
                    allowed_json,
                    now,
                    expires_str,
                ],
            )?;
            append_audit_in_tx(
                &tx,
                &NewAuditEntry {
                    actor_type: actor.actor_type,
                    actor_id: actor.actor_id,
                    actor_handle: actor.actor_handle,
                    action: "token.mint".into(),
                    target_type: Some("token".into()),
                    target_id: Some(token_id.clone()),
                    outcome: "allow".into(),
                    detail_json: format!(
                        r#"{{"scope":"{}","for_handle":"{}"}}"#,
                        scope.as_str(),
                        actor_handle
                    ),
                },
                &now,
            )?;
            tx.commit()?;
            Ok(TokenSummary {
                token_id,
                token_prefix,
                owner_operator_id,
                team_id,
                actor_handle,
                scope,
                allowed_repos: allowed_vec,
                created_at: now,
                expires_at: expires_str,
                revoked_at: None,
                last_used_at: None,
            })
        })
        .await
    }

    async fn list_tokens(&self, caller: &CallerContext) -> Result<Vec<TokenSummary>, StoreError> {
        let teams = teams_json(caller);
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT token_id, token_prefix, owner_operator_id, team_id, actor_handle, scope,
                        allowed_repos_json, created_at, expires_at, revoked_at, last_used_at
                 FROM tokens
                 WHERE team_id IN (SELECT value FROM json_each(?1))
                 ORDER BY created_at DESC LIMIT 200",
            )?;
            let mut out = Vec::new();
            let rows = stmt.query_map(params![teams], token_summary)?;
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    async fn verify_bearer_token(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<CallerContext>, StoreError> {
        let th = token_hash.to_vec();
        let checked_at = Utc::now();
        let now = checked_at.to_rfc3339();
        let stale_before = crate::last_used_is_stale_before(checked_at);
        let used_at = now.clone();
        let found = self
            .read(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT token_id, team_id, actor_handle, scope, allowed_repos_json,
                            last_used_at IS NULL OR last_used_at < ?3
                     FROM tokens
                     WHERE token_hash = ?1
                       AND revoked_at IS NULL
                       AND (expires_at IS NULL OR expires_at > ?2)",
                        params![th, now, stale_before],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, bool>(5)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((token_id, team_id, actor_handle, scope_s, allowed_raw, stale)) = row
                else {
                    return Ok(None);
                };
                let scope = TokenScope::parse_str(&scope_s).unwrap_or(TokenScope::Read);
                let allowed_repos = crate::repo_limit(allowed_raw);
                let role = if scope == TokenScope::Admin {
                    OperatorRole::Admin
                } else {
                    OperatorRole::Member
                };
                let caller = CallerContext {
                    workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
                    actor_type: "token".into(),
                    actor_id: token_id.clone(),
                    actor_handle,
                    role,
                    team_ids: vec![team_id],
                    token_id: Some(token_id),
                    token_scope: Some(scope),
                    allowed_repos,
                };
                Ok(Some((caller, stale)))
            })
            .await?;
        let Some((caller, stale)) = found else {
            return Ok(None);
        };
        if stale && let Some(token_id) = caller.token_id.clone() {
            let _ = self
                .run_blocking(move |conn| {
                    conn.execute(
                        "UPDATE tokens SET last_used_at = ?2 WHERE token_id = ?1",
                        params![token_id, used_at],
                    )?;
                    Ok(())
                })
                .await;
        }
        Ok(Some(caller))
    }

    async fn find_stopped_token(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<crate::StoppedToken>, StoreError> {
        let token_hash = token_hash.to_vec();
        let now = Utc::now().to_rfc3339();
        self.read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT token_id, actor_handle FROM tokens
                     WHERE token_hash = ?1 AND (revoked_at IS NOT NULL OR expires_at <= ?2)",
                    params![token_hash, now],
                    |r| {
                        Ok(crate::StoppedToken {
                            token_id: r.get(0)?,
                            actor_handle: r.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
        .await
    }

    async fn revoke_token(&self, token_id: &str, actor: &CallerContext) -> Result<(), StoreError> {
        let token_id = token_id.to_string();
        let actor = actor.clone();
        let any_team = crate::runs_on_the_server_itself(&actor);
        self.run_urgent(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let token: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT team_id, allowed_repos_json FROM tokens WHERE token_id = ?1",
                    params![token_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((_, repos)) = token.filter(|(t, _)| any_team || actor.team_ids.contains(t))
            else {
                return Err(StoreError::NotFound(format!("token '{token_id}'")));
            };
            crate::may_revoke(&actor, repos)?;
            tx.execute(
                "UPDATE tokens SET revoked_at = ?2 WHERE token_id = ?1 AND revoked_at IS NULL",
                params![token_id, now],
            )?;
            append_audit_in_tx(
                &tx,
                &NewAuditEntry {
                    actor_type: actor.actor_type,
                    actor_id: actor.actor_id,
                    actor_handle: actor.actor_handle,
                    action: "token.revoke".into(),
                    target_type: Some("token".into()),
                    target_id: Some(token_id),
                    outcome: "allow".into(),
                    detail_json: "{}".into(),
                },
                &now,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn ingest_batch(
        &self,
        token_hash: &[u8],
        batch_idempotency_key: &str,
        batch: &BatchEnvelope,
    ) -> Result<IngestAck, StoreError> {
        batch.validate()?;
        let content_sha256 = crate::upload_sha256(batch)?;
        let (batch, hidden) = crate::without_canaries(batch)?;

        let mut compressed_raws = Vec::with_capacity(batch.events.len());
        for ev in &batch.events {
            let raw_bytes = ev.raw_verbatim_json.as_bytes();
            let (zst, dict_id) = zstd_compress_adaptive(raw_bytes, 5)?;
            let sha = sha256_bytes(raw_bytes).to_vec();
            compressed_raws.push((zst, dict_id, sha, raw_bytes.len() as i64));
        }

        let token_hash = token_hash.to_vec();
        let idem_key = batch_idempotency_key.to_string();
        let batch = batch.into_owned();

        let feed = self.observer.feed.clone();
        self.run_blocking(move |writer| {
            let now = Utc::now().to_rfc3339();
            let conn = &*writer;
            // why: SQLite sets pages aside for each entry in case that one entry fails, and by default they go through a temporary file
            conn.execute_batch("PRAGMA temp_store = MEMORY")?;
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
            // why: `VACUUM` would build its whole copy of the archive in memory too
            conn.execute_batch("PRAGMA temp_store = DEFAULT")?;
            let mut tx = tx?;

            let tok_row = tx
                .query_row(
                    "SELECT t.token_id, t.team_id, t.actor_handle, t.scope, t.allowed_repos_json,
                            t.revoked_at, t.expires_at, tm.default_vis
                     FROM tokens t
                     JOIN teams tm ON tm.team_id = t.team_id
                     WHERE t.token_hash = ?1",
                    params![token_hash],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, String>(7)?,
                        ))
                    },
                )
                .optional()?;

            let Some((
                token_id,
                team_id,
                actor_handle,
                scope_s,
                allowed_repos_raw,
                revoked_at,
                expires_at,
                team_default_vis_s,
            )) = tok_row
            else {
                return Err(StoreError::Unauthorized("invalid bearer token".into()));
            };

            if revoked_at.is_some()
                || expires_at.as_deref().is_some_and(|exp| exp <= now.as_str())
            {
                append_audit_in_tx(
                    &tx,
                    &NewAuditEntry {
                        actor_type: "token".into(),
                        actor_id: token_id,
                        actor_handle,
                        action: "ingest.batch".into(),
                        target_type: Some("batch".into()),
                        target_id: Some(idem_key),
                        outcome: "deny_revoked".into(),
                        detail_json: r#"{"reason":"token_revoked_or_expired_in_tx"}"#.into(),
                    },
                    &now,
                )?;
                tx.commit()?;
                return Err(StoreError::Unauthorized("token revoked or expired".into()));
            }

            let scope = TokenScope::parse_str(&scope_s).unwrap_or(TokenScope::Read);
            if scope != TokenScope::Ingest && scope != TokenScope::Admin {
                append_audit_in_tx(
                    &tx,
                    &NewAuditEntry {
                        actor_type: "token".into(),
                        actor_id: token_id,
                        actor_handle,
                        action: "ingest.batch".into(),
                        target_type: Some("batch".into()),
                        target_id: Some(idem_key),
                        outcome: "deny_scope".into(),
                        detail_json: format!(r#"{{"scope":"{scope_s}"}}"#),
                    },
                    &now,
                )?;
                tx.commit()?;
                return Err(StoreError::Forbidden("token lacks ingest scope".into()));
            }

            let allowed_repos = crate::repo_limit(allowed_repos_raw);
            if let Some(allowed) = &allowed_repos {
                for ses in &batch.sessions {
                    let repo = ses.repo_slug.as_deref().unwrap_or("");
                    if !allowed.iter().any(|a| a == repo) {
                        append_audit_in_tx(
                            &tx,
                            &NewAuditEntry {
                                actor_type: "token".into(),
                                actor_id: token_id,
                                actor_handle,
                                action: "ingest.batch".into(),
                                target_type: Some("repo".into()),
                                target_id: Some(repo.to_string()),
                                outcome: "deny_scope".into(),
                                detail_json: r#"{"reason":"repo_not_in_token_allowlist"}"#.into(),
                            },
                            &now,
                        )?;
                        tx.commit()?;
                        return Err(StoreError::Forbidden(format!(
                            "repo '{repo}' not allowed for this ingest token"
                        )));
                    }
                }
            }

            let owner = Owner {
                team_id: team_id.clone(),
                handle: actor_handle.clone(),
            };
            let mut stored_key = idem_key.clone();
            if idem_key.contains(PRIVATE_ID_MARK) || owns_row(&tx, BATCH_TAKEN, &idem_key, &owner)? {
                stored_key = owner.private_id("bat", &idem_key);
            }

            if let Some((prev_acc, prev_dedup, prev_sha256)) = tx
                .query_row(
                    "SELECT accepted_count, dedup_count, content_sha256 FROM ingest_batches WHERE batch_idempotency_key = ?1",
                    params![stored_key],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<Vec<u8>>>(2)?)),
                )
                .optional()?
            {
                crate::check_same_upload(&idem_key, prev_sha256.as_deref(), &content_sha256)?;
                note_upload(&tx, &owner, &batch.client_id)?;
                tx.commit()?;
                return Ok(IngestAck {
                    batch_idempotency_key: idem_key,
                    accepted: 0,
                    deduplicated: (prev_acc + prev_dedup).max(0).cast_unsigned(),
                    batch_replayed: true,
                });
            }

            let counts_json =
                serde_json::to_string(&batch.redaction_proof.counts).unwrap_or_else(|_| "{}".into());
            tx.execute(
                "INSERT INTO ingest_batches
                 (batch_idempotency_key, token_id, team_id, actor_handle, client_id,
                  redactor_version, ruleset_sha256, redaction_counts_json,
                  accepted_count, dedup_count, received_at, content_sha256)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,0,0,?9,?10)",
                params![
                    stored_key,
                    token_id,
                    team_id,
                    actor_handle,
                    batch.client_id,
                    batch.redaction_proof.redactor_version,
                    batch.redaction_proof.ruleset_sha256,
                    counts_json,
                    now,
                    content_sha256,
                ],
            )?;

            let team_default_vis =
                Visibility::parse_str(&team_default_vis_s).unwrap_or(Visibility::Team);

            let mut stored_sessions: HashMap<&str, String> = HashMap::new();
            let uploader = crate::who_uploads(&batch.client_id, allowed_repos.as_deref());
            let seen_from = format!("|{uploader}|");
            // why: events can come before their session record, which still has to say the repo
            let events_only = format!("e{uploader}");
            let limit_json = allowed_repos
                .as_ref()
                .map(|repos| serde_json::to_string(repos).unwrap_or_else(|_| "[]".into()));

            for ses in &batch.sessions {
                let effective_vis = ses.visibility.unwrap_or_else(|| {
                    if ses.repo_slug.is_some() {
                        team_default_vis
                    } else {
                        Visibility::Private
                    }
                });
                // why: the start of this session may arrive last, and the team must not see it
                let turns_private = ses.visibility == Some(Visibility::Private);
                let started = ses.started_at.to_rfc3339();
                let title = ses.title.as_deref().unwrap_or("");
                let parent = match &ses.parent_session_uid {
                    Some(p) if owns_row(&tx, SESSION_TAKEN, p, &owner)? => {
                        Some(owner.private_id("ses", p))
                    }
                    other => other.clone(),
                };
                for uid in owner.ids_to_try("ses", &ses.session_uid) {
                let written = tx.execute(
                    "INSERT INTO sessions
                     (session_uid, team_id, actor_handle, visibility, harness, external_session_id,
                      parent_session_uid, title, repo_slug, git_branch, cwd_hash, primary_model,
                      started_at, ended_at, redactor_version, ruleset_sha256,
                      first_ingested_at, last_ingested_at, parent_link, parent_call_id, seen_from)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13,?14,?15,?16,?16,
                             COALESCE(?17, ?18),?19,?22)
                     ON CONFLICT(session_uid) DO UPDATE SET
                       parent_session_uid = COALESCE(excluded.parent_session_uid, sessions.parent_session_uid),
                       parent_link = COALESCE(?17, sessions.parent_link, ?18),
                       parent_call_id = COALESCE(?19, sessions.parent_call_id),
                       title = CASE WHEN sessions.title = '' AND excluded.title <> '' THEN excluded.title ELSE sessions.title END,
                       repo_slug = COALESCE(sessions.repo_slug, excluded.repo_slug),
                       git_branch = COALESCE(excluded.git_branch, sessions.git_branch),
                       primary_model = COALESCE(excluded.primary_model, sessions.primary_model),
                       started_at = MIN(sessions.started_at, excluded.started_at),
                       ended_at = MAX(sessions.ended_at, excluded.ended_at),
                       visibility = CASE WHEN ?21 THEN excluded.visibility ELSE sessions.visibility END,
                       last_ingested_at = excluded.last_ingested_at
                     WHERE sessions.team_id = excluded.team_id
                       AND sessions.actor_handle = excluded.actor_handle
                       AND (?20 IS NULL OR sessions.repo_slug IN (SELECT value FROM json_each(?20)))",
                    params![
                        uid,
                        team_id,
                        actor_handle,
                        effective_vis.as_str(),
                        ses.harness.as_str(),
                        ses.external_session_id,
                        parent,
                        title,
                        ses.repo_slug,
                        ses.git_branch,
                        ses.cwd_hash,
                        ses.primary_model,
                        started,
                        batch.redaction_proof.redactor_version,
                        batch.redaction_proof.ruleset_sha256,
                        now,
                        ses.parent_link.map(SessionLink::as_str),
                        crate::assumed_link(ses),
                        ses.parent_call_id.as_deref().filter(|id| !id.is_empty()),
                        limit_json,
                        turns_private,
                        seen_from,
                    ],
                )?;
                if written == 0 && owns_row(&tx, OWNS_SESSION, &uid, &owner)? {
                    let repo: Option<String> =
                        tx.query_row(REPO_OF_SESSION, params![uid], |r| r.get(0))?;
                    return Err(crate::outside_the_token(repo.as_deref()));
                }
                if written > 0 {
                    let first = params![uploader, ses.repo_slug, effective_vis.as_str(), uid];
                    tx.prepare_cached(crate::FIRST_TIME_FROM_HERE)?.execute(first)?;
                    if uid != ses.session_uid {
                        // why: sub-agents that arrived first still name the id that somebody else now has
                        tx.execute(
                            "UPDATE sessions SET parent_session_uid = ?1
                             WHERE parent_session_uid = ?2 AND team_id = ?3 AND actor_handle = ?4",
                            params![uid, ses.session_uid, team_id, actor_handle],
                        )?;
                    }
                    if ses.parent_call_id.is_none() {
                        let call: Option<(String, String)> = tx
                            .prepare_cached(crate::FIND_STARTING_CALL_SQL)?
                            .query_row(params![ses.session_uid, team_id, actor_handle], |r| {
                                Ok((r.get(0)?, r.get(1)?))
                            })
                            .optional()?;
                        if let Some((starter, id)) = call {
                            tx.execute(
                                crate::NAME_STARTING_CALL_SQL,
                                params![id, starter, uid, uid, team_id, actor_handle],
                            )?;
                        }
                    }
                    if ses.title_from_tool || count_markers(title) > 0 {
                        settle_title(&tx, &uid, title, ses.title_from_tool)?;
                    }
                    stored_sessions.insert(&ses.session_uid, uid);
                    break;
                }
                }
            }

            let mut accepted = 0u64;
            let mut deduped = 0u64;

            for (ev, (raw_zst, dict_id, raw_sha, raw_uncomp)) in
                batch.events.iter().zip(compressed_raws)
            {
                let mut occ = ev.occurred_at.to_rfc3339();
                if !stored_sessions.contains_key(ev.session_uid.as_str()) {
                for uid in owner.ids_to_try("ses", &ev.session_uid) {
                tx.prepare_cached("INSERT OR IGNORE INTO sessions
                     (session_uid, team_id, actor_handle, visibility, harness, external_session_id,
                      started_at, ended_at, redactor_version, ruleset_sha256,
                      first_ingested_at, last_ingested_at, seen_from)
                     VALUES (?1,?2,?3,'private','generic-jsonl',?1,?4,?4,?5,?6,?7,?7,?8)")?.execute(
                    params![
                        uid,
                        team_id,
                        actor_handle,
                        occ,
                        batch.redaction_proof.redactor_version,
                        batch.redaction_proof.ruleset_sha256,
                        now,
                        seen_from,
                    ],
                )?;
                if owns_row(&tx, OWNS_SESSION, &uid, &owner)? {
                    let first = params![events_only, None::<String>, "private", uid];
                    tx.prepare_cached(crate::FIRST_TIME_FROM_HERE)?.execute(first)?;
                    stored_sessions.insert(&ev.session_uid, uid);
                    break;
                }
                }
                }
                let Some(session_uid) = stored_sessions.get(ev.session_uid.as_str()) else {
                    return Err(StoreError::Conflict(format!("session '{}'", ev.session_uid)));
                };
                let moved = *session_uid != ev.session_uid;
                let parent_event = match &ev.parent_event_uid {
                    Some(p) if moved => Some(owner.private_id("evt", p)),
                    other => other.clone(),
                };

                let span = SpanNumbers::of(ev);
                let mut stored_event = None;
                for uid in owner.event_ids_to_try(&ev.event_uid, moved) {
                let inserted = tx.prepare_cached("INSERT OR IGNORE INTO events
                     (event_uid, session_uid, team_id, seq_num, parent_event_uid, event_kind,
                      role, model, occurred_at, ingested_at, text_body, raw_zstd, raw_sha256,
                      raw_bytes_uncomp, zstd_dict_id, redaction_count, batch_key,
                      duration_ms, ttft_ms, cost_usd, span_kind,
                      cost_estimated)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,
                             ?18,?19,?20,?21,?22)")?.execute(
                    params![
                        uid,
                        session_uid,
                        team_id,
                        ev.seq_num,
                        parent_event,
                        ev.event_kind.as_str(),
                        ev.role,
                        ev.model,
                        occ,
                        now,
                        ev.text_body,
                        raw_zst,
                        raw_sha,
                        raw_uncomp,
                        dict_id,
                        crate::hidden_in(ev),
                        stored_key,
                        span.duration_ms,
                        span.ttft_ms,
                        span.cost_usd,
                        span.span_kind,
                        span.cost_estimated,
                    ],
                )?;
                if inserted > 0 {
                    stored_event = Some((uid, true));
                    break;
                }
                if owns_row(&tx, OWNS_EVENT, &uid, &owner)? {
                    stored_event = Some((uid, false));
                    break;
                }
                }

                let Some((event_uid, is_new)) = stored_event else {
                    deduped += 1;
                    continue;
                };

                let ses_harness: String = tx.prepare_cached("SELECT harness FROM sessions WHERE session_uid = ?1")?.query_row(
                        params![session_uid],
                        |r| r.get(0),
                    )
                    .unwrap_or_else(|_| "generic-jsonl".into());

                if let Some((started, id)) = crate::started_by(ev) {
                    let mut targets = [started.clone(), owner.private_id("ses", started)];
                    if let Some(allowed) = &allowed_repos {
                        // why: a token limited to a repository must not move a session of another one below its own chat
                        for uid in &mut targets {
                            let repo: Option<Option<String>> = tx
                                .prepare_cached(REPO_OF_SESSION)?
                                .query_row([uid.as_str()], |r| r.get(0))
                                .optional()?;
                            if !repo.flatten().is_some_and(|r| allowed.contains(&r)) {
                                uid.clear();
                            }
                        }
                    }
                    tx.prepare_cached(crate::NAME_STARTING_CALL_SQL)?.execute(params![
                        id,
                        session_uid,
                        targets[0],
                        targets[1],
                        team_id,
                        actor_handle,
                    ])?;
                    if !is_new {
                        tx.prepare_cached(crate::NAME_STARTED_LATER_SQL)?
                            .execute(params![started, event_uid])?;
                    }
                }

                let latest_seen = occ.clone();
                let mut usage_key = None;
                if is_new {
                    accepted += 1;
                } else {
                    deduped += 1;
                    let new = NewCopy {
                        ev,
                        copy: event_copy(ev, parent_event, &occ, &raw_sha, raw_uncomp),
                        raw_zstd: &raw_zst,
                        zstd_dict_id: dict_id,
                        batch_key: &stored_key,
                        team_id: &team_id,
                        harness: &ses_harness,
                    };
                    let Some(first_seen) = take_newer_copy(&tx, session_uid, &event_uid, &new)?
                    else {
                        continue;
                    };
                    occ = first_seen;
                    usage_key = usage_key_of_event(&tx, &event_uid)?;
                    if !span.is_empty() {
                        tx.prepare_cached(&crate::RAISE_SPAN_SQL.replace('$', "?"))?
                            .execute(params![
                                event_uid,
                                span.duration_ms,
                                span.ttft_ms,
                                span.cost_usd,
                                span.span_kind,
                                span.cost_estimated,
                            ])?;
                    }
                }

                let (mut tc_inc, mut err_inc) = (0i64, 0i64);
                if let Some(tc) = ev.tool_call.as_ref().filter(|_| is_new) {
                    let same = call_id(tc)
                        .map(|id| earlier_rows_of_call(&tx, session_uid, id))
                        .transpose()?;
                    (tc_inc, err_inc) = count_increments(ev, tc, same.as_ref());
                    let mut tool_name = tc.tool_name.clone();
                    if let Some(same) = same.filter(|s| s.rows > 0) {
                        if is_result_event(ev) {
                            tool_name = same.call_name.unwrap_or(tool_name);
                        } else {
                            tx.prepare_cached(&name_results_sql("?1", "?2", "?3"))?
                                .execute(params![
                                    session_uid,
                                    tc.call_id,
                                    same.name_for_results(&tc.tool_name)
                                ])?;
                        }
                    }
                    let tc_uid = derive_tool_call_uid(
                        &event_uid,
                        tc.call_id.as_deref().unwrap_or(""),
                        &tc.tool_name,
                    );
                    tx.prepare_cached("INSERT OR IGNORE INTO tool_calls
                         (tool_call_uid, event_uid, session_uid, team_id, harness, tool_name,
                          call_id, status, exit_code, error_fingerprint, error_summary,
                          duration_ms, occurred_at, started_session_uid)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)")?.execute(
                        params![
                            tc_uid,
                            event_uid,
                            session_uid,
                            team_id,
                            ses_harness,
                            tool_name,
                            tc.call_id,
                            tc.status.as_str(),
                            tc.exit_code,
                            tc.error_fingerprint,
                            tc.error_summary,
                            tc.duration_ms,
                            occ,
                            tc.started_session_uid,
                        ],
                    )?;
                }

                let mut added = [0i64; 5];
                if let Some(u) = &ev.usage {
                    let values = usage_values(u);
                    let keys = usage_key
                        .map_or_else(|| owner.ids_to_try("use", &u.dedup_key), |key| vec![key]);
                    for key in keys {
                        let u_ins = tx.prepare_cached("INSERT OR IGNORE INTO usage_tokens
                             (usage_dedup_key, session_uid, event_uid, team_id, actor_handle,
                              harness, model, input_tokens, output_tokens, cache_read_tokens,
                              cache_write_tokens, reasoning_tokens, occurred_at)
                             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)")?.execute(
                            params![
                                key,
                                session_uid,
                                event_uid,
                                team_id,
                                actor_handle,
                                ses_harness,
                                ev.model.as_deref().unwrap_or("unknown"),
                                values[0],
                                values[1],
                                values[2],
                                values[3],
                                values[4],
                                occ,
                            ],
                        )?;
                        let total = if u_ins > 0 {
                            added = values;
                            values
                        } else if owns_row(&tx, OWNS_USAGE, &key, &owner)? {
                            let total;
                            (added, total) = raise_stored_usage(&tx, session_uid, &key, u)?;
                            total
                        } else {
                            continue;
                        };
                        if added != [0; 5]
                            && let Some(usd) = crate::estimated_cost(&ses_harness, ev, total)
                        {
                            tx.prepare_cached(&crate::RAISE_ESTIMATE_SQL.replace('$', "?"))?
                                .execute(params![key, usd])?;
                        }
                        break;
                    }
                }
                let [u_in, u_out, u_cr, u_cw, u_reas] = added;

                for ft in &ev.files_touched {
                    tx.prepare_cached("INSERT OR IGNORE INTO files_touched
                         (event_uid, session_uid, team_id, path_rel, op, occurred_at)
                         VALUES (?1,?2,?3,?4,?5,?6)")?.execute(
                        params![
                            event_uid,
                            session_uid,
                            team_id,
                            ft.path_rel,
                            ft.op.as_str(),
                            occ,
                        ],
                    )?;
                }

                tx.prepare_cached("UPDATE sessions SET
                       event_count = event_count + ?11,
                       tool_call_count = tool_call_count + ?2,
                       error_count = error_count + ?3,
                       input_tokens = input_tokens + ?4,
                       output_tokens = output_tokens + ?5,
                       cache_read_tokens = cache_read_tokens + ?6,
                       cache_write_tokens = cache_write_tokens + ?7,
                       reasoning_tokens = reasoning_tokens + ?8,
                       ended_at = MAX(ended_at, ?9),
                       last_ingested_at = ?10
                     WHERE session_uid = ?1")?.execute(
                    params![
                        session_uid,
                        tc_inc,
                        err_inc,
                        u_in,
                        u_out,
                        u_cr,
                        u_cw,
                        u_reas,
                        latest_seen,
                        now,
                        i64::from(is_new),
                    ],
                )?;
            }

            if let Some(allowed) = &allowed_repos {
                for uid in stored_sessions.values() {
                    let repo: Option<String> = tx.prepare_cached(REPO_OF_SESSION)?.query_row(
                        params![uid],
                        |r| r.get(0),
                    )?;
                    if !repo.as_ref().is_some_and(|r| allowed.contains(r)) {
                        return Err(crate::outside_the_token(repo.as_deref()));
                    }
                }
            }

            tx.execute(
                "UPDATE ingest_batches SET accepted_count = ?2, dedup_count = ?3 WHERE batch_idempotency_key = ?1",
                params![stored_key, accepted as i64, deduped as i64],
            )?;
            tx.execute(
                "UPDATE tokens SET last_used_at = ?2 WHERE token_id = ?1",
                params![token_id, now],
            )?;
            note_upload(&tx, &owner, &batch.client_id)?;
            append_audit_in_tx(
                &tx,
                &NewAuditEntry {
                    actor_type: "token".into(),
                    actor_id: token_id,
                    actor_handle,
                    action: "ingest.batch".into(),
                    target_type: Some("batch".into()),
                    target_id: Some(idem_key.clone()),
                    outcome: "allow".into(),
                    detail_json: crate::ingest_detail(accepted, deduped, hidden),
                },
                &now,
            )?;
            // why: the signals need the connection itself, and still have to be stored together with the upload
            tx.set_drop_behavior(rusqlite::DropBehavior::Ignore);
            drop(tx);
            let seen = done_at_once(after_upload(
                &SqliteDb::new(writer),
                &owner.team_id,
                &batch,
                &stored_sessions,
                accepted > 0 && feed.is_watched(),
            ));
            feed.publish(finish_change(writer, seen)?);

            Ok(IngestAck {
                batch_idempotency_key: idem_key,
                accepted,
                deduplicated: deduped,
                batch_replayed: false,
            })
        })
        .await
    }

    async fn list_sessions(
        &self,
        caller: &CallerContext,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, StoreError> {
        let (reader, asked) = (caller, filter);
        let caller = caller.clone();
        let filter = filter.clone();
        let found = self.read(move |conn| {
            if caller.team_ids.is_empty() {
                return Ok(vec![]);
            }
            let limit = filter.limit.clamp(1, MAX_SESSIONS_PER_PAGE) as i64;
            let offset = filter.offset as i64;
            let query = search_text(filter.query.as_deref());
            let fts = query.as_deref().and_then(fts_match_expression);
            let kind = filter.kind.sql_condition(readable);
            let (matches, found) = (
                search_matches(fts.is_some()),
                found_by_search(fts.is_some()),
            );
            let or_below = if filter.chat_fails_with_sub_agent {
                format!(
                    "OR {}",
                    chat_with_failed_sub_agent_sql(readable, &below_a_chat_sql(readable))
                )
            } else {
                String::new()
            };
            let under = if filter.under.is_some() {
                let below = below_sql(readable, "s.session_uid = :under");
                format!(
                    "s.session_uid <> :under AND s.session_uid IN ({below} SELECT uid FROM below)"
                )
            } else {
                ":under IS NULL".into()
            };
            let forks = if filter.forks_of.is_some() {
                crate::forks_of_sql(readable, ":forks_of")
            } else {
                ":forks_of IS NULL".into()
            };
            let has_signal = crate::has_signal_sql(":signal");
            let page = format!(
                "{matches}
                 SELECT s.* FROM sessions s
                 WHERE s.team_id IN (SELECT value FROM json_each(:teams))
                   AND (s.visibility = 'team' OR s.actor_handle = :caller OR :can_audit)
                   AND (:allowed_repos IS NULL
                        OR s.repo_slug IN (SELECT value FROM json_each(:allowed_repos)))
                   AND (:harness IS NULL OR s.harness = :harness)
                   AND (:repo IS NULL OR s.repo_slug = :repo)
                   AND (:actor IS NULL OR s.actor_handle = :actor)
                   AND (:model IS NULL OR s.primary_model = :model)
                   AND (:has_error IS NULL OR (s.error_count > 0 {or_below}) = :has_error)
                   AND (:since IS NULL OR s.ended_at >= :since)
                   AND (:until IS NULL OR s.started_at <= :until)
                   AND {found}
                   AND {under}
                   AND {forks}
                   AND (:signal IS NULL OR {has_signal})
                   {kind}
                 ORDER BY s.started_at DESC, s.session_uid DESC
                 LIMIT :limit OFFSET :offset"
            );
            let mut stmt = conn.prepare(&crate::session_rows_sql(&page, readable))?;
            let teams = serde_json::to_string(&caller.team_ids).unwrap_or_else(|_| "[]".into());
            let allowed_repos = repos_json(&caller);
            let rows = stmt.query_map(
                named_params! {
                    ":teams": teams,
                    ":allowed_repos": allowed_repos,
                    ":caller": caller.actor_handle,
                    ":can_audit": caller.role.can_audit_private(),
                    ":harness": filter.harness,
                    ":repo": filter.repo_slug,
                    ":actor": filter.actor_handle,
                    ":model": filter.model,
                    ":has_error": filter.has_error,
                    ":since": filter.since.map(|d| d.to_rfc3339()),
                    ":until": filter.until.map(|d| d.to_rfc3339()),
                    ":query": query,
                    ":fts": fts,
                    ":under": filter.under,
                    ":forks_of": filter.forks_of,
                    ":signal": filter.signal,
                    ":limit": limit,
                    ":offset": offset,
                },
                session_summary,
            )?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
        if let Some(entry) = crate::private_search_audit(reader, asked, &found) {
            self.append_audit(entry).await?;
        }
        self.look(move |db| {
            Box::pin(async move {
                let mut found = found;
                add_measures(db, &mut found).await?;
                Ok(found)
            })
        })
        .await
    }

    async fn get_session_page(
        &self,
        caller: &CallerContext,
        session_uid: &str,
        include_raw: bool,
        event_limit: u32,
        start: PageStart<'_>,
    ) -> Result<SessionDetail, StoreError> {
        let reader = caller.clone();
        let sid = session_uid.to_string();
        let limit = event_limit.clamp(1, MAX_EVENTS_PER_PAGE) as i64;
        let (offset, after) = match start {
            PageStart::Offset(n) => (i64::from(n), None),
            PageStart::After(uid) => (0, Some(uid.to_string())),
        };

        let detail = self.read(move |conn| {
            let ses = session_row(conn, &reader, &sid)?
                .ok_or_else(|| crate::no_such_session(&sid))?;

            if !can_read_session(
                &reader,
                &ses.team_id,
                &ses.actor_handle,
                ses.visibility,
                ses.repo_slug.as_deref(),
            ) {
                return Err(crate::no_such_session(&sid));
            }
            let from: (i64, String, String) = match after {
                None => (i64::MIN, String::new(), String::new()),
                Some(uid) => conn
                    .query_row(
                        "SELECT seq_num, occurred_at, event_uid FROM events
                         WHERE event_uid = ?1 AND session_uid = ?2",
                        params![uid, sid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?
                    .ok_or_else(|| unknown_start(&uid))?,
            };
            let mut estmt = conn.prepare(
                "SELECT e.event_uid, e.session_uid, e.seq_num, e.parent_event_uid, e.event_kind,
                        e.role, e.model, e.occurred_at, e.text_body, e.redaction_count, e.raw_zstd,
                        e.zstd_dict_id, tc.tool_name, tc.status, tc.error_summary, tc.call_id,
                        e.raw_bytes_uncomp, e.raw_sha256,
                        COALESCE(e.duration_ms, tc.duration_ms), e.ttft_ms, e.cost_usd, e.span_kind,
                        e.cost_estimated
                 FROM events e
                 LEFT JOIN tool_calls tc ON tc.event_uid = e.event_uid
                 WHERE e.session_uid = ?1 AND e.seq_num >= ?4
                   AND (e.seq_num, e.occurred_at, e.event_uid) > (?4, ?5, ?6)
                 ORDER BY e.seq_num ASC, e.occurred_at ASC, e.event_uid ASC
                 LIMIT ?2 OFFSET ?3",
            )?;
            let (mut events, mut call_ids) = (Vec::new(), Vec::new());
            let rows = estmt.query_map(params![sid, limit, offset, from.0, from.1, from.2], |r| {
                let raw_zst: Vec<u8> = r.get(10)?;
                let dict_id: i32 = r.get(11)?;
                let (event_uid, raw_len): (String, i64) = (r.get(0)?, r.get(16)?);
                let sha256: Vec<u8> = r.get(17)?;
                let mut text_body: String = r.get(8)?;
                let read = || {
                    crate::raw_or_reason(
                        &raw_zst, dict_id, raw_len, &sha256, &event_uid, &mut text_body,
                    )
                };
                let (raw_json, is_unreadable) = include_raw.then(read).unzip();
                let event = StoredEvent {
                    event_uid,
                    session_uid: r.get(1)?,
                    seq_num: r.get(2)?,
                    parent_event_uid: r.get(3)?,
                    event_kind: r.get(4)?,
                    role: r.get(5)?,
                    model: r.get(6)?,
                    occurred_at: r.get(7)?,
                    text_body,
                    redaction_count: r.get(9)?,
                    raw_verbatim_json: raw_json,
                    is_unreadable: is_unreadable == Some(true),
                    tool_name: r.get(12)?,
                    tool_status: r.get(13)?,
                    error_summary: r.get(14)?,
                    started_session_uid: None,
                    duration_ms: r.get(18)?,
                    ttft_ms: r.get(19)?,
                    cost_usd: r.get(20)?,
                    cost_estimated: r.get(22)?,
                    span_kind: r.get(21)?,
                };
                Ok((event, r.get::<_, Option<String>>(15)?))
            })?;
            for row in rows {
                let (event, call_id) = row?;
                events.push(event);
                call_ids.push(call_id);
            }
            let started = conn
                .prepare_cached(&crate::started_by_calls_sql(readable, ":uid"))?
                .query_map(
                    named_params! {
                        ":uid": sid,
                        ":teams": teams_json(&reader),
                        ":caller": reader.actor_handle,
                        ":can_audit": reader.role.can_audit_private(),
                        ":allowed_repos": repos_json(&reader),
                    },
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<Result<HashMap<String, String>, _>>()?;
            crate::name_started_sessions(&mut events, &call_ids, &started);

            let mut fstmt = conn.prepare(
                "SELECT DISTINCT path_rel, op FROM files_touched WHERE session_uid = ?1 ORDER BY path_rel ASC, op ASC",
            )?;
            let files_touched: Vec<(String, String)> = fstmt
                .query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(Result::ok)
                .collect();

            Ok(SessionDetail {
                session: ses,
                events,
                files_touched,
            })
        })
        .await?;

        let ses = &detail.session;
        if ses.visibility == Visibility::Private && ses.actor_handle != caller.actor_handle {
            self.append_audit(NewAuditEntry {
                actor_type: caller.actor_type.clone(),
                actor_id: caller.actor_id.clone(),
                actor_handle: caller.actor_handle.clone(),
                action: "session.audit_read_private".into(),
                target_type: Some("session".into()),
                target_id: Some(ses.session_uid.clone()),
                outcome: "allow".into(),
                detail_json: format!(r#"{{"owner":"{}"}}"#, ses.actor_handle),
            })
            .await?;
        }
        self.look(move |db| {
            Box::pin(async move {
                let mut detail = detail;
                add_measures(db, std::slice::from_mut(&mut detail.session)).await?;
                Ok(detail)
            })
        })
        .await
    }

    async fn top_failures(
        &self,
        caller: &CallerContext,
        repo_slug: Option<&str>,
        harness: Option<&str>,
        limit: u32,
    ) -> Result<Vec<FailureAggregate>, StoreError> {
        let caller = caller.clone();
        let repo_slug = repo_slug.map(str::to_string);
        let harness = harness.map(str::to_string);
        let limit = limit.clamp(1, 100) as i64;

        self.read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT tc.harness, tc.tool_name, COALESCE(tc.error_fingerprint, 'unknown'),
                        COALESCE(MAX(tc.error_summary), ''), COUNT(DISTINCT COALESCE(tc.session_uid || ' ' || NULLIF(tc.call_id, ''),
                                                tc.tool_call_uid)) AS failed_calls,
                        MAX(tc.occurred_at)
                 FROM tool_calls tc
                 JOIN sessions s ON s.session_uid = tc.session_uid
                 WHERE tc.status IN ('error', 'timeout', 'denied')
                   AND s.team_id IN (SELECT value FROM json_each(?6))
                   AND (?7 IS NULL OR s.repo_slug IN (SELECT value FROM json_each(?7)))
                   AND (?1 IS NULL OR s.repo_slug = ?1)
                   AND (?2 IS NULL OR tc.harness = ?2)
                   AND (s.visibility = 'team' OR s.actor_handle = ?3 OR ?4 = 1)
                 GROUP BY tc.harness, tc.tool_name, tc.error_fingerprint
                 ORDER BY failed_calls DESC, MAX(tc.occurred_at) DESC
                 LIMIT ?5",
            )?;
            let can_audit = if caller.role.can_audit_private() {
                1
            } else {
                0
            };
            let rows = stmt.query_map(
                params![
                    repo_slug,
                    harness,
                    caller.actor_handle,
                    can_audit,
                    limit,
                    teams_json(&caller),
                    repos_json(&caller)
                ],
                |r| {
                    Ok(FailureAggregate {
                        harness: r.get(0)?,
                        tool_name: r.get(1)?,
                        error_fingerprint: r.get(2)?,
                        sample_summary: r.get(3)?,
                        occurrences: r.get(4)?,
                        last_seen_at: r.get(5)?,
                    })
                },
            )?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    async fn archive_stats(&self, caller: &CallerContext) -> Result<ArchiveStats, StoreError> {
        let caller = caller.clone();
        self.read(move |conn| {
            let can_audit = if caller.role.can_audit_private() {
                1
            } else {
                0
            };
            let teams = teams_json(&caller);
            let repos = repos_json(&caller);
            let (sc, ec, tc, errc, tin, tout, tcr): (i64, i64, i64, i64, i64, i64, i64) = conn
                .query_row(
                "SELECT COUNT(*), COALESCE(SUM(event_count),0), COALESCE(SUM(tool_call_count),0),
                            COALESCE(SUM(error_count),0), COALESCE(SUM(input_tokens),0),
                            COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0)
                     FROM sessions
                     WHERE team_id IN (SELECT value FROM json_each(?3))
                       AND (?4 IS NULL OR repo_slug IN (SELECT value FROM json_each(?4)))
                       AND (visibility = 'team' OR actor_handle = ?1 OR ?2 = 1)",
                params![caller.actor_handle, can_audit, teams, repos],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )?;
            let (raw_comp, raw_uncomp): (i64, i64) = conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(raw_zstd)),0), COALESCE(SUM(raw_bytes_uncomp),0)
                 FROM events
                 WHERE session_uid IN (
                     SELECT session_uid FROM sessions
                     WHERE team_id IN (SELECT value FROM json_each(?3))
                       AND (?4 IS NULL OR repo_slug IN (SELECT value FROM json_each(?4)))
                       AND (visibility = 'team' OR actor_handle = ?1 OR ?2 = 1))",
                params![caller.actor_handle, can_audit, teams, repos],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut hstmt = conn.prepare(
                "SELECT harness, COUNT(*) FROM sessions
                 WHERE team_id IN (SELECT value FROM json_each(?3))
                       AND (?4 IS NULL OR repo_slug IN (SELECT value FROM json_each(?4)))
                   AND (visibility = 'team' OR actor_handle = ?1 OR ?2 = 1)
                 GROUP BY harness ORDER BY COUNT(*) DESC",
            )?;
            let by_harness: Vec<(String, i64)> = hstmt
                .query_map(params![caller.actor_handle, can_audit, teams, repos], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .filter_map(Result::ok)
                .collect();

            Ok(ArchiveStats {
                session_count: sc,
                event_count: ec,
                tool_call_count: tc,
                error_count: errc,
                total_input_tokens: tin,
                total_output_tokens: tout,
                total_cache_read_tokens: tcr,
                total_raw_compressed_bytes: raw_comp,
                total_raw_uncompressed_bytes: raw_uncomp,
                by_harness,
            })
        })
        .await
    }

    async fn session_counts(
        &self,
        caller: &CallerContext,
        query: Option<&str>,
    ) -> Result<SessionCounts, StoreError> {
        let caller = caller.clone();
        let query = search_text(query);
        self.read(move |conn| {
            let fts = query.as_deref().and_then(fts_match_expression);
            let (matches, found) = (
                search_matches(fts.is_some()),
                found_by_search(fts.is_some()),
            );
            let parent = parent_joined(readable);
            // why: as a plain column SQLite also looks for NULL in the whole set, for every session; CASE asks only for true
            let mut stmt = conn.prepare(&format!(
                "{matches}
                 SELECT {}, s.actor_handle, s.harness, s.repo_slug,
                        CASE WHEN s.error_count > 0 OR {} THEN TRUE ELSE FALSE END, {found} IS TRUE
                 FROM sessions s {} WHERE {}",
                parent.below_a_chat,
                chat_with_failed_sub_agent_sql(readable, &parent.below_a_chat),
                parent.join,
                readable("s."),
            ))?;
            let rows = stmt.query_map(
                named_params! {
                    ":teams": teams_json(&caller),
                    ":allowed_repos": repos_json(&caller),
                    ":caller": caller.actor_handle,
                    ":can_audit": caller.role.can_audit_private(),
                    ":query": query,
                    ":fts": fts,
                },
                |r| {
                    Ok(CountRow {
                        is_sub_agent: r.get(0)?,
                        actor: r.get(1)?,
                        harness: r.get(2)?,
                        repo: r.get(3)?,
                        has_errors: r.get(4)?,
                        sessions: r.get(5)?,
                    })
                },
            )?;
            Ok(SessionCounts::from_rows(
                rows.collect::<Result<Vec<_>, _>>()?,
            ))
        })
        .await
    }

    async fn families(
        &self,
        caller: &CallerContext,
        session_uids: &[String],
    ) -> Result<HashMap<String, Family>, StoreError> {
        let caller = caller.clone();
        let uids = serde_json::to_string(session_uids).unwrap_or_else(|_| "[]".into());
        self.read(move |conn| {
            let sql = FamilySql::new(
                readable,
                "s.session_uid IN (SELECT value FROM json_each(:uids))",
            );
            let (teams, repos) = (teams_json(&caller), repos_json(&caller));
            let who = named_params! {
                ":uids": uids,
                ":teams": teams,
                ":allowed_repos": repos,
                ":caller": caller.actor_handle,
                ":can_audit": caller.role.can_audit_private(),
            };
            let mut out: HashMap<String, Family> = HashMap::new();
            let mut stmt = conn.prepare(&sql.sub_agents)?;
            let mut rows = stmt.query(who)?;
            while let Some(r) = rows.next()? {
                let family = out.entry(r.get(0)?).or_default();
                (family.sub_agents, family.sub_agent_errors) = (r.get(1)?, r.get(2)?);
            }
            let mut stmt = conn.prepare(&sql.parents)?;
            let mut rows = stmt.query(who)?;
            while let Some(r) = rows.next()? {
                let start: String = r.get(0)?;
                let parent = SessionName {
                    session_uid: r.get(1)?,
                    title: r.get(2)?,
                    sub_agent: r.get(3)?,
                };
                out.entry(start.clone())
                    .or_default()
                    .add_parent(&start, parent);
            }
            let mut stmt = conn.prepare(&sql.starts)?;
            let mut rows = stmt.query(who)?;
            while let Some(r) = rows.next()? {
                out.entry(r.get(0)?).or_default().started_by_event = r.get(1)?;
            }
            Ok(out)
        })
        .await
    }

    async fn append_audit(&self, entry: NewAuditEntry) -> Result<i64, StoreError> {
        self.run_blocking(move |conn| {
            let now = Utc::now().to_rfc3339();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let seq = append_audit_in_tx(&tx, &entry, &now)?;
            tx.commit()?;
            Ok(seq)
        })
        .await
    }

    async fn list_audit(
        &self,
        caller: &CallerContext,
        limit: u32,
    ) -> Result<Vec<AuditEntry>, StoreError> {
        let limit = limit.clamp(1, 500) as i64;
        let teams = teams_json(caller);
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT audit_seq, occurred_at, actor_type, actor_id, actor_handle,
                        action, target_type, target_id, outcome, detail_json
                 FROM audit_log a
                 WHERE NOT EXISTS (SELECT 1 FROM teams
                                   WHERE team_id NOT IN (SELECT value FROM json_each(?2)))
                    OR EXISTS (SELECT 1 FROM tokens t
                               WHERE t.token_id IN (a.actor_id, a.target_id)
                                 AND t.team_id IN (SELECT value FROM json_each(?2)))
                    OR EXISTS (SELECT 1 FROM operator_teams ot
                               WHERE ot.operator_id IN (a.actor_id, a.target_id)
                                 AND ot.team_id IN (SELECT value FROM json_each(?2)))
                    OR (a.actor_id = 'unknown' AND EXISTS (
                        SELECT 1 FROM operators o
                        JOIN operator_teams ot ON ot.operator_id = o.operator_id
                        WHERE o.handle = a.actor_handle
                          AND ot.team_id IN (SELECT value FROM json_each(?2))))
                 ORDER BY audit_seq DESC LIMIT ?1",
            )?;
            let mut out = Vec::new();
            let rows = stmt.query_map(params![limit, teams], |r| {
                Ok(AuditEntry {
                    audit_seq: r.get(0)?,
                    occurred_at: r.get(1)?,
                    actor_type: r.get(2)?,
                    actor_id: r.get(3)?,
                    actor_handle: r.get(4)?,
                    action: r.get(5)?,
                    target_type: r.get(6)?,
                    target_id: r.get(7)?,
                    outcome: r.get(8)?,
                    detail_json: r.get(9)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    async fn health_check(&self) -> Result<(), StoreError> {
        self.read(|conn| {
            let _: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
            Ok(())
        })
        .await
    }

    async fn diagnostics(&self) -> Result<StorageDiagnostics, StoreError> {
        let db_path = self.db_path.clone();
        self.run_blocking(move |conn| {
            let schema_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            let integrity: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
            let sessions_count: i64 =
                conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
            let events_count: i64 =
                conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
            let operators_count: i64 =
                conn.query_row("SELECT COUNT(*) FROM operators", [], |r| r.get(0))?;
            let active_tokens_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM tokens WHERE revoked_at IS NULL",
                [],
                |r| r.get(0),
            )?;
            let storage_bytes = db_path
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            Ok(StorageDiagnostics {
                backend: "sqlite-wal".into(),
                schema_version,
                journal_mode,
                integrity_ok: integrity == "ok",
                storage_bytes,
                sessions_count,
                events_count,
                operators_count,
                active_tokens_count,
            })
        })
        .await
    }

    async fn compact(&self) -> Result<CompactReport, StoreError> {
        self.run_blocking(move |conn| {
            // why: right after VACUUM the file can still have its old size, while SQLite knows the new one
            let measure_storage = |c: &Connection| -> Result<u64, StoreError> {
                let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
                let page_size: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
                Ok(pages.saturating_mul(page_size).max(0).cast_unsigned())
            };
            let raw_bytes_before: u64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(LENGTH(raw_zstd)), 0) FROM events",
                    [],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0)
                .cast_unsigned();
            let storage_bytes_before = measure_storage(conn)?;

            let mut rows_scanned = 0u64;
            let mut rows_recompressed = 0u64;
            let mut last_uid = String::new();
            loop {
                let mut batch: Vec<(String, Vec<u8>, i32, i64)> = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT event_uid, raw_zstd, zstd_dict_id, raw_bytes_uncomp
                         FROM events
                         WHERE zstd_dict_id != ?1 AND event_uid > ?2
                         ORDER BY event_uid ASC
                         LIMIT 256",
                    )?;
                    let rows = stmt.query_map(params![ZSTD_DICT_V1_ID, last_uid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Vec<u8>>(1)?,
                            r.get::<_, i32>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })?;
                    for item in rows {
                        batch.push(item?);
                    }
                }
                if batch.is_empty() {
                    break;
                }
                let mut updates: Vec<(String, Vec<u8>, i32)> = Vec::new();
                for (uid, old_zst, old_dict, raw_len) in batch {
                    last_uid = uid.clone();
                    rows_scanned += 1;
                    if let Ok(raw) = crate::stored_raw(&old_zst, old_dict, raw_len)
                        && let Ok((new_zst, new_dict)) = zstd_compress_adaptive(&raw, 7)
                        && new_zst.len() < old_zst.len()
                    {
                        updates.push((uid, new_zst, new_dict));
                    }
                }
                if !updates.is_empty() {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    for (uid, new_zst, new_dict) in updates {
                        tx.execute(
                            "UPDATE events SET raw_zstd = ?2, zstd_dict_id = ?3 WHERE event_uid = ?1",
                            params![uid, new_zst, new_dict],
                        )?;
                        rows_recompressed += 1;
                    }
                    tx.commit()?;
                }
            }

            conn.execute("INSERT INTO events_fts(events_fts) VALUES('optimize')", [])?;
            conn.execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
            )?;

            let raw_bytes_after: u64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(LENGTH(raw_zstd)), 0) FROM events",
                    [],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0)
                .cast_unsigned();
            let storage_bytes_after = measure_storage(conn)?;

            Ok(CompactReport {
                backend: "sqlite-wal".into(),
                rows_scanned,
                rows_recompressed,
                raw_bytes_before,
                raw_bytes_after,
                storage_bytes_before,
                storage_bytes_after,
                target_dict_id: ZSTD_DICT_V1_ID,
            })
        })
        .await
        .map_err(|e| match e {
            StoreError::Sqlite(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
            {
                StoreError::Conflict("another program was writing to the archive, so compacting did not finish. No chats were lost. Stop tapekeepd, then try again.".into())
            }
            e => e,
        })
    }
}

fn settle_title(
    tx: &Connection,
    session_uid: &str,
    new: &str,
    is_from_tool: bool,
) -> Result<(), StoreError> {
    let old: String = tx.query_row(
        "SELECT title FROM sessions WHERE session_uid = ?1",
        params![session_uid],
        |r| r.get(0),
    )?;
    if old == new || new.is_empty() {
        return Ok(());
    }
    let mut is_better = hides_cut_secret(&old, new);
    if !is_better && is_from_tool {
        let first_prompt: Option<String> = tx
            .prepare_cached(crate::FIRST_PROMPT_SQL)?
            .query_row(params![session_uid], |r| r.get(0))
            .optional()?;
        is_better = crate::replaces_prompt(&old, new, first_prompt.as_deref());
    }
    if is_better {
        tx.execute(
            "UPDATE sessions SET title = ?2 WHERE session_uid = ?1",
            params![session_uid, new],
        )?;
    }
    Ok(())
}

fn take_newer_copy(
    tx: &Connection,
    session_uid: &str,
    event_uid: &str,
    new: &NewCopy<'_>,
) -> Result<Option<String>, StoreError> {
    let stored = tx
        .prepare_cached(
            "SELECT text_body, raw_bytes_uncomp, raw_sha256, event_kind, role, model,
                    parent_event_uid, seq_num, occurred_at, redaction_count
             FROM events WHERE event_uid = ?1 AND session_uid = ?2",
        )?
        .query_row(params![event_uid, session_uid], |r| {
            Ok(EventCopy {
                text: r.get(0)?,
                raw_markers: 0,
                raw_len: r.get(1)?,
                raw_sha: r.get(2)?,
                kind: r.get(3)?,
                role: r.get(4)?,
                model: r.get(5)?,
                parent: r.get(6)?,
                seq: r.get(7)?,
                occurred_at: r.get(8)?,
                redactions: r.get(9)?,
            })
        })
        .optional()?;
    let Some(mut stored) = stored else {
        return Ok(None);
    };
    if only_raw_differs(&stored, &new.copy) {
        let (raw_zstd, dict_id): (Vec<u8>, i32) = tx.query_row(
            "SELECT raw_zstd, zstd_dict_id FROM events WHERE event_uid = ?1",
            params![event_uid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        stored.raw_markers = markers_in_stored_raw(&raw_zstd, dict_id, stored.raw_len)?;
    }
    let Some(merged) = merge(&stored, &new.copy) else {
        return Ok(None);
    };
    let copy = merged.copy;
    if merged.takes_new_content {
        tx.execute(
            "UPDATE events SET text_body = ?2, raw_zstd = ?3, raw_sha256 = ?4,
                    raw_bytes_uncomp = ?5, zstd_dict_id = ?6, batch_key = ?7
             WHERE event_uid = ?1",
            params![
                event_uid,
                copy.text,
                new.raw_zstd,
                copy.raw_sha,
                copy.raw_len,
                new.zstd_dict_id,
                new.batch_key,
            ],
        )?;
    }
    if copy != stored {
        tx.execute(
            "UPDATE events SET event_kind = ?2, role = ?3, model = ?4, parent_event_uid = ?5,
                    seq_num = ?6, occurred_at = ?7, redaction_count = ?8
             WHERE event_uid = ?1",
            params![
                event_uid,
                copy.kind,
                copy.role,
                copy.model,
                copy.parent,
                copy.seq,
                copy.occurred_at,
                copy.redactions,
            ],
        )?;
    }
    if copy.occurred_at != stored.occurred_at {
        for table in ["tool_calls", "files_touched"] {
            tx.execute(
                &format!("UPDATE {table} SET occurred_at = ?2 WHERE event_uid = ?1"),
                params![event_uid, copy.occurred_at],
            )?;
        }
    }
    let tool_changed = take_newer_tool_state(tx, session_uid, event_uid, new, &copy)?;
    if tool_changed || copy.kind != stored.kind || copy.role != stored.role {
        for sql in tool_counts_sql("?1", "?1") {
            tx.execute(&sql, params![session_uid])?;
        }
    }
    Ok(Some(copy.occurred_at))
}

fn take_newer_tool_state(
    tx: &Connection,
    session_uid: &str,
    event_uid: &str,
    new: &NewCopy<'_>,
    copy: &EventCopy,
) -> Result<bool, StoreError> {
    let Some(tc) = &new.ev.tool_call else {
        return Ok(false);
    };
    let is_result = is_result_event(new.ev);
    let stored = tx
        .query_row(
            "SELECT call_id, tool_name, status, exit_code, duration_ms, error_fingerprint,
                    error_summary
             FROM tool_calls WHERE event_uid = ?1",
            params![event_uid],
            |r| {
                Ok(ToolCallRecord {
                    started_session_uid: None,
                    call_id: r.get(0)?,
                    tool_name: r.get(1)?,
                    status: tool_status(&r.get::<_, String>(2)?),
                    exit_code: r.get(3)?,
                    duration_ms: r.get(4)?,
                    error_fingerprint: r.get(5)?,
                    error_summary: r.get(6)?,
                })
            },
        )
        .optional()?;
    let stored = stored.map(|tc| ToolState::new(tc, is_result));
    if stored >= Some(ToolState::new(tc.clone(), is_result)) {
        return Ok(false);
    }
    tx.execute(
        "DELETE FROM tool_calls WHERE event_uid = ?1",
        params![event_uid],
    )?;
    let call_id = tc.call_id.as_deref().unwrap_or("");
    tx.execute(
        "INSERT INTO tool_calls
         (tool_call_uid, event_uid, session_uid, team_id, harness, tool_name, call_id, status,
          exit_code, error_fingerprint, error_summary, duration_ms, occurred_at,
          started_session_uid)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        params![
            derive_tool_call_uid(event_uid, call_id, &tc.tool_name),
            event_uid,
            session_uid,
            new.team_id,
            new.harness,
            tc.tool_name,
            tc.call_id,
            tc.status.as_str(),
            tc.exit_code,
            tc.error_fingerprint,
            tc.error_summary,
            tc.duration_ms,
            copy.occurred_at,
            tc.started_session_uid,
        ],
    )?;
    Ok(true)
}

fn usage_key_of_event(tx: &Connection, event_uid: &str) -> Result<Option<String>, StoreError> {
    Ok(tx
        .query_row(
            "SELECT MIN(usage_dedup_key) FROM usage_tokens WHERE event_uid = ?1",
            params![event_uid],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

fn earlier_rows_of_call(
    conn: &Connection,
    session_uid: &str,
    call_id: &str,
) -> Result<SameCall, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT COUNT(*), COUNT(CASE WHEN tc.status IN {FAILED_STATUSES_SQL} THEN 1 END),
                MIN(CASE WHEN NOT {RESULT_EVENT_SQL} THEN tc.tool_name END)
         FROM tool_calls tc JOIN events e ON e.event_uid = tc.event_uid
         WHERE tc.session_uid = ?1 AND tc.call_id = ?2"
    ))?;
    Ok(stmt.query_row(params![session_uid, call_id], |r| {
        Ok(SameCall {
            rows: r.get(0)?,
            failed_rows: r.get(1)?,
            call_name: r.get(2)?,
        })
    })?)
}

// why: a client reports one reply's usage several times while it grows, so the largest report counts
fn raise_stored_usage(
    conn: &Connection,
    session_uid: &str,
    key: &str,
    u: &UsageRecord,
) -> Result<([i64; 5], [i64; 5]), StoreError> {
    let stored = conn
        .prepare_cached(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    reasoning_tokens
             FROM usage_tokens WHERE usage_dedup_key = ?1 AND session_uid = ?2",
        )?
        .query_row(params![key, session_uid], |r| {
            Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
        })
        .optional()?;
    let Some(stored) = stored else {
        return Ok(([0; 5], [0; 5]));
    };
    let added = usage_increase(stored, u);
    if added != [0; 5] {
        conn.prepare_cached(
            "UPDATE usage_tokens SET
               input_tokens = input_tokens + ?2,
               output_tokens = output_tokens + ?3,
               cache_read_tokens = cache_read_tokens + ?4,
               cache_write_tokens = cache_write_tokens + ?5,
               reasoning_tokens = reasoning_tokens + ?6
             WHERE usage_dedup_key = ?1",
        )?
        .execute(params![
            key, added[0], added[1], added[2], added[3], added[4]
        ])?;
    }
    Ok((added, std::array::from_fn(|i| stored[i] + added[i])))
}

fn search_text(query: Option<&str>) -> Option<String> {
    query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

// why: opening every match to learn its session takes seconds for a common word, so many matches are checked session by session
fn search_matches(has_words: bool) -> &'static str {
    if has_words {
        "WITH hits(id) AS MATERIALIZED (
             SELECT rowid FROM events_fts WHERE events_fts MATCH :fts),
         few(yes) AS MATERIALIZED (
             SELECT COUNT(*) <= 5000 FROM (SELECT 1 FROM hits LIMIT 5001))"
    } else {
        ""
    }
}

fn found_by_search(has_words: bool) -> String {
    let in_text = if has_words {
        "CASE WHEN (SELECT yes FROM few)
              THEN s.session_uid IN (SELECT e.session_uid
                                     FROM hits JOIN events e ON e.rowid = hits.id)
              ELSE EXISTS (SELECT 1 FROM events e
                           WHERE e.session_uid = s.session_uid AND e.rowid IN hits) END"
    } else {
        ":fts IS NOT NULL"
    };
    format!(
        "(:query IS NULL
          OR instr(lower(s.title), :query) > 0
          OR instr(lower(s.repo_slug), :query) > 0
          OR instr(lower(s.harness), :query) > 0
          OR instr(lower(s.actor_handle), :query) > 0
          OR {in_text})"
    )
}

// why: FTS5 splits a quoted string on punctuation just as it split the text, so "main.rs" finds main then rs
fn fts_match_expression(query: &str) -> Option<String> {
    let words: Vec<String> = search_words(query)
        .map(|w| format!("\"{}\"*", w.replace(['"', '\0'], " ")))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tapekeep_auth::{HashParams, hash_password_sync, mint_scoped_token};
    use tapekeep_schema::{
        EventKind, EventRecord, HarnessKind, RedactionProof, SessionUpsert, UsageRecord,
        WIRE_SCHEMA_VERSION,
    };

    #[tokio::test]
    async fn idempotent_ingest_dedups_events_usage_and_blocks_revoked_token() {
        let store = SqliteStore::open_in_memory().unwrap();
        let team = store
            .ensure_team("engineering", "Engineering", Visibility::Team)
            .await
            .unwrap();
        let phc =
            hash_password_sync("super-secure-pass-1".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("dev", &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let admin_ctx = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: "dev".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let minted = mint_scoped_token(TokenScope::Ingest);
        store
            .insert_token(
                crate::NewTokenParams {
                    token_id: &minted.token_id,
                    token_hash: &minted.token_hash,
                    token_prefix: &minted.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "alice",
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &admin_ctx,
            )
            .await
            .unwrap();

        let batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_1".into(),
            host_label: "mbp".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "0.1.0".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions: vec![SessionUpsert {
                session_uid: "ses_1".into(),
                harness: HarnessKind::ClaudeCode,
                external_session_id: "ext-1".into(),
                parent_session_uid: None,
                parent_link: None,
                parent_call_id: None,
                title: Some("Inspect pool".into()),
                repo_slug: Some("github.com/acme/app".into()),
                git_branch: Some("main".into()),
                cwd_hash: None,
                primary_model: Some("claude-opus-4-6".into()),
                visibility: Some(Visibility::Team),
                title_from_tool: false,
                started_at: Utc::now(),
            }],
            events: vec![
                EventRecord {
                    event_uid: "evt_1".into(),
                    session_uid: "ses_1".into(),
                    seq_num: 1,
                    parent_event_uid: None,
                    event_kind: EventKind::AssistantMsg,
                    role: Some("assistant".into()),
                    model: Some("claude-opus-4-6".into()),
                    occurred_at: Utc::now(),
                    text_body: "first chunk".into(),
                    tool_call: None,
                    usage: Some(UsageRecord {
                        dedup_key: "claude:ext-1:msg_1".into(),
                        input_tokens: 100,
                        output_tokens: 40,
                        cache_read_tokens: 500,
                        cache_write_tokens: 0,
                        reasoning_tokens: 0,
                    }),
                    files_touched: vec![],
                    redaction_count: 0,
                    raw_verbatim_json: r#"{"type":"assistant","chunk":1}"#.into(),
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: None,
                    span_kind: None,
                },
                EventRecord {
                    event_uid: "evt_2".into(),
                    session_uid: "ses_1".into(),
                    seq_num: 2,
                    parent_event_uid: None,
                    event_kind: EventKind::AssistantMsg,
                    role: Some("assistant".into()),
                    model: Some("claude-opus-4-6".into()),
                    occurred_at: Utc::now(),
                    text_body: "second chunk".into(),
                    tool_call: None,
                    usage: Some(UsageRecord {
                        dedup_key: "claude:ext-1:msg_1".into(),
                        input_tokens: 100,
                        output_tokens: 40,
                        cache_read_tokens: 500,
                        cache_write_tokens: 0,
                        reasoning_tokens: 0,
                    }),
                    files_touched: vec![],
                    redaction_count: 0,
                    raw_verbatim_json: r#"{"type":"assistant","chunk":2}"#.into(),
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: None,
                    span_kind: None,
                },
            ],
        };

        let ack1 = store
            .ingest_batch(&minted.token_hash, "bat_1", &batch)
            .await
            .unwrap();
        assert_eq!(ack1.accepted, 2);
        assert!(!ack1.batch_replayed);

        let ack2 = store
            .ingest_batch(&minted.token_hash, "bat_1", &batch)
            .await
            .unwrap();
        assert!(ack2.batch_replayed);
        assert_eq!(ack2.accepted, 0);

        let detail = store
            .get_session_detail(&admin_ctx, "ses_1", true, 50, 0)
            .await
            .unwrap();
        assert_eq!(detail.session.event_count, 2);
        assert_eq!(detail.session.input_tokens, 100);
        assert_eq!(
            detail.events[0].raw_verbatim_json.as_deref(),
            Some(r#"{"type":"assistant","chunk":1}"#)
        );

        store
            .revoke_token(&minted.token_id, &admin_ctx)
            .await
            .unwrap();
        let err = store
            .ingest_batch(&minted.token_hash, "bat_2", &batch)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::Unauthorized(_)));
        let audits = store.list_audit(&admin_ctx, 20).await.unwrap();
        assert!(audits.iter().any(|a| a.outcome == "deny_revoked"));
    }

    #[tokio::test]
    async fn reads_finish_while_the_write_connection_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("a.db")).unwrap();
        let team = store
            .ensure_team("eng", "Eng", Visibility::Team)
            .await
            .unwrap();
        let person = |handle: &str, role| CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: format!("op_{handle}"),
            actor_handle: handle.into(),
            role,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let (alice, bob, owner) = (
            person("alice", OperatorRole::Member),
            person("bob", OperatorRole::Member),
            person("olga", OperatorRole::Owner),
        );
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO sessions (session_uid, team_id, actor_handle, visibility, harness,
                     external_session_id, started_at, ended_at, redactor_version, ruleset_sha256,
                     first_ingested_at, last_ingested_at)
                 VALUES ('ses_p', ?1, 'alice', 'private', 'codex', 'x', '', '', '', '', '', '')",
                params![team.team_id],
            )
            .unwrap();

        {
            let mut writer = store.conn.lock().unwrap();
            let tx = writer
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let (store, alice) = (store.clone(), alice.clone());
            let reads = std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                rt.block_on(async {
                    let filter = SessionFilter::default();
                    assert_eq!(store.list_sessions(&alice, &filter).await.unwrap().len(), 1);
                    let stats = store.archive_stats(&alice).await.unwrap();
                    assert_eq!(stats.session_count, 1);
                    let detail = store.get_session_detail(&alice, "ses_p", false, 10, 0);
                    assert_eq!(detail.await.unwrap().session.session_uid, "ses_p");
                    store.top_failures(&alice, None, None, 10).await.unwrap();
                    assert!(store.verify_bearer_token(b"none").await.unwrap().is_none());
                });
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !reads.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(reads.is_finished(), "a read waited for the writer");
            reads.join().unwrap();
            drop(tx);
        }

        let tok = mint_scoped_token(TokenScope::Read);
        let op = store
            .create_operator("tia", "x", OperatorRole::Member, &team.team_id)
            .await
            .unwrap();
        store
            .insert_token(
                crate::NewTokenParams {
                    token_id: &tok.token_id,
                    token_hash: &tok.token_hash,
                    token_prefix: &tok.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "tia",
                    scope: TokenScope::Read,
                    allowed_repos: None,
                    expires_at: None,
                },
                &CallerContext {
                    actor_id: op.operator_id.clone(),
                    ..owner.clone()
                },
            )
            .await
            .unwrap();
        let used = || -> Option<String> {
            let conn = store.conn.lock().unwrap();
            let sql = "SELECT last_used_at FROM tokens WHERE token_id = ?1";
            conn.query_row(sql, [&tok.token_id], |r| r.get(0)).unwrap()
        };
        assert_eq!(used(), None);
        let first = store.verify_bearer_token(&tok.token_hash).await.unwrap();
        assert_eq!(first.unwrap().actor_handle, "tia");
        let saved = used();
        assert!(
            saved.is_some(),
            "the date a token was last used is not saved"
        );
        store.verify_bearer_token(&tok.token_hash).await.unwrap();
        assert_eq!(used(), saved);
        store.revoke_token(&tok.token_id, &owner).await.unwrap();
        let revoked = store.verify_bearer_token(&tok.token_hash).await.unwrap();
        assert!(revoked.is_none());

        let refused = store.get_session_detail(&bob, "ses_p", false, 10, 0).await;
        assert!(matches!(refused, Err(StoreError::NotFound(_))));
        store
            .get_session_detail(&owner, "ses_p", false, 10, 0)
            .await
            .unwrap();
        let looked: Vec<String> = store
            .conn
            .lock()
            .unwrap()
            .prepare(
                "SELECT actor_handle FROM audit_log WHERE action = 'session.audit_read_private'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(looked, ["olga"]);
        assert!(store.readers.idle.lock().unwrap().len() <= MAX_READERS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_readers_share_the_pool_while_uploads_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("pool.db")).unwrap();
        let team = store
            .ensure_team("eng", "Eng", Visibility::Team)
            .await
            .unwrap();
        let op = store
            .create_operator("alice", "x", OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let owner = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: "alice".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let ing = mint_scoped_token(TokenScope::Ingest);
        store
            .insert_token(
                crate::NewTokenParams {
                    token_id: &ing.token_id,
                    token_hash: &ing.token_hash,
                    token_prefix: &ing.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "alice",
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &owner,
            )
            .await
            .unwrap();
        let batch_for = |n: usize| BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_pool".into(),
            host_label: "box".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "1.0".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions: vec![SessionUpsert {
                session_uid: format!("ses_pool_{n}"),
                harness: HarnessKind::ClaudeCode,
                external_session_id: format!("ext_{n}"),
                parent_session_uid: None,
                parent_link: None,
                parent_call_id: None,
                title: Some(format!("session {n}")),
                title_from_tool: false,
                repo_slug: Some("github.com/acme/pool".into()),
                git_branch: None,
                cwd_hash: None,
                primary_model: Some("test-model".into()),
                visibility: Some(Visibility::Team),
                started_at: Utc::now(),
            }],
            events: vec![EventRecord {
                event_uid: format!("ev_pool_{n}"),
                session_uid: format!("ses_pool_{n}"),
                seq_num: 1,
                parent_event_uid: None,
                event_kind: EventKind::AssistantMsg,
                role: Some("assistant".into()),
                model: None,
                occurred_at: Utc::now(),
                raw_verbatim_json: r#"{"text":"hello"}"#.into(),
                text_body: format!("hello {n}"),
                tool_call: None,
                usage: None,
                files_touched: Vec::new(),
                redaction_count: 0,
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            }],
        };
        store
            .ingest_batch(&ing.token_hash, "seed", &batch_for(0))
            .await
            .unwrap();

        let writer_store = store.clone();
        let writer_hash = ing.token_hash.clone();
        let writer = tokio::spawn(async move {
            for n in 1..=8 {
                writer_store
                    .ingest_batch(&writer_hash, &format!("idem_{n}"), &batch_for(n))
                    .await
                    .unwrap();
            }
        });
        let mut readers = Vec::new();
        for _ in 0..(MAX_READERS * 2) {
            let store = store.clone();
            let owner = owner.clone();
            let hash = ing.token_hash.clone();
            readers.push(tokio::spawn(async move {
                let filter = SessionFilter::default();
                for _ in 0..4 {
                    assert!(
                        !store
                            .list_sessions(&owner, &filter)
                            .await
                            .unwrap()
                            .is_empty()
                    );
                    assert!(store.archive_stats(&owner).await.unwrap().session_count >= 1);
                    let detail = store
                        .get_session_detail(&owner, "ses_pool_0", false, 10, 0)
                        .await
                        .unwrap();
                    assert_eq!(detail.session.session_uid, "ses_pool_0");
                    assert!(store.verify_bearer_token(&hash).await.unwrap().is_some());
                }
            }));
        }
        writer.await.unwrap();
        for reader in readers {
            reader.await.unwrap();
        }
        assert_eq!(store.archive_stats(&owner).await.unwrap().session_count, 9);
        assert!(store.readers.idle.lock().unwrap().len() <= MAX_READERS);
    }

    #[tokio::test]
    async fn private_session_isolated_from_other_team_member() {
        let store = SqliteStore::open_in_memory().unwrap();
        let team = store
            .ensure_team("eng", "Eng", Visibility::Team)
            .await
            .unwrap();
        let phc =
            hash_password_sync("super-secure-pass-2".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("alice", &phc, OperatorRole::Member, &team.team_id)
            .await
            .unwrap();
        let alice_ctx = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: "alice".into(),
            role: OperatorRole::Member,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let bob_ctx = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: "op_bob".into(),
            actor_handle: "bob".into(),
            role: OperatorRole::Member,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };

        let tok = mint_scoped_token(TokenScope::Ingest);
        store
            .insert_token(
                crate::NewTokenParams {
                    token_id: &tok.token_id,
                    token_hash: &tok.token_hash,
                    token_prefix: &tok.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "alice",
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &alice_ctx,
            )
            .await
            .unwrap();

        let batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_alice".into(),
            host_label: "mbp".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "0.1.0".into(),
                ruleset_sha256: "b".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions: vec![SessionUpsert {
                session_uid: "ses_priv".into(),
                harness: HarnessKind::Codex,
                external_session_id: "ext-priv".into(),
                parent_session_uid: None,
                parent_link: None,
                parent_call_id: None,
                title: None,
                repo_slug: None,
                git_branch: None,
                cwd_hash: None,
                primary_model: None,
                visibility: None,
                title_from_tool: false,
                started_at: Utc::now(),
            }],
            events: vec![],
        };
        store
            .ingest_batch(&tok.token_hash, "bat_p1", &batch)
            .await
            .unwrap();

        assert_eq!(
            store
                .list_sessions(&alice_ctx, &SessionFilter::default())
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_sessions(&bob_ctx, &SessionFilter::default())
                .await
                .unwrap()
                .len(),
            0
        );
        let err = store
            .get_session_detail(&bob_ctx, "ses_priv", false, 50, 0)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::NotFound(_)));
    }

    #[tokio::test]
    async fn automatic_pre_migration_backup_and_backup_restore_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("archive.db");

        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch(SQLITE_SCHEMA_DDL).unwrap();
            raw.execute_batch("PRAGMA user_version = 1;").unwrap();
        }

        let store = SqliteStore::open(&db_path).unwrap();
        let pre_bak = std::path::PathBuf::from(format!(
            "{}.pre-v{CURRENT_SQLITE_SCHEMA_VERSION}.bak",
            db_path.display()
        ));
        assert!(
            pre_bak.is_file(),
            "expected an automatic snapshot before the upgrade"
        );

        let team = store
            .ensure_team("core", "Core", Visibility::Team)
            .await
            .unwrap();
        let diag = store.diagnostics().await.unwrap();
        assert_eq!(diag.schema_version, CURRENT_SQLITE_SCHEMA_VERSION);
        assert!(diag.integrity_ok);

        let manual_bak = dir.path().join("manual.bak");
        store.backup_to(&manual_bak).unwrap();
        assert!(manual_bak.is_file());
        drop(store);

        let prev = SqliteStore::restore_from(&db_path, &manual_bak).unwrap();
        assert!(prev.is_some());
        let reopened = SqliteStore::open(&db_path).unwrap();
        let teams = reopened.list_teams().await.unwrap();
        assert!(teams.iter().any(|t| t.team_id == team.team_id));
    }

    async fn archive_with_teams(path: &Path, slugs: &[&str]) -> SqliteStore {
        let store = SqliteStore::open(path).unwrap();
        for slug in slugs {
            store
                .ensure_team(slug, slug, Visibility::Team)
                .await
                .unwrap();
        }
        store
    }

    fn slugs_in(path: &Path) -> Vec<String> {
        let conn = open_reader(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT slug FROM teams ORDER BY slug")
            .unwrap();
        let slugs = stmt.query_map([], |r| r.get(0)).unwrap();
        slugs.map(Result::unwrap).collect()
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            // why: SQLite makes these beside any archive that is only read
            .filter(|name| !name.ends_with("-wal") && !name.ends_with("-shm"))
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_restore_can_be_undone_and_keeps_every_safety_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.db");
        let old = dir.path().join("old.db");
        let store = archive_with_teams(&db, &["one"]).await;
        store.backup_to(&old).unwrap();
        store
            .ensure_team("two", "two", Visibility::Team)
            .await
            .unwrap();
        drop(store);

        let first = SqliteStore::restore_from(&db, &old).unwrap().unwrap();
        assert_eq!(slugs_in(&db), ["one"]);
        assert_eq!(slugs_in(&first), ["one", "two"]);

        let second = SqliteStore::restore_from(&db, &first).unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(slugs_in(&db), ["one", "two"]);
        assert_eq!(slugs_in(&first), ["one", "two"]);
        assert_eq!(slugs_in(&second), ["one"]);

        let third = SqliteStore::restore_from(&db, &old).unwrap().unwrap();
        assert_eq!(slugs_in(&first), ["one", "two"]);
        assert_eq!(slugs_in(&second), ["one"]);
        assert_eq!(slugs_in(&third), ["one", "two"]);
        assert!(!files_in(dir.path()).iter().any(|f| f.ends_with(".tmp")));
        #[cfg(unix)]
        for file in [&db, &first, &second, &third] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn two_safety_copies_in_one_second_get_different_names() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.db");
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        for _ in 0..3 {
            reserve_safety_copy(&db, now).unwrap();
        }
        assert_eq!(
            files_in(dir.path()),
            [
                "a.db.pre-restore-20270115T080000Z-2.bak",
                "a.db.pre-restore-20270115T080000Z-3.bak",
                "a.db.pre-restore-20270115T080000Z.bak",
            ]
        );
    }

    #[tokio::test]
    async fn the_safety_copy_has_what_only_the_wal_file_had() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        let live = dir.path().join("live.db");
        let store = archive_with_teams(&live, &["one"]).await;
        store.backup_to(&old).unwrap();
        store
            .run_blocking(|conn| {
                Ok(conn.execute_batch(
                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint = 0;",
                )?)
            })
            .await
            .unwrap();
        store
            .ensure_team("newest", "newest", Visibility::Team)
            .await
            .unwrap();

        // why: copied while the store is open, the files are as a killed server leaves them
        let killed = dir.path().join("killed");
        std::fs::create_dir(&killed).unwrap();
        let db = killed.join("a.db");
        std::fs::copy(&live, &db).unwrap();
        let only_main = killed.join("main.db");
        std::fs::copy(&live, &only_main).unwrap();
        assert_eq!(slugs_in(&only_main), ["one"]);
        std::fs::copy(beside(&live, "-wal"), beside(&db, "-wal")).unwrap();
        drop(store);

        let copy = SqliteStore::restore_from(&db, &old).unwrap().unwrap();
        assert_eq!(slugs_in(&copy), ["newest", "one"]);
        assert_eq!(slugs_in(&db), ["one"]);
    }

    #[tokio::test]
    async fn without_a_safety_copy_nothing_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        drop(archive_with_teams(&old, &["one"]).await);
        let db = dir.path().join("a.db");
        let damaged = b"this is not a database at all".repeat(100);
        std::fs::write(&db, &damaged).unwrap();
        let before = files_in(dir.path());

        let said = SqliteStore::restore_from(&db, &old)
            .unwrap_err()
            .to_string();
        assert!(said.contains("nothing was restored"), "{said}");
        assert_eq!(std::fs::read(&db).unwrap(), damaged);
        assert_eq!(files_in(dir.path()), before);
    }

    #[tokio::test]
    async fn only_a_tapekeep_backup_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.db");
        drop(archive_with_teams(&db, &["one"]).await);

        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        let text = dir.path().join("text.db");
        std::fs::write(&text, b"not a database, only text".repeat(100)).unwrap();
        let foreign = dir.path().join("foreign.db");
        Connection::open(&foreign)
            .unwrap()
            .execute_batch("CREATE TABLE z (a); PRAGMA user_version = 1;")
            .unwrap();
        let with_version = |name: &str, version: i64| {
            let path = dir.path().join(name);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SQLITE_SCHEMA_DDL).unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            path
        };
        let unversioned = with_version("unversioned.db", 0);
        let newer = with_version("newer.db", CURRENT_SQLITE_SCHEMA_VERSION + 1);
        let before = files_in(dir.path());

        for (src, why) in [
            (&empty, "the file is empty"),
            (&text, "cannot be read as a database"),
            (&foreign, "not a Tapekeep backup"),
            (&unversioned, "not a Tapekeep backup"),
            (&newer, "a newer Tapekeep made it"),
        ] {
            let said = SqliteStore::restore_from(&db, src).unwrap_err().to_string();
            assert!(said.contains(why), "{said}");
            assert_eq!(files_in(dir.path()), before);
            assert_eq!(slugs_in(&db), ["one"]);
        }
    }

    #[tokio::test]
    async fn a_backup_never_overwrites_its_own_archive() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.db");
        let store = archive_with_teams(&db, &["one"]).await;
        let mut own = vec![db.clone(), beside(&db, "-wal"), beside(&db, "-shm")];
        own.push(dir.path().join("new").join("..").join("a.db"));
        #[cfg(unix)]
        {
            let link = dir.path().join("link.db");
            std::os::unix::fs::symlink(&db, &link).unwrap();
            let hard_link = dir.path().join("hard-link.db");
            std::fs::hard_link(&db, &hard_link).unwrap();
            own.extend([link, hard_link]);
        }
        for dest in &own {
            let said = store.backup_to(dest).unwrap_err().to_string();
            assert!(said.contains("would overwrite the archive"), "{said}");
        }
        store
            .ensure_team("two", "two", Visibility::Team)
            .await
            .unwrap();
        assert!(store.diagnostics().await.unwrap().integrity_ok);

        let copy = dir.path().join("copy.db");
        store.backup_to(&copy).unwrap();
        store.backup_to(&copy).unwrap();
        assert_eq!(slugs_in(&copy), ["one", "two"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_a_new_folder_becomes_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        let db = shared.join("a.db");
        for _ in 0..2 {
            drop(SqliteStore::open(&db).unwrap());
            assert_eq!((mode(&shared), mode(&db)), (0o755, 0o600));
        }

        let opened = dir.path().join("opened");
        drop(SqliteStore::open(&opened.join("a.db")).unwrap());
        assert_eq!(mode(&opened), 0o700);

        let restored = dir.path().join("restored");
        SqliteStore::restore_from(&restored.join("a.db"), &db).unwrap();
        assert_eq!(mode(&restored), 0o700);
    }

    #[tokio::test]
    async fn compact_tells_what_it_saved_and_that_it_could_not() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.db");
        let store = archive_with_teams(&db, &["one"]).await;
        store
            .run_blocking(|conn| {
                conn.busy_timeout(std::time::Duration::from_millis(10))?;
                Ok(conn.execute_batch(
                    "CREATE TABLE junk (a);
                     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
                     INSERT INTO junk SELECT zeroblob(4000) FROM n;
                     DROP TABLE junk;",
                )?)
            })
            .await
            .unwrap();

        let other = Connection::open(&db).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let said = store.compact().await.unwrap_err().to_string();
        assert!(said.contains("did not finish"), "{said}");
        other.execute_batch("ROLLBACK").unwrap();
        drop(other);

        let report = store.compact().await.unwrap();
        assert!(report.storage_bytes_before > report.storage_bytes_after + 1_000_000);
        assert_eq!(
            report.storage_bytes_after,
            std::fs::metadata(&db).unwrap().len()
        );
    }

    fn archive_of_version_1(dir: &Path) -> PathBuf {
        let path = dir.join("archive.db");
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(SQLITE_SCHEMA_DDL).unwrap();
        raw.execute_batch(
            "INSERT INTO teams (team_id, slug, display_name, created_at) VALUES ('t1', 'old', 'Old', '');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        path
    }

    fn assert_whole_copy_of_version_1(path: &Path) {
        let copy = beside(path, &format!(".pre-v{CURRENT_SQLITE_SCHEMA_VERSION}.bak"));
        assert!(!unfinished_copy(&copy).exists());
        let copy = Connection::open(&copy).unwrap();
        let ok: String = copy
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        let teams: i64 = copy
            .query_row("SELECT COUNT(*) FROM teams", [], |r| r.get(0))
            .unwrap();
        assert_eq!((ok.as_str(), teams), ("ok", 1));
        assert_eq!(sqlite_version(&copy).unwrap(), 1);
    }

    #[test]
    fn the_index_on_the_parent_covers_team_and_developer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");
        drop(SqliteStore::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_index_info('idx_sessions_parent') ORDER BY seqno")
            .unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(columns, ["parent_session_uid", "team_id", "actor_handle"]);
    }

    #[test]
    fn a_backup_copy_that_was_cut_off_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_of_version_1(dir.path());
        let copy = beside(&path, &format!(".pre-v{CURRENT_SQLITE_SCHEMA_VERSION}.bak"));
        let half = unfinished_copy(&copy);
        std::fs::write(&half, "half a copy").unwrap();
        std::fs::write(beside(&half, "-journal"), "half a journal").unwrap();
        let store = SqliteStore::open(&path).unwrap();
        assert_whole_copy_of_version_1(&path);
        assert!(!beside(&half, "-journal").exists());
        let guard = store.conn.lock().unwrap();
        assert_eq!(
            sqlite_version(&guard).unwrap(),
            CURRENT_SQLITE_SCHEMA_VERSION
        );
    }

    #[test]
    fn programs_that_open_an_old_archive_at_once_share_one_whole_copy() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let path = archive_of_version_1(dir.path());
            let start = std::sync::Barrier::new(6);
            std::thread::scope(|s| {
                for _ in 0..6 {
                    s.spawn(|| {
                        start.wait();
                        SqliteStore::open(&path).unwrap();
                    });
                }
            });
            assert_whole_copy_of_version_1(&path);
        }
    }

    #[test]
    fn an_upgrade_needs_room_for_the_copy_and_says_how_much() {
        let path = Path::new("/data/archive.db");
        assert!(check_room(2_500_000_000, 2_800_000_000, path).is_ok());
        let err = check_room(2_500_000_000, 2_600_000_000, path)
            .unwrap_err()
            .to_string();
        for part in ["/data/archive.db", "2.8 GB needed", "2.6 GB free"] {
            assert!(err.contains(part), "{err}");
        }
        assert_eq!(size_text(500), "less than 1 MB");
        assert_eq!(size_text(31_400_000), "31 MB");
    }

    #[tokio::test]
    async fn compact_upgrades_legacy_dict0_rows_and_preserves_verbatim_reads() {
        let store = SqliteStore::open_in_memory().unwrap();
        let team = store
            .ensure_team("core", "Core", Visibility::Team)
            .await
            .unwrap();
        let phc =
            hash_password_sync("super-secure-pass-3".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("dev", &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let ctx = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: "dev".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let minted = mint_scoped_token(TokenScope::Ingest);
        store
            .insert_token(
                crate::NewTokenParams {
                    token_id: &minted.token_id,
                    token_hash: &minted.token_hash,
                    token_prefix: &minted.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "dev",
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &ctx,
            )
            .await
            .unwrap();

        let raw_payload = r#"{"type":"assistant","uuid":"u-1","timestamp":"2026-12-21T10:00:00Z","sessionId":"ses-c","message":{"id":"msg_1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"tool_use","id":"toolu_1","name":"Edit","input":{"file_path":"src/lib.rs"}}],"usage":{"input_tokens":1200,"output_tokens":240,"cache_read_input_tokens":48000}}}"#;
        let batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_c".into(),
            host_label: "ubuntu".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "0.1.0".into(),
                ruleset_sha256: "c".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions: vec![SessionUpsert {
                session_uid: "ses_c".into(),
                harness: HarnessKind::ClaudeCode,
                external_session_id: "ext-c".into(),
                parent_session_uid: None,
                parent_link: None,
                parent_call_id: None,
                title: None,
                repo_slug: None,
                git_branch: None,
                cwd_hash: None,
                primary_model: Some("claude-opus-4-6".into()),
                visibility: Some(Visibility::Team),
                title_from_tool: false,
                started_at: Utc::now(),
            }],
            events: vec![EventRecord {
                event_uid: "evt_c1".into(),
                session_uid: "ses_c".into(),
                seq_num: 1,
                parent_event_uid: None,
                event_kind: EventKind::AssistantMsg,
                role: Some("assistant".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: Utc::now(),
                text_body: "edited lib.rs".into(),
                tool_call: None,
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: raw_payload.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            }],
        };
        store
            .ingest_batch(&minted.token_hash, "bat_c1", &batch)
            .await
            .unwrap();

        // why: downgrade row to legacy dict_id=0 plain zstd to verify backwards-compat read and compact upgrade
        let plain = tapekeep_schema::zstd_compress(raw_payload.as_bytes(), 5).unwrap();
        store
            .run_blocking(move |conn| {
                conn.execute(
                    "UPDATE events SET raw_zstd = ?1, zstd_dict_id = 0 WHERE event_uid = 'evt_c1'",
                    params![plain],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let before_detail = store
            .get_session_detail(&ctx, "ses_c", true, 50, 0)
            .await
            .unwrap();
        assert_eq!(
            before_detail.events[0].raw_verbatim_json.as_deref(),
            Some(raw_payload)
        );

        let rep = store.compact().await.unwrap();
        assert_eq!(rep.rows_scanned, 1);
        assert_eq!(rep.rows_recompressed, 1);
        assert!(rep.raw_bytes_after < rep.raw_bytes_before);

        let after_detail = store
            .get_session_detail(&ctx, "ses_c", true, 50, 0)
            .await
            .unwrap();
        assert_eq!(
            after_detail.events[0].raw_verbatim_json.as_deref(),
            Some(raw_payload)
        );
    }

    #[test]
    fn a_new_archive_is_made_in_a_few_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let _open = SqliteStore::open(&path).unwrap();
        let log = std::fs::read(dir.path().join("archive.db-wal")).unwrap();
        let number = |at: usize| u32::from_be_bytes(log[at..at + 4].try_into().unwrap());
        let frame = 24 + number(8) as usize;
        // why: in SQLite's write-ahead log only the last page of a commit carries the size of the database
        let commits = (32..log.len())
            .step_by(frame)
            .filter(|at| number(at + 4) != 0)
            .count();
        assert!((1..=3).contains(&commits), "{commits} commits");
    }
}
