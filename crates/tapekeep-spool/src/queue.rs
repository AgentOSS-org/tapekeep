use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::SecondsFormat;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};
use tapekeep_schema::{
    BatchEnvelope, EventKind, EventRecord, HarnessKind, MAX_BATCH_BYTES, SessionUpsert, blake3_hex,
    derive_batch_idempotency_key, zstd_compress, zstd_decompress_bounded,
};

use crate::pieces::{Piece, cut};
use crate::{
    DEFAULT_MAX_SPOOL_BYTES, HARD_MAX_SPOOL_BYTES, OverflowPolicy, SourceCheckpoint, SpoolError,
};

pub(crate) const MADE_BY: &str = env!("CARGO_PKG_VERSION");

const TABLES: &str = "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA journal_size_limit = 8388608;
             CREATE TABLE IF NOT EXISTS source_checkpoints (
                 source_id       TEXT PRIMARY KEY,
                 harness         TEXT NOT NULL,
                 path            TEXT NOT NULL,
                 dev_id          INTEGER NOT NULL,
                 inode           INTEGER NOT NULL,
                 header_blake3   TEXT NOT NULL,
                 byte_offset     INTEGER NOT NULL,
                 line_num        INTEGER NOT NULL,
                 last_rowid      INTEGER NOT NULL,
                 last_updated_ts INTEGER NOT NULL,
                 snapshot_hash   TEXT NOT NULL,
                 mtime_ns        INTEGER NOT NULL,
                 size_bytes      INTEGER NOT NULL,
                 updated_at      TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS uploads (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 batch_key    TEXT NOT NULL,
                 server       TEXT NOT NULL,
                 events       INTEGER NOT NULL,
                 bytes        INTEGER NOT NULL,
                 source_path  TEXT NOT NULL,
                 made_by      TEXT NOT NULL,
                 state        TEXT NOT NULL CHECK (state IN ('waiting','refused')),
                 attempts     INTEGER NOT NULL DEFAULT 0,
                 next_try_ms  INTEGER NOT NULL DEFAULT 0,
                 reason       TEXT,
                 payload      BLOB NOT NULL,
                 UNIQUE (batch_key, server)
             );
             CREATE TABLE IF NOT EXISTS notes (
                 name  TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS import_memory (
                 session_uid TEXT NOT NULL,
                 key         TEXT NOT NULL,
                 place       INTEGER NOT NULL,
                 value       TEXT NOT NULL,
                 PRIMARY KEY (session_uid, key, place)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS imported_events (
                 event TEXT PRIMARY KEY
             ) WITHOUT ROWID;";

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: u64,
    pub when_full: OverflowPolicy,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_SPOOL_BYTES,
            when_full: OverflowPolicy::BackpressurePause,
        }
    }
}

#[derive(Debug)]
pub struct Queue {
    pub(crate) conn: Connection,
    pub(crate) state_dir: PathBuf,
    limits: Limits,
}

#[derive(Debug, Clone)]
pub struct ImportMemory {
    pub session_uid: String,
    pub key: String,
    pub place: i64,
    pub value: String,
}

impl ImportMemory {
    fn save(&self, tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
        let sql = "INSERT OR REPLACE INTO import_memory (session_uid, key, place, value)
                   VALUES (?1, ?2, ?3, ?4)";
        tx.prepare_cached(sql)?.execute(params![
            self.session_uid,
            self.key,
            self.place,
            self.value
        ])?;
        Ok(())
    }
}

