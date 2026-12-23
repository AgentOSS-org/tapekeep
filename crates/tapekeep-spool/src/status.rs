use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;

use crate::SpoolError;
use crate::collector::read_pause;
use crate::queue::{imported_session_ids, is_locked};

#[derive(Debug, Clone, Serialize)]
pub struct SetAside {
    pub path: String,
    pub events: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForServer {
    pub server: String,
    pub events: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct QueueStatus {
    pub logs_read: u64,
    pub old_format: bool,
    pub waiting_uploads: u64,
    pub waiting_events: u64,
    pub waiting_reason: Option<String>,
    pub next_try_ms: Option<i64>,
    pub refused_events: u64,
    pub refused: Vec<SetAside>,
    pub for_other_servers: Vec<ForServer>,
    pub shortened_events: u64,
    pub dropped_events: u64,
    pub used_bytes: u64,
    #[serde(skip)]
    pub imported_sessions: Vec<String>,
}

impl QueueStatus {
    pub fn read(state_dir: &Path, server: &str) -> Result<Self, SpoolError> {
        for _ in 0..20 {
            match Self::read_once(state_dir, server) {
                Err(SpoolError::Sqlite(e)) if is_locked(&e) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                done => return done,
            }
        }
        Self::read_once(state_dir, server)
    }

    fn read_once(state_dir: &Path, server: &str) -> Result<Self, SpoolError> {
        let db_path = state_dir.join("client.db");
        if !db_path.exists() {
            return Ok(Self::default());
        }
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let has = |table: &str| -> Result<bool, rusqlite::Error> {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = ?1)",
                params![table],
                |r| r.get(0),
            )
        };
        let mut out = Self::default();
        if has("source_checkpoints")? {
            out.logs_read = number(
                &conn,
                "SELECT COUNT(DISTINCT path) FROM source_checkpoints WHERE source_id NOT LIKE 'json-lines:%'",
            )?;
            out.imported_sessions = imported_session_ids(&conn)?;
        }
        if has("spool_queue")? {
            out.old_format = true;
            out.waiting_uploads = number(&conn, "SELECT COUNT(*) FROM spool_queue")?;
            out.waiting_events = number(
                &conn,
                "SELECT COALESCE(SUM(event_count), 0) FROM spool_queue",
            )?;
        }
        if has("uploads")? && has("notes")? {
            out.read_queue(&conn, server)?;
        }
        Ok(out)
    }

    pub fn all_archived(&self) -> bool {
        self.waiting_uploads == 0 && self.refused_events == 0 && self.for_other_servers.is_empty()
    }

    fn read_queue(&mut self, conn: &Connection, server: &str) -> Result<(), SpoolError> {
        let sum = |sql: &str| -> Result<u64, rusqlite::Error> {
            conn.query_row(sql, params![server], |r| r.get::<_, i64>(0))
                .map(i64::cast_unsigned)
        };
        self.waiting_uploads +=
            sum("SELECT COUNT(*) FROM uploads WHERE state = 'waiting' AND server IN (?1, '')")?;
        self.waiting_events += sum("SELECT COALESCE(SUM(events), 0) FROM uploads
             WHERE state = 'waiting' AND server IN (?1, '')")?;
        self.refused_events = sum("SELECT COALESCE(SUM(events), 0) FROM uploads
             WHERE state = 'refused' AND server IN (?1, '')")?;
        let mut stmt = conn.prepare(
            "SELECT server, SUM(events) FROM uploads WHERE server NOT IN (?1, '') GROUP BY server",
        )?;
        self.for_other_servers = stmt
            .query_map(params![server], |r| {
                Ok(ForServer {
                    server: r.get(0)?,
                    events: r.get::<_, i64>(1)?.cast_unsigned(),
                })
            })?
            .collect::<Result<_, _>>()?;
        self.used_bytes = number(conn, "SELECT COALESCE(SUM(bytes), 0) FROM uploads")?;
        self.shortened_events = number(
            conn,
            "SELECT COALESCE(SUM(CAST(value AS INTEGER)), 0) FROM notes WHERE name = 'shortened'",
        )?;
        self.dropped_events = number(
            conn,
            "SELECT COALESCE(SUM(CAST(value AS INTEGER)), 0) FROM notes WHERE name = 'dropped'",
        )?;
        let mut stmt = conn.prepare(
            "SELECT source_path, SUM(events), reason FROM uploads
             WHERE state = 'refused' AND server IN (?1, '')
             GROUP BY source_path, reason ORDER BY MAX(id) DESC LIMIT 20",
        )?;
        self.refused = stmt
            .query_map(params![server], |r| {
                Ok(SetAside {
                    path: r.get(0)?,
                    events: r.get::<_, i64>(1)?.cast_unsigned(),
                    reason: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                })
            })?
            .collect::<Result<_, _>>()?;
        if self.waiting_uploads > 0 {
            let problem = match read_pause(conn)? {
                Some(p) => Some((p.reason, p.until_ms)),
                None => conn
                    .query_row(
                        "SELECT reason, next_try_ms FROM uploads
                         WHERE state = 'waiting' AND reason IS NOT NULL AND server IN (?1, '')
                         ORDER BY attempts DESC LIMIT 1",
                        params![server],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?,
            };
            if let Some((reason, at)) = problem {
                self.waiting_reason = Some(reason);
                self.next_try_ms = Some(at);
            }
        }
        Ok(())
    }
}

fn number(conn: &Connection, sql: &str) -> Result<u64, rusqlite::Error> {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .map(i64::cast_unsigned)
}
