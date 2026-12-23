use std::fs::{self, File, OpenOptions, TryLockError};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use tapekeep_schema::BatchEnvelope;

use crate::pieces::{Piece, cut, regroup};
use crate::queue::{Limits, Queue, Row, made_by, unpack};
use crate::{SourceCheckpoint, SpoolError};

const SECOND: i64 = 1000;
const HOUR: i64 = 3600 * SECOND;
const REFUSED_RETRY: i64 = 24 * HOUR;

#[derive(Debug)]
pub struct Collector {
    queue: Queue,
    _lock: File,
}

#[derive(Debug)]
pub struct Upload {
    pub batch_key: String,
    pub payload: Vec<u8>,
    pub events: u64,
    id: i64,
    attempts: i64,
}

#[derive(Debug, Clone)]
pub enum Answer {
    Accepted,
    Refused(String),
    NotAllowed(String),
    TokenRejected(String),
    NoConnection(String),
    TryLater {
        reason: String,
        after: Option<Duration>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Next,
    StopRound,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Pause {
    pub reason: String,
    pub until_ms: i64,
    pub tries: i64,
}

impl Deref for Collector {
    type Target = Queue;
    fn deref(&self) -> &Queue {
        &self.queue
    }
}

impl DerefMut for Collector {
    fn deref_mut(&mut self) -> &mut Queue {
        &mut self.queue
    }
}

impl Collector {
    pub fn open(state_dir: &Path, limits: Limits) -> Result<Option<Self>, SpoolError> {
        fs::create_dir_all(state_dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(state_dir.join("collector.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let queue = Queue::open(state_dir, limits)?;
        let mut collector = Self { queue, _lock: lock };
        crate::old_queue::adopt(&mut collector.queue)?;
        Ok(Some(collector))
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

    pub fn save(
        &mut self,
        batch: Option<BatchEnvelope>,
        origin: &str,
        server: &str,
        position: Option<&SourceCheckpoint>,
    ) -> Result<(), SpoolError> {
        self.insert(batch, origin, server, position)
    }

    // why: the BETWEEN bounds also make a row due when the clock was set back
    pub fn next_upload(&mut self, server: &str, now_ms: i64) -> Result<Option<Upload>, SpoolError> {
        self.claim_rows_without_server(server)?;
        let paused = self
            .pause()?
            .is_some_and(|p| (now_ms + 1..=now_ms + HOUR).contains(&p.until_ms));
        if paused {
            return Ok(None);
        }
        let next = self
            .conn
            .query_row(
                "SELECT id, batch_key, events, attempts, payload FROM uploads
                 WHERE next_try_ms NOT BETWEEN ?1 + 1
                   AND ?1 + CASE state WHEN 'refused' THEN ?2 ELSE ?3 END
                   AND server = ?4
                 ORDER BY id LIMIT 1",
                params![now_ms, REFUSED_RETRY, HOUR, server],
                |r| {
                    Ok(Upload {
                        id: r.get(0)?,
                        batch_key: r.get(1)?,
                        events: r.get::<_, i64>(2)?.cast_unsigned(),
                        attempts: r.get(3)?,
                        payload: r.get(4)?,
                    })
                },
            )
            .optional()?;
        if next.is_none() {
            self.give_back_space()?;
        }
        Ok(next)
    }

    // why: once a request has left, its row may never go to another server, even if the answer is lost
    fn claim_rows_without_server(&mut self, server: &str) -> Result<(), SpoolError> {
        let any: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM uploads WHERE server = '')",
            [],
            |r| r.get(0),
        )?;
        if any && !server.is_empty() {
            let tx = self.queue.write()?;
            tx.execute(
                "UPDATE OR IGNORE uploads SET server = ?1 WHERE server = ''",
                params![server],
            )?;
            tx.execute("DELETE FROM uploads WHERE server = ''", [])?;
            tx.commit()?;
        }
        Ok(())
    }

    pub fn settle(
        &mut self,
        upload: &Upload,
        answer: Answer,
        now_ms: i64,
    ) -> Result<Settled, SpoolError> {
        let pause = self.pause()?.unwrap_or_default();
        let tx = self.queue.write()?;
        let settled = match answer {
            Answer::Accepted => {
                tx.execute("DELETE FROM uploads WHERE id = ?1", params![upload.id])?;
                Settled::Next
            }
            Answer::Refused(reason) => {
                split_or_refuse(&tx, upload, &reason, now_ms)?;
                Settled::Next
            }
            Answer::NotAllowed(reason) => {
                refuse(&tx, upload, &reason, now_ms)?;
                Settled::Next
            }
            Answer::TokenRejected(reason) => {
                pause_all(&tx, reason, pause.tries, 300, now_ms)?;
                Settled::StopRound
            }
            Answer::NoConnection(reason) => {
                pause_all(&tx, reason, pause.tries, 30, now_ms)?;
                Settled::StopRound
            }
            Answer::TryLater { reason, after } => {
                let wait = after.map_or_else(
                    || backoff(upload.attempts, 300),
                    |d| (d.as_secs().min(300)).cast_signed() * SECOND,
                );
                tx.execute(
                    "UPDATE uploads SET attempts = attempts + 1, next_try_ms = ?2, reason = ?3
                     WHERE id = ?1",
                    params![upload.id, now_ms + wait, reason],
                )?;
                Settled::StopRound
            }
        };
        if settled == Settled::Next && pause.tries > 0 {
            tx.execute("DELETE FROM notes WHERE name = 'pause'", [])?;
        }
        tx.commit()?;
        Ok(settled)
    }

    pub fn renew_refused(
        &mut self,
        ruleset_sha256: &str,
        mut scrub: impl FnMut(&mut BatchEnvelope) -> bool,
    ) -> Result<(), SpoolError> {
        let current = made_by(ruleset_sha256);
        let mut seen = 0i64;
        loop {
            let row: Option<(i64, String, String, Vec<u8>)> = self
                .conn
                .query_row(
                    "SELECT id, source_path, server, payload FROM uploads
                     WHERE state = 'refused' AND made_by <> ?1 AND id > ?2 ORDER BY id LIMIT 1",
                    params![current, seen],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((id, origin, server, payload)) = row else {
                return Ok(());
            };
            seen = id;
            let mut batch = unpack(&payload)?;
            batch.redaction_proof.ruleset_sha256 = ruleset_sha256.to_string();
            if scrub(&mut batch) {
                self.replace(id, &origin, &server, batch)?;
            }
        }
    }

    fn replace(
        &mut self,
        id: i64,
        origin: &str,
        server: &str,
        batch: BatchEnvelope,
    ) -> Result<(), SpoolError> {
        let rows = cut(batch)?
            .iter()
            .map(Row::pack)
            .collect::<Result<Vec<_>, _>>()?;
        let tx = self.queue.write()?;
        tx.execute("DELETE FROM uploads WHERE id = ?1", params![id])?;
        for row in &rows {
            row.insert(&tx, origin, server)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn pause(&self) -> Result<Option<Pause>, SpoolError> {
        read_pause(&self.queue.conn)
    }

    fn give_back_space(&self) -> Result<(), SpoolError> {
        let free: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        if free > 1024 {
            self.conn.execute_batch("PRAGMA incremental_vacuum;")?;
        }
        Ok(())
    }
}

pub(crate) fn read_pause(conn: &rusqlite::Connection) -> Result<Option<Pause>, SpoolError> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM notes WHERE name = 'pause'", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn backoff(tries: i64, max_secs: i64) -> i64 {
    (1i64 << tries.clamp(0, 9)).min(max_secs) * SECOND
}

fn pause_all(
    tx: &Transaction<'_>,
    reason: String,
    tries: i64,
    max_secs: i64,
    now_ms: i64,
) -> Result<(), SpoolError> {
    let pause = Pause {
        reason,
        until_ms: now_ms + backoff(tries, max_secs),
        tries: tries + 1,
    };
    tx.execute(
        "INSERT OR REPLACE INTO notes (name, value) VALUES ('pause', ?1)",
        params![serde_json::to_string(&pause)?],
    )?;
    Ok(())
}

fn refuse(
    tx: &Transaction<'_>,
    upload: &Upload,
    reason: &str,
    now_ms: i64,
) -> Result<(), SpoolError> {
    tx.execute(
        "UPDATE uploads SET state = 'refused', attempts = attempts + 1, next_try_ms = ?2, reason = ?3
         WHERE id = ?1",
        params![upload.id, now_ms + REFUSED_RETRY, reason],
    )?;
    Ok(())
}

fn split_or_refuse(
    tx: &Transaction<'_>,
    upload: &Upload,
    reason: &str,
    now_ms: i64,
) -> Result<(), SpoolError> {
    // why: `ingest` works without the lock and may have dropped this row to make room
    let row: Option<(Vec<u8>, String, String)> = tx
        .query_row(
            "SELECT payload, source_path, server FROM uploads WHERE id = ?1",
            params![upload.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((payload, origin, server)) = row else {
        return Ok(());
    };
    let mut batch = unpack(&payload)?;
    let mut first = std::mem::take(&mut batch.events);
    if first.len() < 2 {
        return refuse(tx, upload, reason, now_ms);
    }
    let second = first.split_off(first.len() / 2);
    tx.execute("DELETE FROM uploads WHERE id = ?1", params![upload.id])?;
    for batch in regroup(batch, vec![first, second]) {
        let piece = Piece {
            batch,
            shortened: 0,
        };
        Row::pack(&piece)?.insert(tx, &origin, &server)?;
    }
    Ok(())
}