impl Queue {
    pub fn open(state_dir: &Path, limits: Limits) -> Result<Self, SpoolError> {
        fs::create_dir_all(state_dir)?;
        let db_path = state_dir.join("client.db");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));
        }
        let conn = Connection::open(&db_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(Duration::from_secs(10))?;
        create_tables(&conn)?;
        Ok(Self {
            conn,
            state_dir: state_dir.to_path_buf(),
            limits: Limits {
                max_bytes: limits.max_bytes.clamp(64 * 1024, HARD_MAX_SPOOL_BYTES),
                ..limits
            },
        })
    }

    pub fn position(&self, source_id: &str) -> Result<Option<SourceCheckpoint>, SpoolError> {
        Ok(self
            .conn
            .query_row(
                "SELECT source_id, harness, path, dev_id, inode, header_blake3, byte_offset,
                        line_num, last_rowid, last_updated_ts, snapshot_hash, mtime_ns, size_bytes
                 FROM source_checkpoints WHERE source_id = ?1",
                params![source_id],
                |r| {
                    Ok(SourceCheckpoint {
                        source_id: r.get(0)?,
                        harness: r.get(1)?,
                        path: r.get(2)?,
                        dev_id: r.get::<_, i64>(3)?.cast_unsigned(),
                        inode: r.get::<_, i64>(4)?.cast_unsigned(),
                        header_blake3: r.get(5)?,
                        byte_offset: r.get::<_, i64>(6)?.cast_unsigned(),
                        line_num: r.get::<_, i64>(7)?.cast_unsigned(),
                        last_rowid: r.get(8)?,
                        last_updated_ts: r.get(9)?,
                        snapshot_hash: r.get(10)?,
                        mtime_ns: r.get(11)?,
                        size_bytes: r.get::<_, i64>(12)?.cast_unsigned(),
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn next_row_without_server(
        &self,
        after: i64,
    ) -> Result<Option<(i64, String, Vec<u8>)>, SpoolError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, source_path, payload FROM uploads
                 WHERE server = '' AND id > ?1 ORDER BY id LIMIT 1",
                params![after],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    pub fn for_each_row_without_server(
        &self,
        mut look: impl FnMut(BatchEnvelope),
    ) -> Result<(), SpoolError> {
        let mut after = 0;
        while let Some((id, _, payload)) = self.next_row_without_server(after)? {
            look(unpack(&payload)?);
            after = id;
        }
        Ok(())
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn add(
        &mut self,
        batch: BatchEnvelope,
        origin: &str,
        server: &str,
    ) -> Result<(), SpoolError> {
        self.insert(Some(batch), origin, server, None)
    }

    // why: two imports of one session at the same moment must not give two messages one number
    pub fn add_import(
        &mut self,
        mut batch: BatchEnvelope,
        memory: &[ImportMemory],
        origin: &str,
        server: &str,
    ) -> Result<usize, SpoolError> {
        let limits = self.limits;
        let tx = self.write()?;
        let mut new = 0;
        for session in &batch.sessions {
            let mut count = imported_count(&tx, &session.session_uid)?.unwrap_or(0);
            let events = batch.events.iter_mut();
            for event in events.filter(|e| e.session_uid == session.session_uid) {
                count += 1;
                event.seq_num = count;
                number_call(&tx, event)?;
                new += remember_event(&tx, server, &event.event_uid)?;
            }
            save_import(&tx, session, count)?;
        }
        for row in memory {
            row.save(&tx)?;
        }
        if !batch.events.is_empty() {
            store(&tx, limits, &pack(batch)?, origin, server)?;
        }
        tx.commit()?;
        Ok(new)
    }

    pub fn import_memory(&self, session_uid: &str, key: &str) -> Result<Vec<String>, SpoolError> {
        let rows = memory_of(&self.conn, session_uid, key)?;
        Ok(rows.into_iter().map(|(_, value)| value).collect())
    }

    pub fn has_import(&self, session_uid: &str) -> Result<bool, SpoolError> {
        Ok(imported_count(&self.conn, session_uid)?.is_some())
    }

    pub fn imported_session_ids(&self) -> Result<Vec<String>, SpoolError> {
        Ok(imported_session_ids(&self.conn)?)
    }

    pub fn resume(&mut self) -> Result<u64, SpoolError> {
        let tx = self.write()?;
        let held = tx.execute(
            "UPDATE uploads SET state = 'waiting', attempts = 0, next_try_ms = 0",
            [],
        )?;
        tx.execute("DELETE FROM notes WHERE name = 'pause'", [])?;
        tx.commit()?;
        Ok(held as u64)
    }

    pub fn move_uploads(&mut self, from: &str, to: &str) -> Result<(), SpoolError> {
        if from == to {
            return Ok(());
        }
        let tx = self.write()?;
        tx.execute(
            "UPDATE OR IGNORE uploads SET server = ?2 WHERE server = ?1",
            params![from, to],
        )?;
        tx.execute("DELETE FROM uploads WHERE server = ?1", params![from])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn write(&mut self) -> Result<Transaction<'_>, rusqlite::Error> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }

    pub(crate) fn insert(
        &mut self,
        batch: Option<BatchEnvelope>,
        origin: &str,
        server: &str,
        position: Option<&SourceCheckpoint>,
    ) -> Result<(), SpoolError> {
        let rows = batch.map_or_else(|| Ok(Vec::new()), pack)?;
        let limits = self.limits;
        let tx = self.write()?;
        store(&tx, limits, &rows, origin, server)?;
        if let Some(position) = position {
            save_position(&tx, position)?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn pack(batch: BatchEnvelope) -> Result<Vec<Row>, SpoolError> {
    if !batch.redaction_proof.checked {
        return Err(SpoolError::UnredactedBatchRefused);
    }
    cut(batch)?.iter().map(Row::pack).collect()
}

fn store(
    tx: &Transaction<'_>,
    limits: Limits,
    rows: &[Row],
    origin: &str,
    server: &str,
) -> Result<(), SpoolError> {
    let needed = rows.iter().map(|r| r.payload.len() as u64).sum();
    make_room(tx, limits, server, needed)?;
    rows.iter().try_for_each(|r| r.insert(tx, origin, server))
}

pub(crate) fn imported_session_ids(conn: &Connection) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT path FROM source_checkpoints WHERE source_id LIKE 'json-lines:%' AND path != ''",
    )?;
    let ids = stmt.query_map([], |r| r.get(0))?;
    ids.collect()
}

fn memory_of(
    conn: &Connection,
    session_uid: &str,
    key: &str,
) -> Result<Vec<(i64, String)>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(
        "SELECT place, value FROM import_memory WHERE session_uid = ?1 AND key = ?2 ORDER BY place",
    )?;
    let rows = stmt.query_map(params![session_uid, key], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

fn remember_event(
    tx: &Transaction<'_>,
    server: &str,
    event_uid: &str,
) -> Result<usize, rusqlite::Error> {
    let event = blake3_hex(format!("{server} {event_uid}").as_bytes());
    tx.prepare_cached("INSERT OR IGNORE INTO imported_events (event) VALUES (?1)")?
        .execute(params![&event[..32]])
}

// why: local models use the same call ids in every turn, and the archive tells calls apart by them
fn number_call(tx: &Transaction<'_>, event: &mut EventRecord) -> Result<(), rusqlite::Error> {
    let is_call = event.event_kind == EventKind::ToolCall;
    let Some(id) = event.tool_call.as_mut().and_then(|c| c.call_id.as_mut()) else {
        return Ok(());
    };
    let key = format!("call-id:{id}");
    let at = event
        .occurred_at
        .to_rfc3339_opts(SecondsFormat::Nanos, true);
    let calls = memory_of(tx, &event.session_uid, &key)?;
    let call = format!("{at} {}", event.event_uid);
    let place = if !is_call {
        call_of_result(tx, &event.session_uid, &event.event_uid, at, &calls)?
    } else if let Some((place, _)) = calls.iter().find(|(_, c)| c.ends_with(&event.event_uid)) {
        *place
    } else {
        let place = calls.last().map_or(0, |(place, _)| *place) + 1;
        let row = ImportMemory {
            session_uid: event.session_uid.clone(),
            key,
            place,
            value: call,
        };
        row.save(tx)?;
        place
    };
    if place > 1 {
        *id = format!("{id}#{place}");
    }
    Ok(())
}

// why: a result that is sent again with a later call must stay with the call it was first given
fn call_of_result(
    tx: &Transaction<'_>,
    session_uid: &str,
    event_uid: &str,
    mut at: String,
    calls: &[(i64, String)],
) -> Result<i64, rusqlite::Error> {
    let key = format!("result:{event_uid}");
    let before = memory_of(tx, session_uid, &key)?.pop();
    let before = before.and_then(|(_, value)| {
        let (at, place) = value.split_once(' ')?;
        Some((at.to_string(), place.parse::<i64>().ok()?))
    });
    if let Some((first, _)) = &before {
        at = at.min(first.clone());
    }
    let time = |call: &str| call.split(' ').next().unwrap_or_default().to_string();
    let earlier = calls.iter().filter(|(_, c)| time(c) <= at);
    let last = earlier.max_by_key(|(place, c)| (time(c), *place));
    let is_as_late = |place: i64| {
        last.is_some_and(|l| {
            calls
                .iter()
                .any(|c| c.0 == place && time(&c.1) == time(&l.1))
        })
    };
    let place = match before {
        Some((_, place)) if is_as_late(place) => place,
        _ => last.map_or(1, |(place, _)| *place),
    };
    let row = ImportMemory {
        session_uid: session_uid.to_string(),
        key,
        place: 1,
        value: format!("{at} {place}"),
    };
    row.save(tx)?;
    Ok(place)
}

fn imported_count(conn: &Connection, session_uid: &str) -> Result<Option<i64>, rusqlite::Error> {
    conn.query_row(
        "SELECT line_num FROM source_checkpoints WHERE source_id = ?1",
        params![format!("json-lines:{session_uid}")],
        |r| r.get(0),
    )
    .optional()
}

fn save_import(
    tx: &Transaction<'_>,
    session: &SessionUpsert,
    count: i64,
) -> Result<(), rusqlite::Error> {
    let log_name = match session.harness {
        HarnessKind::Otlp | HarnessKind::GenericJsonl => "",
        _ => session.external_session_id.as_str(),
    };
    let position = SourceCheckpoint {
        source_id: format!("json-lines:{}", session.session_uid),
        harness: session.harness.as_str().into(),
        path: log_name.into(),
        line_num: count.cast_unsigned(),
        ..SourceCheckpoint::default()
    };
    save_position(tx, &position)
}

pub(crate) fn is_locked(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::FileLockingProtocolFailed)
    )
}

// why: SQLite does not wait for another process when it switches a new database to WAL
fn create_tables(conn: &Connection) -> Result<(), rusqlite::Error> {
    for _ in 0..100 {
        match conn.execute_batch(TABLES) {
            Err(e) if is_locked(&e) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            done => return done,
        }
    }
    conn.execute_batch(TABLES)
}

pub(crate) struct Row {
    batch_key: String,
    events: usize,
    made_by: String,
    shortened: u64,
    payload: Vec<u8>,
}

impl Row {
    pub(crate) fn pack(piece: &Piece) -> Result<Self, SpoolError> {
        let batch = &piece.batch;
        batch.validate()?;
        let json = serde_json::to_vec(batch)?;
        // why: a message that grew keeps its id, and must not be taken for the upload that came before it
        let copies = batch
            .events
            .iter()
            .map(|e| {
                let content = blake3_hex(&serde_json::to_vec(e)?);
                Ok(format!("{}\0{content}", e.event_uid))
            })
            .collect::<Result<Vec<String>, SpoolError>>()?;
        let batch_key = if copies.is_empty() {
            format!("bat_{}", &blake3_hex(&json)[..32])
        } else {
            derive_batch_idempotency_key(&batch.client_id, &copies)
        };
        Ok(Self {
            batch_key,
            events: copies.len(),
            made_by: made_by(&batch.redaction_proof.ruleset_sha256),
            shortened: piece.shortened,
            payload: zstd_compress(&json, 3)?,
        })
    }

    // why: the same events may still be waiting here when a log is read again, and one copy is enough
    pub(crate) fn insert(
        &self,
        tx: &Transaction<'_>,
        origin: &str,
        server: &str,
    ) -> Result<(), SpoolError> {
        let added = tx.execute(
            "INSERT OR IGNORE INTO uploads
             (batch_key, server, events, bytes, source_path, made_by, state, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting', ?7)",
            params![
                self.batch_key,
                server,
                self.events as i64,
                self.payload.len() as i64,
                origin,
                self.made_by,
                self.payload,
            ],
        )?;
        if added > 0 {
            count(tx, "shortened", self.shortened)?;
        }
        Ok(())
    }
}

pub(crate) fn made_by(ruleset_sha256: &str) -> String {
    format!("{MADE_BY}+{ruleset_sha256}")
}

pub(crate) fn unpack(payload: &[u8]) -> Result<BatchEnvelope, SpoolError> {
    let json = zstd_decompress_bounded(payload, MAX_BATCH_BYTES, usize::MAX)?;
    Ok(serde_json::from_slice(&json)?)
}

pub(crate) fn count(tx: &Transaction<'_>, name: &str, by: u64) -> Result<(), rusqlite::Error> {
    if by > 0 {
        tx.execute(
            "INSERT INTO notes (name, value) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET value = CAST(value AS INTEGER) + excluded.value",
            params![name, by.to_string()],
        )?;
    }
    Ok(())
}

fn make_room(
    tx: &Transaction<'_>,
    limits: Limits,
    server: &str,
    needed: u64,
) -> Result<(), SpoolError> {
    let used = |tx: &Transaction<'_>| -> Result<(u64, bool), rusqlite::Error> {
        tx.query_row(
            "SELECT COALESCE(SUM(bytes), 0), COALESCE(SUM(state = 'waiting'), 0) FROM uploads WHERE server = ?1", params![server],
            |r| Ok((r.get::<_, i64>(0)?.cast_unsigned(), r.get::<_, i64>(1)? > 0)),
        )
    };
    loop {
        let (used_bytes, any_waiting) = used(tx)?;
        if needed == 0 || !any_waiting || used_bytes + needed <= limits.max_bytes {
            return Ok(());
        }
        if limits.when_full == OverflowPolicy::BackpressurePause {
            return Err(SpoolError::Full {
                used_bytes,
                cap_bytes: limits.max_bytes,
            });
        }
        let oldest: Option<(i64, i64)> = tx
            .query_row(
                "SELECT id, events FROM uploads WHERE server = ?1 ORDER BY id LIMIT 1",
                params![server],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, events)) = oldest else {
            return Ok(());
        };
        tx.execute("DELETE FROM uploads WHERE id = ?1", params![id])?;
        count(tx, "dropped", events.cast_unsigned())?;
    }
}

fn save_position(tx: &Transaction<'_>, cp: &SourceCheckpoint) -> Result<(), rusqlite::Error> {
    tx.execute(
        "INSERT OR REPLACE INTO source_checkpoints
         (source_id, harness, path, dev_id, inode, header_blake3, byte_offset, line_num,
          last_rowid, last_updated_ts, snapshot_hash, mtime_ns, size_bytes, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![
            cp.source_id,
            cp.harness,
            cp.path,
            cp.dev_id.cast_signed(),
            cp.inode.cast_signed(),
            cp.header_blake3,
            cp.byte_offset.cast_signed(),
            cp.line_num.cast_signed(),
            cp.last_rowid,
            cp.last_updated_ts,
            cp.snapshot_hash,
            cp.mtime_ns,
            cp.size_bytes.cast_signed(),
        ],
    )?;
    // why: everything before this position is saved, and an older one of a repo list would send it again
    tx.execute(
        "DELETE FROM source_checkpoints
         WHERE source_id > ?1 || '#' AND source_id < ?1 || '$' AND length(source_id) = length(?1) + 17",
        params![cp.source_id],
    )?;
    Ok(())
}
