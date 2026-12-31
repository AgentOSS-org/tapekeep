use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deadpool_postgres::{Config as PgPoolConfig, ManagerConfig, Pool, RecyclingMethod, Runtime};
use tapekeep_auth::{OperatorRole, TokenScope, validate_handle};
use tapekeep_schema::observability::SqlQueryResponse;
use tapekeep_schema::{
    BatchEnvelope, EventRecord, IngestAck, SessionLink, SessionUpsert, ToolCallRecord, Visibility,
    ZSTD_DICT_V1_ID, derive_tool_call_uid, new_ulid, sha256_bytes, zstd_compress_adaptive,
};
use tokio_postgres::NoTls;
use tokio_postgres::types::Type;

use crate::copies::{
    EventCopy, ToolState, count_markers, hides_cut_secret, merge, only_raw_differs,
};
use crate::db::{Db, PgDb, Work};
use crate::observability::{
    Backend, Observer, RAISE_SECRET_SEVERITY_SQL, TABLES_DDL, add_measures,
};
use crate::signals::{after_upload, seed_built_ins};
use crate::sql_guard::CheckedQuery;
use crate::sql_run::run_on_postgres;
use crate::{
    ArchiveStats, ArchiveStore, AuditEntry, CallerContext, CompactReport, CountRow, DisabledUser,
    EnabledUser, FAILED_STATUSES_SQL, FailureAggregate, Family, FamilySql, MAX_EVENTS_PER_PAGE,
    MAX_SESSIONS_PER_PAGE, NewAuditEntry, NewCopy, OperatorRecord, Owner, PageStart,
    RESULT_EVENT_SQL, SameCall, SessionCounts, SessionDetail, SessionFilter, SessionName,
    SessionSummary, SpanNumbers, StorageDiagnostics, StoreError, StoredEvent, TeamRecord,
    TokenSummary, UsageRecord, below_a_chat_sql, below_sql, call_id,
    chat_with_failed_sub_agent_sql, count_increments, event_copy, is_result_event,
    markers_in_stored_raw, name_results_sql, parent_joined, repair_tool_counts_sql, search_words,
    tool_counts_sql, tool_status, unknown_start, usage_increase, usage_values,
};

pub const CURRENT_PG_SCHEMA_VERSION: i64 = 12;

const MIGRATION_LOCK: i64 = 0x7461_7065_6b65_6570;

pub const POSTGRES_MIGRATION_TABLE_DDL: &str = "
CREATE TABLE IF NOT EXISTS tapekeep_schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_at  TEXT NOT NULL,
    description TEXT NOT NULL
);
";

pub const POSTGRES_V2_MIGRATION_DDL: &str = "
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS title TEXT NOT NULL DEFAULT '';
ALTER TABLE teams ADD COLUMN IF NOT EXISTS workspace_id TEXT NOT NULL DEFAULT 'default';
ALTER TABLE operators ADD COLUMN IF NOT EXISTS workspace_id TEXT NOT NULL DEFAULT 'default';
ALTER TABLE tokens ADD COLUMN IF NOT EXISTS workspace_id TEXT NOT NULL DEFAULT 'default';
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS workspace_id TEXT NOT NULL DEFAULT 'default';
ALTER TABLE audit_log ADD COLUMN IF NOT EXISTS workspace_id TEXT NOT NULL DEFAULT 'default';
";

pub const POSTGRES_V3_MIGRATION_DDL: &str = "
CREATE INDEX IF NOT EXISTS idx_pg_tool_calls_event ON tool_calls(event_uid);
CREATE INDEX IF NOT EXISTS idx_pg_files_session ON files_touched(session_uid);
";

// why: the default parser keeps `src/main.rs` as one word, and PostgreSQL refuses a tsvector over 1 MB
pub const POSTGRES_V4_MIGRATION_DDL: &str = r##"
ALTER TABLE events DROP COLUMN IF EXISTS text_tsv;
ALTER TABLE events ADD COLUMN text_tsv TSVECTOR GENERATED ALWAYS AS (
    to_tsvector('simple', translate(left(text_body, 250000),
        '!"#$%&''()*+,-./:;<=>?@[\]^_`{|}~', repeat(' ', 32)))
) STORED;
CREATE INDEX IF NOT EXISTS idx_pg_events_tsv ON events USING GIN (text_tsv);
CREATE INDEX IF NOT EXISTS idx_pg_sessions_newest ON sessions(started_at DESC, session_uid DESC);
"##;

pub const POSTGRES_V5_MIGRATION_DDL: &str = "
CREATE INDEX IF NOT EXISTS idx_pg_tool_calls_call ON tool_calls(session_uid, call_id);
";

pub const POSTGRES_V6_MIGRATION_DDL: &str = "
CREATE INDEX IF NOT EXISTS idx_pg_usage_event ON usage_tokens(event_uid);
";

pub const POSTGRES_V7_MIGRATION_DDL: &str = "
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS parent_link TEXT;
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS parent_call_id TEXT;
ALTER TABLE tool_calls ADD COLUMN IF NOT EXISTS started_session_uid TEXT;
";

pub const POSTGRES_V8_MIGRATION_DDL: &str = "
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS seen_from TEXT;
";

pub const POSTGRES_V9_MIGRATION_DDL: &str = "
ALTER TABLE ingest_batches ADD COLUMN IF NOT EXISTS content_sha256 BYTEA;
";

pub const POSTGRES_V10_MIGRATION_DDL: &str = "
ALTER TABLE events ADD COLUMN IF NOT EXISTS duration_ms BIGINT;
ALTER TABLE events ADD COLUMN IF NOT EXISTS ttft_ms BIGINT;
ALTER TABLE events ADD COLUMN IF NOT EXISTS cost_usd DOUBLE PRECISION;
ALTER TABLE events ADD COLUMN IF NOT EXISTS span_kind TEXT;
";

pub const POSTGRES_V11_MIGRATION_DDL: &str = "
ALTER TABLE events ADD COLUMN IF NOT EXISTS cost_estimated BOOLEAN NOT NULL DEFAULT FALSE;
DROP VIEW IF EXISTS tk_sql_traces;
DROP VIEW IF EXISTS tk_sql_spans;
";

pub const POSTGRES_MIGRATIONS: &[(i32, &str, &str)] = &[
    (1, "initial tapekeep archive schema", POSTGRES_SCHEMA_DDL),
    (
        2,
        "session title and workspace_id columns",
        POSTGRES_V2_MIGRATION_DDL,
    ),
    (
        3,
        "indexes for reading one session's tool calls and files",
        POSTGRES_V3_MIGRATION_DDL,
    ),
    (
        4,
        "search index that splits file names and paths into words",
        POSTGRES_V4_MIGRATION_DDL,
    ),
    (
        5,
        "count each tool call once, under its own name",
        POSTGRES_V5_MIGRATION_DDL,
    ),
    (
        6,
        "index for finding the token count of one event",
        POSTGRES_V6_MIGRATION_DDL,
    ),
    (
        7,
        "how a session belongs to its parent, and which call started it",
        POSTGRES_V7_MIGRATION_DDL,
    ),
    (
        8,
        "which installations have written to a session",
        POSTGRES_V8_MIGRATION_DDL,
    ),
    (
        9,
        "what each upload held, to tell a repeat from other content",
        POSTGRES_V9_MIGRATION_DDL,
    ),
    (
        10,
        "span timings and costs, scores, signals, datasets, eval runs and the views for SQL",
        POSTGRES_V10_MIGRATION_DDL,
    ),
    (
        11,
        "which costs are estimates, and when each collector was last heard",
        POSTGRES_V11_MIGRATION_DDL,
    ),
    (
        12,
        "signal rules that agents propose, and a hidden secret counts as high",
        RAISE_SECRET_SEVERITY_SQL,
    ),
];

pub const POSTGRES_SCHEMA_DDL: &str = "
CREATE TABLE IF NOT EXISTS teams (
    team_id        TEXT PRIMARY KEY,
    slug           TEXT NOT NULL UNIQUE,
    display_name   TEXT NOT NULL,
    default_vis    TEXT NOT NULL DEFAULT 'team' CHECK (default_vis IN ('private','team')),
    retention_days BIGINT,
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
    session_hash   BYTEA PRIMARY KEY,
    operator_id    TEXT NOT NULL REFERENCES operators(operator_id),
    created_at     TEXT NOT NULL,
    expires_at     TEXT NOT NULL,
    revoked_at     TEXT,
    ip_prefix      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
    token_id           TEXT PRIMARY KEY,
    token_hash         BYTEA NOT NULL UNIQUE,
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
    title                   TEXT NOT NULL DEFAULT '',
    repo_slug               TEXT,
    git_branch              TEXT,
    cwd_hash                TEXT,
    primary_model           TEXT,
    started_at              TEXT NOT NULL,
    ended_at                TEXT NOT NULL,
    event_count             BIGINT NOT NULL DEFAULT 0,
    tool_call_count         BIGINT NOT NULL DEFAULT 0,
    error_count             BIGINT NOT NULL DEFAULT 0,
    input_tokens            BIGINT NOT NULL DEFAULT 0,
    output_tokens           BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens       BIGINT NOT NULL DEFAULT 0,
    cache_write_tokens      BIGINT NOT NULL DEFAULT 0,
    reasoning_tokens        BIGINT NOT NULL DEFAULT 0,
    redactor_version        TEXT NOT NULL,
    ruleset_sha256          TEXT NOT NULL,
    first_ingested_at       TEXT NOT NULL,
    last_ingested_at        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pg_sessions_team_started ON sessions(team_id, started_at DESC, session_uid);
CREATE INDEX IF NOT EXISTS idx_pg_sessions_repo_started ON sessions(team_id, repo_slug, started_at DESC);

CREATE TABLE IF NOT EXISTS ingest_batches (
    batch_idempotency_key TEXT PRIMARY KEY,
    token_id              TEXT NOT NULL REFERENCES tokens(token_id),
    team_id               TEXT NOT NULL REFERENCES teams(team_id),
    actor_handle          TEXT NOT NULL,
    client_id             TEXT NOT NULL,
    redactor_version      TEXT NOT NULL,
    ruleset_sha256        TEXT NOT NULL,
    redaction_counts_json TEXT NOT NULL,
    accepted_count        BIGINT NOT NULL,
    dedup_count           BIGINT NOT NULL,
    received_at           TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    event_uid             TEXT PRIMARY KEY,
    session_uid           TEXT NOT NULL REFERENCES sessions(session_uid),
    team_id               TEXT NOT NULL,
    seq_num               BIGINT NOT NULL,
    parent_event_uid      TEXT,
    event_kind            TEXT NOT NULL,
    role                  TEXT,
    model                 TEXT,
    occurred_at           TEXT NOT NULL,
    ingested_at           TEXT NOT NULL,
    text_body             TEXT NOT NULL DEFAULT '',
    text_tsv              TSVECTOR GENERATED ALWAYS AS (to_tsvector('english', text_body)) STORED,
    raw_zstd              BYTEA NOT NULL,
    raw_sha256            BYTEA NOT NULL,
    raw_bytes_uncomp      BIGINT NOT NULL,
    zstd_dict_id          INTEGER NOT NULL DEFAULT 0,
    redaction_count       BIGINT NOT NULL DEFAULT 0,
    batch_key             TEXT NOT NULL REFERENCES ingest_batches(batch_idempotency_key)
);
CREATE INDEX IF NOT EXISTS idx_pg_events_session_seq ON events(session_uid, seq_num ASC);
CREATE INDEX IF NOT EXISTS idx_pg_events_tsv ON events USING GIN (text_tsv);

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
    duration_ms        BIGINT,
    occurred_at        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pg_tool_calls_failures ON tool_calls(team_id, status, error_fingerprint, occurred_at DESC);

CREATE TABLE IF NOT EXISTS usage_tokens (
    usage_dedup_key    TEXT PRIMARY KEY,
    session_uid        TEXT NOT NULL REFERENCES sessions(session_uid),
    event_uid          TEXT NOT NULL REFERENCES events(event_uid),
    team_id            TEXT NOT NULL,
    actor_handle       TEXT NOT NULL,
    harness            TEXT NOT NULL,
    model              TEXT NOT NULL,
    input_tokens       BIGINT NOT NULL DEFAULT 0,
    output_tokens      BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens  BIGINT NOT NULL DEFAULT 0,
    cache_write_tokens BIGINT NOT NULL DEFAULT 0,
    reasoning_tokens   BIGINT NOT NULL DEFAULT 0,
    occurred_at        TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS files_touched (
    event_uid          TEXT NOT NULL REFERENCES events(event_uid),
    session_uid        TEXT NOT NULL REFERENCES sessions(session_uid),
    team_id            TEXT NOT NULL,
    path_rel           TEXT NOT NULL,
    op                 TEXT NOT NULL,
    occurred_at        TEXT NOT NULL,
    PRIMARY KEY (event_uid, path_rel, op)
);

CREATE TABLE IF NOT EXISTS audit_log (
    audit_seq          BIGSERIAL PRIMARY KEY,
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
CREATE INDEX IF NOT EXISTS idx_pg_audit_occurred ON audit_log(occurred_at DESC, audit_seq DESC);
";

#[derive(Clone)]
pub struct PostgresStore {
    pool: Pool,
    observer: Observer,
}

impl std::fmt::Debug for PostgresStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresStore").finish_non_exhaustive()
    }
}

impl PostgresStore {
    pub async fn connect(database_url: &str) -> Result<Self, StoreError> {
        let mut cfg = PgPoolConfig::new();
        cfg.url = Some(database_url.to_string());
        cfg.manager = Some(ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        });
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1), NoTls)
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        let mut client = pool
            .get()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        apply_postgres_migrations(&mut client).await?;
        Ok(Self {
            pool,
            observer: Observer::default(),
        })
    }

    pub(crate) async fn client(&self) -> Result<deadpool_postgres::Object, StoreError> {
        self.pool
            .get()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))
    }
}

pub(crate) fn pg_err(e: impl std::error::Error) -> StoreError {
    let cause = e.source().map(|c| format!(": {c}")).unwrap_or_default();
    StoreError::Postgres(format!("{e}{cause}"))
}

#[async_trait]
impl Backend for PostgresStore {
    fn observer(&self) -> &Observer {
        &self.observer
    }

    async fn change<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn Db) -> Work<'a, T> + Send + 'static,
    {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        let done = work(&PgDb(&tx)).await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(done)
    }

    async fn look<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn Db) -> Work<'a, T> + Send + 'static,
    {
        let mut client = self.client().await?;
        let tx = client
            .build_transaction()
            .read_only(true)
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await
            .map_err(pg_err)?;
        let done = work(&PgDb(&tx)).await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(done)
    }

    async fn run_query(
        &self,
        caller: &CallerContext,
        query: CheckedQuery,
        limit: usize,
    ) -> Result<SqlQueryResponse, StoreError> {
        let mut client = self.client().await?;
        run_on_postgres(&mut client, caller, &query, limit).await
    }
}

async fn apply_postgres_migrations(
    client: &mut deadpool_postgres::Object,
) -> Result<(), StoreError> {
    // why: two servers that start together would otherwise both create the same tables and one would fail
    client
        .execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK])
        .await
        .map_err(pg_err)?;
    client
        .batch_execute(POSTGRES_MIGRATION_TABLE_DDL)
        .await
        .map_err(pg_err)?;
    let current_version: i64 = client
        .query_one(
            "SELECT COALESCE(MAX(version), 0)::BIGINT FROM tapekeep_schema_migrations",
            &[],
        )
        .await
        .map_err(pg_err)?
        .get(0);
    for &(version, description, ddl) in POSTGRES_MIGRATIONS {
        if i64::from(version) <= current_version {
            continue;
        }
        let tx = client.transaction().await.map_err(pg_err)?;
        tx.batch_execute(ddl).await.map_err(pg_err)?;
        if version == 5 {
            tx.batch_execute(&repair_tool_counts_sql())
                .await
                .map_err(pg_err)?;
        }
        if version == 7 {
            for sql in [
                crate::LINK_OF_OLD_ROWS_SQL,
                crate::PARENT_INDEX_SQL,
                crate::STARTED_INDEX_SQL,
            ] {
                tx.batch_execute(sql).await.map_err(pg_err)?;
            }
        }
        if version == 10 {
            tx.batch_execute(TABLES_DDL).await.map_err(pg_err)?;
        }
        // why: the index and the views name columns of version 11, so version 10 cannot make them
        if version == 11 {
            for sql in [
                TABLES_DDL,
                crate::DROP_OLD_SPAN_INDEX_SQL,
                crate::SPAN_INDEX_SQL,
                &crate::sql_run::postgres_views_ddl(),
            ] {
                tx.batch_execute(sql).await.map_err(pg_err)?;
            }
        }
        if version == 12 {
            tx.batch_execute(TABLES_DDL).await.map_err(pg_err)?;
        }
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO tapekeep_schema_migrations (version, applied_at, description)
             VALUES ($1, $2, $3)
             ON CONFLICT (version) DO NOTHING",
            &[&version, &now, &description],
        )
        .await
        .map_err(pg_err)?;
        tx.commit().await.map_err(pg_err)?;
    }
    let tx = client.transaction().await.map_err(pg_err)?;
    let is_false = crate::has_false_tokens_sql();
    let sql = format!("SELECT EXISTS (SELECT 1 FROM sessions WHERE {is_false})");
    if tx.query_one(&sql, &[]).await.map_err(pg_err)?.get(0) {
        tx.batch_execute(&crate::repair_false_tokens_sql())
            .await
            .map_err(pg_err)?;
    }
    seed_built_ins(&PgDb(&tx), None).await?;
    tx.commit().await.map_err(pg_err)?;
    client
        .execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK])
        .await
        .map_err(pg_err)?;
    Ok(())
}

fn readable(table: &str) -> String {
    format!(
        "({table}team_id = ANY($1)
          AND ({table}visibility = 'team' OR {table}actor_handle = $2 OR $3)
          AND ($4::TEXT[] IS NULL OR {table}repo_slug = ANY($4)))"
    )
}

async fn session_row(
    client: &deadpool_postgres::Client,
    caller: &CallerContext,
    session_uid: &str,
) -> Result<Option<SessionSummary>, StoreError> {
    let sql = crate::session_rows_sql("SELECT * FROM sessions WHERE session_uid = $5", readable);
    let found = client
        .query_opt(
            &sql,
            &[
                &caller.team_ids,
                &caller.actor_handle,
                &caller.role.can_audit_private(),
                &caller.allowed_repos,
                &session_uid,
            ],
        )
        .await
        .map_err(pg_err)?;
    Ok(found.as_ref().map(session_summary))
}

fn session_summary(r: &tokio_postgres::Row) -> SessionSummary {
    SessionSummary {
        session_uid: r.get(0),
        team_id: r.get(1),
        actor_handle: r.get(2),
        visibility: Visibility::parse_str(r.get(3)).unwrap_or(Visibility::Private),
        harness: r.get(4),
        external_session_id: r.get(5),
        parent_session_uid: r.get(6),
        parent_link: r
            .get::<_, Option<&str>>(23)
            .and_then(SessionLink::parse_str),
        parent_call_id: r.get(24),
        title: r.get(7),
        repo_slug: r.get(8),
        git_branch: r.get(9),
        primary_model: r.get(10),
        started_at: r.get(11),
        ended_at: r.get(12),
        event_count: r.get(13),
        tool_call_count: r.get(14),
        error_count: r.get(15),
        input_tokens: r.get(16),
        output_tokens: r.get(17),
        cache_read_tokens: r.get(18),
        cache_write_tokens: r.get(19),
        reasoning_tokens: r.get(20),
        redactor_version: r.get(21),
        ruleset_sha256: r.get(22),
        signals: Vec::new(),
        avg_score: None,
        duration_ms: None,
        cost_usd: None,
        cost_estimated: false,
    }
}

async fn owns_row(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    id: &str,
    owner: &Owner,
) -> Result<bool, StoreError> {
    let row = tx
        .query_one(sql, &[&id, &owner.team_id, &owner.handle])
        .await
        .map_err(pg_err)?;
    Ok(row.get(0))
}

const OWNS_SESSION: &str = "SELECT EXISTS (SELECT 1 FROM sessions
     WHERE session_uid = $1 AND team_id = $2 AND actor_handle = $3)";
const REPO_OF_SESSION: &str = "SELECT repo_slug FROM sessions WHERE session_uid = $1";
const OWNS_EVENT: &str = "SELECT EXISTS (SELECT 1 FROM events e
     JOIN sessions s ON s.session_uid = e.session_uid
     WHERE e.event_uid = $1 AND s.team_id = $2 AND s.actor_handle = $3)";
const OWNS_USAGE: &str = "SELECT EXISTS (SELECT 1 FROM usage_tokens
     WHERE usage_dedup_key = $1 AND team_id = $2 AND actor_handle = $3)";
const SESSION_TAKEN: &str = "SELECT EXISTS (SELECT 1 FROM sessions
     WHERE session_uid = $1 AND NOT (team_id = $2 AND actor_handle = $3))";

async fn note_upload(
    tx: &tokio_postgres::Transaction<'_>,
    owner: &Owner,
    client_id: &str,
) -> Result<(), StoreError> {
    let now = crate::collectors::stamp(Utc::now());
    tx.execute(
        crate::collectors::NOTE_UPLOAD_SQL,
        &[
            &owner.team_id,
            &owner.handle,
            &crate::collectors::client_or_default(client_id),
            &now,
        ],
    )
    .await
    .map_err(pg_err)?;
    Ok(())
}

// why: uploads share a lock on their token's row, so waiting for that row here could block them or deadlock
async fn note_token_use(client: &tokio_postgres::Client, token_id: &str, now: DateTime<Utc>) {
    let _ = client
        .execute(
            "UPDATE tokens SET last_used_at = $2 WHERE token_id IN (
                 SELECT token_id FROM tokens
                 WHERE token_id = $1 AND (last_used_at IS NULL OR last_used_at < $3)
                 FOR NO KEY UPDATE SKIP LOCKED)",
            &[
                &token_id,
                &now.to_rfc3339(),
                &crate::last_used_is_stale_before(now),
            ],
        )
        .await;
}

const UPLOAD_TAKES_ITS_TURN: &str =
    "SELECT pg_advisory_xact_lock_shared(hashtextextended(token_id, 0))
     FROM tokens WHERE token_hash = $1";
const REVOKE_TAKES_ITS_TURN: &str = "SELECT pg_advisory_xact_lock(k)
     FROM (SELECT DISTINCT hashtextextended(id, 0) AS k FROM unnest($1::text[]) AS id ORDER BY k) AS keys";

// why: new uploads overtake a revoke that waits for the token's row, but they queue behind it for this lock
async fn hold_back_new_uploads(
    tx: &tokio_postgres::Transaction<'_>,
    token_ids: &[String],
) -> Result<(), StoreError> {
    tx.execute(REVOKE_TAKES_ITS_TURN, &[&token_ids])
        .await
        .map_err(pg_err)?;
    Ok(())
}

// why: a token made while its person or its maker is being disabled would otherwise be seen by neither side
async fn one_change_per_name(
    tx: &tokio_postgres::Transaction<'_>,
    names: &[&str],
) -> Result<(), StoreError> {
    let keys: Vec<String> = names
        .iter()
        .map(|n| format!("name:{}", n.trim().to_ascii_lowercase()))
        .collect();
    tx.execute(REVOKE_TAKES_ITS_TURN, &[&keys])
        .await
        .map_err(pg_err)?;
    Ok(())
}

async fn maker_still_works(
    tx: &tokio_postgres::Transaction<'_>,
    maker: &CallerContext,
) -> Result<bool, StoreError> {
    if crate::runs_on_the_server_itself(maker) {
        return Ok(true);
    }
    let sql = if maker.actor_type == "token" {
        tx.execute(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))",
            &[&maker.actor_id],
        )
        .await
        .map_err(pg_err)?;
        crate::TOKEN_STILL_WORKS
    } else {
        crate::LOGIN_STILL_WORKS
    };
    let row = tx
        .query_opt(sql, &[&maker.actor_id])
        .await
        .map_err(pg_err)?;
    Ok(row.is_some_and(|r| r.get(0)))
}

async fn teams_of(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    of: &str,
) -> Result<Vec<(String, String)>, StoreError> {
    let rows = tx.query(sql, &[&of]).await.map_err(pg_err)?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

async fn is_disabled(
    tx: &tokio_postgres::Transaction<'_>,
    team_id: &str,
    handle: &str,
) -> Result<bool, StoreError> {
    let person = crate::person_id(team_id, handle);
    let row = tx
        .query_one(crate::IS_DISABLED, &[&team_id, &handle, &person])
        .await
        .map_err(pg_err)?;
    Ok(row.get(0))
}

async fn find_person(
    tx: &tokio_postgres::Transaction<'_>,
    handle: &str,
    wanted: Option<&str>,
) -> Result<(crate::Person, Option<String>), StoreError> {
    let login: Option<String> = tx
        .query_opt(
            "SELECT operator_id FROM operators WHERE handle = $1",
            &[&handle],
        )
        .await
        .map_err(pg_err)?
        .map(|r| r.get(0));
    let login_teams = match &login {
        Some(id) => Some(teams_of(tx, crate::TEAMS_OF_LOGIN, id).await?),
        None => None,
    };
    let token_teams = teams_of(tx, crate::TEAMS_WITH_TOKENS_OF, handle).await?;
    let person = crate::person_in_one_team(handle, login_teams, token_teams, wanted)?;
    let login = login.filter(|_| person.has_login);
    Ok((person, login))
}

async fn made_by(
    tx: &tokio_postgres::Transaction<'_>,
    handle: &str,
    team_ids: &[String],
    now: &str,
) -> Result<Vec<TokenSummary>, StoreError> {
    let rows = tx
        .query(crate::WORKING_TOKENS_MADE_BY, &[&handle, &now])
        .await
        .map_err(pg_err)?;
    let mut made: Vec<TokenSummary> = rows.iter().map(token_summary).collect();
    made.retain(|t| team_ids.contains(&t.team_id));
    Ok(made)
}

async fn pg_audit(
    tx: &tokio_postgres::Transaction<'_>,
    entry: &NewAuditEntry,
    now: &str,
) -> Result<i64, StoreError> {
    let row = tx
        .query_one(
            "INSERT INTO audit_log
             (occurred_at, actor_type, actor_id, actor_handle, action, target_type, target_id, outcome, detail_json)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING audit_seq",
            &[
                &now,
                &entry.actor_type,
                &entry.actor_id,
                &entry.actor_handle,
                &entry.action,
                &entry.target_type,
                &entry.target_id,
                &entry.outcome,
                &entry.detail_json,
            ],
        )
        .await
        .map_err(pg_err)?;
    Ok(row.get(0))
}

fn token_summary(r: &tokio_postgres::Row) -> TokenSummary {
    let allowed_raw: Option<String> = r.get(6);
    TokenSummary {
        token_id: r.get(0),
        token_prefix: r.get(1),
        owner_operator_id: r.get(2),
        team_id: r.get(3),
        actor_handle: r.get(4),
        scope: TokenScope::parse_str(r.get::<_, String>(5).as_str()).unwrap_or(TokenScope::Read),
        allowed_repos: allowed_raw.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: r.get(7),
        expires_at: r.get(8),
        revoked_at: r.get(9),
        last_used_at: r.get(10),
    }
}

#[async_trait]
impl ArchiveStore for PostgresStore {
    async fn ensure_team(
        &self,
        slug: &str,
        display_name: &str,
        default_vis: Visibility,
    ) -> Result<TeamRecord, StoreError> {
        let slug = slug.trim().to_ascii_lowercase();
        let mut client = self.client().await?;
        if let Some(r) = client
            .query_opt(
                "SELECT team_id, slug, display_name, default_vis, retention_days, created_at FROM teams WHERE slug = $1",
                &[&slug],
            )
            .await
            .map_err(pg_err)?
        {
            return Ok(TeamRecord {
                team_id: r.get(0),
                slug: r.get(1),
                display_name: r.get(2),
                default_vis: Visibility::parse_str(r.get::<_, String>(3).as_str())
                    .unwrap_or(Visibility::Team),
                retention_days: r.get(4),
                created_at: r.get(5),
            });
        }
        let team_id = format!("tm_{}", new_ulid());
        let now = Utc::now().to_rfc3339();
        let vis_s = default_vis.as_str();
        let tx = client.transaction().await.map_err(pg_err)?;
        tx.execute(
            "INSERT INTO teams (team_id, slug, display_name, default_vis, created_at) VALUES ($1,$2,$3,$4,$5)",
            &[&team_id, &slug, &display_name, &vis_s, &now],
        )
        .await
        .map_err(pg_err)?;
        seed_built_ins(&PgDb(&tx), Some(&team_id)).await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(TeamRecord {
            team_id,
            slug,
            display_name: display_name.to_string(),
            default_vis,
            retention_days: None,
            created_at: now,
        })
    }

    async fn list_teams(&self) -> Result<Vec<TeamRecord>, StoreError> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT team_id, slug, display_name, default_vis, retention_days, created_at FROM teams ORDER BY slug ASC",
                &[],
            )
            .await
            .map_err(pg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| TeamRecord {
                team_id: r.get(0),
                slug: r.get(1),
                display_name: r.get(2),
                default_vis: Visibility::parse_str(r.get::<_, String>(3).as_str())
                    .unwrap_or(Visibility::Team),
                retention_days: r.get(4),
                created_at: r.get(5),
            })
            .collect())
    }

    async fn create_operator(
        &self,
        handle: &str,
        password_hash: &str,
        role: OperatorRole,
        team_id: &str,
    ) -> Result<OperatorRecord, StoreError> {
        let handle = validate_handle(handle)?;
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        if tx
            .query_opt(
                "SELECT operator_id FROM operators WHERE handle = $1",
                &[&handle],
            )
            .await
            .map_err(pg_err)?
            .is_some()
        {
            return Err(StoreError::Conflict(format!(
                "operator '{handle}' already exists"
            )));
        }
        let op_id = format!("op_{}", new_ulid());
        let now = Utc::now().to_rfc3339();
        let role_s = role.as_str();
        tx.execute(
            "INSERT INTO operators (operator_id, handle, password_hash, role, created_at) VALUES ($1,$2,$3,$4,$5)",
            &[&op_id, &handle, &password_hash, &role_s, &now],
        )
        .await
        .map_err(pg_err)?;
        let team_role = if role.can_manage_box() {
            "admin"
        } else {
            "member"
        };
        tx.execute(
            "INSERT INTO operator_teams (operator_id, team_id, team_role) VALUES ($1,$2,$3)",
            &[&op_id, &team_id, &team_role],
        )
        .await
        .map_err(pg_err)?;
        pg_audit(
            &tx,
            &NewAuditEntry {
                actor_type: "system".into(),
                actor_id: "bootstrap".into(),
                actor_handle: handle.clone(),
                action: "operator.create".into(),
                target_type: Some("operator".into()),
                target_id: Some(op_id.clone()),
                outcome: "allow".into(),
                detail_json: format!(r#"{{"role":"{role_s}"}}"#),
            },
            &now,
        )
        .await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(OperatorRecord {
            operator_id: op_id,
            handle,
            password_hash: password_hash.to_string(),
            role,
            created_at: now,
            disabled_at: None,
            team_ids: vec![team_id.to_string()],
        })
    }

    async fn find_operator_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<OperatorRecord>, StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let client = self.client().await?;
        let Some(r) = client
            .query_opt(
                "SELECT operator_id, handle, password_hash, role, created_at, disabled_at FROM operators WHERE handle = $1",
                &[&handle],
            )
            .await
            .map_err(pg_err)?
        else {
            return Ok(None);
        };
        let op_id: String = r.get(0);
        let trows = client
            .query(
                "SELECT team_id FROM operator_teams WHERE operator_id = $1",
                &[&op_id],
            )
            .await
            .map_err(pg_err)?;
        Ok(Some(OperatorRecord {
            operator_id: op_id,
            handle: r.get(1),
            password_hash: r.get(2),
            role: OperatorRole::parse_str(r.get::<_, String>(3).as_str())
                .unwrap_or(OperatorRole::Member),
            created_at: r.get(4),
            disabled_at: r.get(5),
            team_ids: trows.into_iter().map(|tr| tr.get(0)).collect(),
        }))
    }

    async fn list_operators(
        &self,
        caller: Option<&CallerContext>,
    ) -> Result<Vec<OperatorRecord>, StoreError> {
        let teams = caller.map(|c| &c.team_ids);
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT operator_id, handle, password_hash, role, created_at, disabled_at
                 FROM operators o
                 WHERE $1::TEXT[] IS NULL OR EXISTS (
                     SELECT 1 FROM operator_teams ot
                     WHERE ot.operator_id = o.operator_id AND ot.team_id = ANY($1))
                 ORDER BY handle ASC",
                &[&teams],
            )
            .await
            .map_err(pg_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let op_id: String = r.get(0);
            let trows = client
                .query(
                    "SELECT team_id FROM operator_teams WHERE operator_id = $1",
                    &[&op_id],
                )
                .await
                .map_err(pg_err)?;
            out.push(OperatorRecord {
                operator_id: op_id,
                handle: r.get(1),
                password_hash: r.get(2),
                role: OperatorRole::parse_str(r.get::<_, String>(3).as_str())
                    .unwrap_or(OperatorRole::Member),
                created_at: r.get(4),
                disabled_at: r.get(5),
                team_ids: trows.into_iter().map(|tr| tr.get(0)).collect(),
            });
        }
        Ok(out)
    }

    async fn reset_operator_password(
        &self,
        handle: &str,
        new_password_hash: &str,
        actor: &CallerContext,
    ) -> Result<(), StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let now = Utc::now().to_rfc3339();
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        let row = tx
            .query_opt(
                "SELECT operator_id FROM operators WHERE handle = $1",
                &[&handle],
            )
            .await
            .map_err(pg_err)?
            .ok_or_else(|| StoreError::NotFound(format!("operator '{handle}'")))?;
        let op_id: String = row.get(0);
        tx.execute(
            "UPDATE operators SET password_hash = $2 WHERE operator_id = $1",
            &[&op_id, &new_password_hash],
        )
        .await
        .map_err(pg_err)?;
        tx.execute(
            "UPDATE operator_sessions SET revoked_at = $2 WHERE operator_id = $1 AND revoked_at IS NULL",
            &[&op_id, &now],
        )
        .await
        .map_err(pg_err)?;
        pg_audit(
            &tx,
            &NewAuditEntry {
                actor_type: actor.actor_type.clone(),
                actor_id: actor.actor_id.clone(),
                actor_handle: actor.actor_handle.clone(),
                action: "operator.reset_password".into(),
                target_type: Some("operator".into()),
                target_id: Some(op_id),
                outcome: "allow".into(),
                detail_json: format!(r#"{{"handle":"{handle}"}}"#),
            },
            &now,
        )
        .await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(())
    }

    async fn disable_operator(
        &self,
        handle: &str,
        team_id: Option<&str>,
        also_made_for_others: bool,
        actor: &CallerContext,
    ) -> Result<DisabledUser, StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        one_change_per_name(&tx, &[&handle]).await?;
        let (person, login) = find_person(&tx, &handle, team_id).await?;
        let mut to_revoke: Vec<String> = tx
            .query(
                "SELECT token_id FROM tokens
                 WHERE actor_handle = $1 AND revoked_at IS NULL AND team_id = ANY($2)",
                &[&handle, &person.team_ids],
            )
            .await
            .map_err(pg_err)?
            .iter()
            .map(|r| r.get(0))
            .collect();
        if also_made_for_others {
            let made = made_by(&tx, &handle, &person.team_ids, &Utc::now().to_rfc3339()).await?;
            to_revoke.extend(made.into_iter().map(|t| t.token_id));
        }
        hold_back_new_uploads(&tx, &to_revoke).await?;
        let now = Utc::now().to_rfc3339();
        if let Some(op_id) = &login {
            tx.execute(
                "UPDATE operators SET disabled_at = $2 WHERE operator_id = $1",
                &[op_id, &now],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "UPDATE operator_sessions SET revoked_at = $2 WHERE operator_id = $1 AND revoked_at IS NULL",
                &[op_id, &now],
            )
            .await
            .map_err(pg_err)?;
        }
        let tokens_revoked = tx
            .execute(
                "UPDATE tokens SET revoked_at = $2
                 WHERE actor_handle = $1 AND revoked_at IS NULL AND team_id = ANY($3)",
                &[&handle, &now, &person.team_ids],
            )
            .await
            .map_err(pg_err)?;
        let mut made_for_others = made_by(&tx, &handle, &person.team_ids, &now).await?;
        if also_made_for_others {
            let mut stopped = Vec::new();
            // why: a token that is stopped here may have made another one a moment ago
            while !made_for_others.is_empty() {
                let ids: Vec<String> = made_for_others.iter().map(|t| t.token_id.clone()).collect();
                hold_back_new_uploads(&tx, &ids).await?;
                for mut token in made_for_others {
                    tx.execute(
                        "UPDATE tokens SET revoked_at = $2 WHERE token_id = $1",
                        &[&token.token_id, &now],
                    )
                    .await
                    .map_err(pg_err)?;
                    token.revoked_at = Some(now.clone());
                    let entry = crate::revoked_with_maker(actor, &token, &handle);
                    pg_audit(&tx, &entry, &now).await?;
                    stopped.push(token);
                }
                made_for_others = made_by(&tx, &handle, &person.team_ids, &now).await?;
            }
            made_for_others = stopped;
        }
        let entry = crate::person_entry(
            "operator.disable",
            actor,
            &handle,
            login,
            &person.team_ids,
            Some(tokens_revoked),
        );
        pg_audit(&tx, &entry, &now).await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(DisabledUser {
            had_login: person.has_login,
            tokens_revoked,
            made_for_others,
            same_name_in: person.same_name_in,
        })
    }

    async fn enable_operator(
        &self,
        handle: &str,
        team_id: Option<&str>,
        actor: &CallerContext,
    ) -> Result<EnabledUser, StoreError> {
        let handle = handle.trim().to_ascii_lowercase();
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        one_change_per_name(&tx, &[&handle]).await?;
        let now = Utc::now().to_rfc3339();
        let (person, login) = find_person(&tx, &handle, team_id).await?;
        let was_disabled = match &login {
            Some(op_id) => {
                tx.execute(
                    "UPDATE operators SET disabled_at = NULL
                     WHERE operator_id = $1 AND disabled_at IS NOT NULL",
                    &[op_id],
                )
                .await
                .map_err(pg_err)?
                    > 0
            }
            None => match person.team_ids.first() {
                Some(team) => is_disabled(&tx, team, &handle).await?,
                None => false,
            },
        };
        if !was_disabled {
            return Err(crate::person_is_not_disabled(&handle));
        }
        let entry = crate::person_entry(
            "operator.enable",
            actor,
            &handle,
            login,
            &person.team_ids,
            None,
        );
        pg_audit(&tx, &entry, &now).await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(EnabledUser {
            has_login: person.has_login,
            team_ids: person.team_ids,
        })
    }

    async fn create_operator_session(
        &self,
        login: &OperatorRecord,
        session_hash: &[u8],
        expires_at: DateTime<Utc>,
        ip_prefix: &str,
    ) -> Result<(), StoreError> {
        let client = self.client().await?;
        let now = Utc::now().to_rfc3339();
        let exp = expires_at.to_rfc3339();
        // why: checking the password takes a moment, and the login can be disabled or changed meanwhile
        let stored = client
            .execute(
                "INSERT INTO operator_sessions (session_hash, operator_id, created_at, expires_at, ip_prefix)
                 SELECT $1, operator_id, $3, $4, $5 FROM operators
                 WHERE operator_id = $2 AND disabled_at IS NULL AND password_hash = $6
                 FOR SHARE",
                &[
                    &session_hash,
                    &login.operator_id,
                    &now,
                    &exp,
                    &ip_prefix,
                    &login.password_hash,
                ],
            )
            .await
            .map_err(pg_err)?;
        if stored == 0 {
            return Err(crate::login_changed());
        }
        Ok(())
    }

    async fn verify_operator_session(
        &self,
        session_hash: &[u8],
    ) -> Result<Option<CallerContext>, StoreError> {
        let client = self.client().await?;
        let now = Utc::now().to_rfc3339();
        let Some(r) = client
            .query_opt(
                "SELECT o.operator_id, o.handle, o.role
                 FROM operator_sessions s
                 JOIN operators o ON o.operator_id = s.operator_id
                 WHERE s.session_hash = $1 AND s.revoked_at IS NULL AND s.expires_at > $2 AND o.disabled_at IS NULL",
                &[&session_hash, &now],
            )
            .await
            .map_err(pg_err)?
        else {
            return Ok(None);
        };
        let op_id: String = r.get(0);
        let trows = client
            .query(
                "SELECT team_id FROM operator_teams WHERE operator_id = $1",
                &[&op_id],
            )
            .await
            .map_err(pg_err)?;
        Ok(Some(CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op_id,
            actor_handle: r.get(1),
            role: OperatorRole::parse_str(r.get::<_, String>(2).as_str())
                .unwrap_or(OperatorRole::Member),
            team_ids: trows.into_iter().map(|tr| tr.get(0)).collect(),
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        }))
    }

    async fn revoke_operator_session(&self, session_hash: &[u8]) -> Result<(), StoreError> {
        let client = self.client().await?;
        let now = Utc::now().to_rfc3339();
        client
            .execute(
                "UPDATE operator_sessions SET revoked_at = $2 WHERE session_hash = $1",
                &[&session_hash, &now],
            )
            .await
            .map_err(pg_err)?;
        Ok(())
    }

    async fn revoke_tokens_made_in_other_names(&self) -> Result<Vec<TokenSummary>, StoreError> {
        let now = Utc::now().to_rfc3339();
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        let found = tx
            .query(crate::TOKENS_MADE_IN_OTHER_NAMES, &[&now])
            .await
            .map_err(pg_err)?;
        let to_revoke: Vec<String> = found.iter().map(|r| r.get(0)).collect();
        hold_back_new_uploads(&tx, &to_revoke).await?;
        let mut stopped: Vec<TokenSummary> = Vec::new();
        for row in &found {
            let (mut token, maker) = (token_summary(row), row.get::<_, String>(11));
            if stopped.iter().any(|t| t.token_id == token.token_id) {
                continue;
            }
            tx.execute(
                "UPDATE tokens SET revoked_at = $2 WHERE token_id = $1",
                &[&token.token_id, &now],
            )
            .await
            .map_err(pg_err)?;
            let entry = crate::revoked_with_maker(&crate::server_start(), &token, &maker);
            pg_audit(&tx, &entry, &now).await?;
            token.revoked_at = Some(now.clone());
            stopped.push(token);
        }
        tx.commit().await.map_err(pg_err)?;
        Ok(stopped)
    }

    async fn insert_token(
        &self,
        spec: crate::NewTokenParams<'_>,
        actor: &CallerContext,
    ) -> Result<TokenSummary, StoreError> {
        let token_id = spec.token_id;
        let token_hash = spec.token_hash;
        let token_prefix = spec.token_prefix;
        let owner_operator_id = spec.owner_operator_id;
        let team_id = spec.team_id;
        let scope = spec.scope;
        let allowed_repos = spec.allowed_repos;
        let expires_at = spec.expires_at;
        let actor_handle = validate_handle(spec.actor_handle)?;
        crate::may_make_token(actor, &actor_handle, scope)?;
        let allowed_json =
            allowed_repos.map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".into()));
        let exp_s = expires_at.map(|d| d.to_rfc3339());
        let now = Utc::now().to_rfc3339();
        let scope_s = scope.as_str();
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        if actor.actor_type == "operator" {
            one_change_per_name(&tx, &[&actor_handle, &actor.actor_handle]).await?;
        } else {
            one_change_per_name(&tx, &[&actor_handle]).await?;
        }
        if !maker_still_works(&tx, actor).await? {
            return Err(crate::maker_is_disabled(actor));
        }
        if is_disabled(&tx, team_id, &actor_handle).await? {
            return Err(crate::person_is_disabled(&actor_handle));
        }
        tx.execute(
            "INSERT INTO tokens
             (token_id, token_hash, token_prefix, owner_operator_id, team_id, actor_handle,
              scope, allowed_repos_json, created_at, expires_at)
             VALUES ($1,$2,$3,
                     COALESCE((SELECT owner_operator_id FROM tokens WHERE token_id = $4), $4),$5,$6,$7,$8,$9,$10)",
            &[
                &token_id,
                &token_hash,
                &token_prefix,
                &owner_operator_id,
                &team_id,
                &actor_handle,
                &scope_s,
                &allowed_json,
                &now,
                &exp_s,
            ],
        )
        .await
        .map_err(pg_err)?;
        pg_audit(
            &tx,
            &NewAuditEntry {
                actor_type: actor.actor_type.clone(),
                actor_id: actor.actor_id.clone(),
                actor_handle: actor.actor_handle.clone(),
                action: "token.mint".into(),
                target_type: Some("token".into()),
                target_id: Some(token_id.to_string()),
                outcome: "allow".into(),
                detail_json: format!(r#"{{"scope":"{scope_s}"}}"#),
            },
            &now,
        )
        .await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(TokenSummary {
            token_id: token_id.to_string(),
            token_prefix: token_prefix.to_string(),
            owner_operator_id: owner_operator_id.to_string(),
            team_id: team_id.to_string(),
            actor_handle,
            scope,
            allowed_repos: allowed_repos.map(|s| s.to_vec()),
            created_at: now,
            expires_at: exp_s,
            revoked_at: None,
            last_used_at: None,
        })
    }

    async fn list_tokens(&self, caller: &CallerContext) -> Result<Vec<TokenSummary>, StoreError> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT token_id, token_prefix, owner_operator_id, team_id, actor_handle, scope,
                        allowed_repos_json, created_at, expires_at, revoked_at, last_used_at
                 FROM tokens WHERE team_id = ANY($1)
                 ORDER BY created_at DESC LIMIT 200",
                &[&caller.team_ids],
            )
            .await
            .map_err(pg_err)?;
        Ok(rows.iter().map(token_summary).collect())
    }

    async fn verify_bearer_token(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<CallerContext>, StoreError> {
        let client = self.client().await?;
        let checked_at = Utc::now();
        let now = checked_at.to_rfc3339();
        let Some(r) = client
            .query_opt(
                "SELECT token_id, team_id, actor_handle, scope, allowed_repos_json
                 FROM tokens
                 WHERE token_hash = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > $2)",
                &[&token_hash, &now],
            )
            .await
            .map_err(pg_err)?
        else {
            return Ok(None);
        };
        let token_id: String = r.get(0);
        note_token_use(&client, &token_id, checked_at).await;
        let scope =
            TokenScope::parse_str(r.get::<_, String>(3).as_str()).unwrap_or(TokenScope::Read);
        let allowed_raw: Option<String> = r.get(4);
        Ok(Some(CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "token".into(),
            actor_id: token_id.clone(),
            actor_handle: r.get(2),
            role: if scope == TokenScope::Admin {
                OperatorRole::Admin
            } else {
                OperatorRole::Member
            },
            team_ids: vec![r.get(1)],
            token_id: Some(token_id),
            token_scope: Some(scope),
            allowed_repos: crate::repo_limit(allowed_raw),
        }))
    }

    async fn find_stopped_token(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<crate::StoppedToken>, StoreError> {
        let client = self.client().await?;
        let now = Utc::now().to_rfc3339();
        let row = client
            .query_opt(
                "SELECT token_id, actor_handle FROM tokens
                 WHERE token_hash = $1 AND (revoked_at IS NOT NULL OR expires_at <= $2)",
                &[&token_hash, &now],
            )
            .await
            .map_err(pg_err)?;
        Ok(row.map(|r| crate::StoppedToken {
            token_id: r.get(0),
            actor_handle: r.get(1),
        }))
    }

    async fn revoke_token(&self, token_id: &str, actor: &CallerContext) -> Result<(), StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;
        let token: Option<(String, Option<String>)> = tx
            .query_opt(
                "SELECT team_id, allowed_repos_json FROM tokens WHERE token_id = $1",
                &[&token_id],
            )
            .await
            .map_err(pg_err)?
            .map(|r| (r.get(0), r.get(1)));
        let any_team = crate::runs_on_the_server_itself(actor);
        let Some((_, repos)) = token.filter(|(t, _)| any_team || actor.team_ids.contains(t)) else {
            return Err(StoreError::NotFound(format!("token '{token_id}'")));
        };
        crate::may_revoke(actor, repos)?;
        hold_back_new_uploads(&tx, &[token_id.to_string()]).await?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "UPDATE tokens SET revoked_at = $2 WHERE token_id = $1 AND revoked_at IS NULL",
            &[&token_id, &now],
        )
        .await
        .map_err(pg_err)?;
        pg_audit(
            &tx,
            &NewAuditEntry {
                actor_type: actor.actor_type.clone(),
                actor_id: actor.actor_id.clone(),
                actor_handle: actor.actor_handle.clone(),
                action: "token.revoke".into(),
                target_type: Some("token".into()),
                target_id: Some(token_id.to_string()),
                outcome: "allow".into(),
                detail_json: "{}".into(),
            },
            &now,
        )
        .await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(())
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
            compressed_raws.push((
                zst,
                dict_id,
                sha256_bytes(raw_bytes).to_vec(),
                raw_bytes.len() as i64,
            ));
        }

        let now = Utc::now().to_rfc3339();
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg_err)?;

        // why: a typed call takes one trip to the database instead of two, which pays for the extra query
        tx.execute_typed(UPLOAD_TAKES_ITS_TURN, &[(&token_hash, Type::BYTEA)])
            .await
            .map_err(pg_err)?;
        let Some(tr) = tx
            .query_typed_opt(
                "SELECT t.token_id, t.team_id, t.actor_handle, t.scope, t.allowed_repos_json,
                        t.revoked_at, t.expires_at, tm.default_vis
                 FROM tokens t JOIN teams tm ON tm.team_id = t.team_id
                 WHERE t.token_hash = $1 FOR SHARE",
                &[(&token_hash, Type::BYTEA)],
            )
            .await
            .map_err(pg_err)?
        else {
            return Err(StoreError::Unauthorized("invalid bearer token".into()));
        };

        let token_id: String = tr.get(0);
        let team_id: String = tr.get(1);
        let actor_handle: String = tr.get(2);
        let scope_s: String = tr.get(3);
        let allowed_raw: Option<String> = tr.get(4);
        let revoked_at: Option<String> = tr.get(5);
        let expires_at: Option<String> = tr.get(6);
        let team_default_vis =
            Visibility::parse_str(tr.get::<_, String>(7).as_str()).unwrap_or(Visibility::Team);

        if revoked_at.is_some() || expires_at.as_deref().is_some_and(|e| e <= now.as_str()) {
            pg_audit(
                &tx,
                &NewAuditEntry {
                    actor_type: "token".into(),
                    actor_id: token_id,
                    actor_handle,
                    action: "ingest.batch".into(),
                    target_type: Some("batch".into()),
                    target_id: Some(batch_idempotency_key.to_string()),
                    outcome: "deny_revoked".into(),
                    detail_json: r#"{"reason":"revoked_in_pg_tx"}"#.into(),
                },
                &now,
            )
            .await?;
            tx.commit().await.map_err(pg_err)?;
            return Err(StoreError::Unauthorized("token revoked or expired".into()));
        }

        let scope = TokenScope::parse_str(&scope_s).unwrap_or(TokenScope::Read);
        if scope != TokenScope::Ingest && scope != TokenScope::Admin {
            return Err(StoreError::Forbidden("token lacks ingest scope".into()));
        }

        let allowed_repos = crate::repo_limit(allowed_raw);
        if let Some(allowed) = &allowed_repos {
            for ses in &batch.sessions {
                let repo = ses.repo_slug.as_deref().unwrap_or("");
                if !allowed.iter().any(|a| a == repo) {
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
        let counts_json =
            serde_json::to_string(&batch.redaction_proof.counts).unwrap_or_else(|_| "{}".into());
        let mut stored_key = None;
        for key in owner.ids_to_try("bat", batch_idempotency_key) {
            // why: if the same upload is running elsewhere, this waits for it, and the answer below is then complete
            let added = tx
                .execute(
                    "INSERT INTO ingest_batches
             (batch_idempotency_key, token_id, team_id, actor_handle, client_id,
              redactor_version, ruleset_sha256, redaction_counts_json,
              accepted_count, dedup_count, received_at, content_sha256)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,0,0,$9,$10)
             ON CONFLICT(batch_idempotency_key) DO NOTHING",
                    &[
                        &key,
                        &token_id,
                        &team_id,
                        &actor_handle,
                        &batch.client_id,
                        &batch.redaction_proof.redactor_version,
                        &batch.redaction_proof.ruleset_sha256,
                        &counts_json,
                        &now,
                        &content_sha256,
                    ],
                )
                .await
                .map_err(pg_err)?;
            if added > 0 {
                stored_key = Some(key);
                break;
            }
            if let Some(prev) = tx
                .query_opt(
                    "SELECT accepted_count, dedup_count, content_sha256 FROM ingest_batches
                 WHERE batch_idempotency_key = $1 AND team_id = $2 AND actor_handle = $3",
                    &[&key, &team_id, &actor_handle],
                )
                .await
                .map_err(pg_err)?
            {
                let prev_acc: i64 = prev.get(0);
                let prev_dedup: i64 = prev.get(1);
                let prev_sha256: Option<&[u8]> = prev.get(2);
                crate::check_same_upload(batch_idempotency_key, prev_sha256, &content_sha256)?;
                note_upload(&tx, &owner, &batch.client_id).await?;
                tx.commit().await.map_err(pg_err)?;
                return Ok(IngestAck {
                    batch_idempotency_key: batch_idempotency_key.to_string(),
                    accepted: 0,
                    deduplicated: (prev_acc + prev_dedup).max(0).cast_unsigned(),
                    batch_replayed: true,
                });
            }
        }
        let Some(stored_key) = stored_key else {
            return Err(StoreError::Conflict(format!(
                "upload '{batch_idempotency_key}'"
            )));
        };

        let mut stored_sessions: HashMap<&str, String> = HashMap::new();
        let uploader = crate::who_uploads(&batch.client_id, allowed_repos.as_deref());
        let seen_from = format!("|{uploader}|");
        // why: events can come before their session record, which still has to say the repo
        let events_only = format!("e{uploader}");

        // why: two uploads that share sessions deadlock unless both write them in the same order, before anything else
        let mut in_order: BTreeMap<&str, (Vec<&SessionUpsert>, Option<&EventRecord>)> =
            BTreeMap::new();
        for ses in &batch.sessions {
            in_order.entry(&ses.session_uid).or_default().0.push(ses);
        }
        for ev in &batch.events {
            in_order
                .entry(&ev.session_uid)
                .or_default()
                .1
                .get_or_insert(ev);
        }
        for (raw_uid, (named, first_event)) in in_order {
            for ses in named {
                let eff_vis = ses
                    .visibility
                    .unwrap_or_else(|| {
                        if ses.repo_slug.is_some() {
                            team_default_vis
                        } else {
                            Visibility::Private
                        }
                    })
                    .as_str();
                // why: the start of this session may arrive last, and the team must not see it
                let turns_private = ses.visibility == Some(Visibility::Private);
                let started = ses.started_at.to_rfc3339();
                let h_s = ses.harness.as_str();
                let title = ses.title.as_deref().unwrap_or("");
                let parent = match &ses.parent_session_uid {
                    Some(p) if owns_row(&tx, SESSION_TAKEN, p, &owner).await? => {
                        Some(owner.private_id("ses", p))
                    }
                    other => other.clone(),
                };
                for uid in owner.ids_to_try("ses", &ses.session_uid) {
                    let written = tx.execute(
                "INSERT INTO sessions
                 (session_uid, team_id, actor_handle, visibility, harness, external_session_id,
                  parent_session_uid, title, repo_slug, git_branch, cwd_hash, primary_model,
                  started_at, ended_at, redactor_version, ruleset_sha256, first_ingested_at, last_ingested_at,
                  parent_link, parent_call_id, seen_from)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$13,$14,$15,$16,$16,
                         COALESCE($17::TEXT, $18::TEXT),$19,$22)
                 ON CONFLICT(session_uid) DO UPDATE SET
                   parent_session_uid = COALESCE(EXCLUDED.parent_session_uid, sessions.parent_session_uid),
                   parent_link = COALESCE($17::TEXT, sessions.parent_link, $18::TEXT),
                   parent_call_id = COALESCE(EXCLUDED.parent_call_id, sessions.parent_call_id),
                   title = CASE WHEN sessions.title = '' AND EXCLUDED.title <> '' THEN EXCLUDED.title ELSE sessions.title END,
                   repo_slug = COALESCE(sessions.repo_slug, EXCLUDED.repo_slug),
                   git_branch = COALESCE(EXCLUDED.git_branch, sessions.git_branch),
                   primary_model = COALESCE(EXCLUDED.primary_model, sessions.primary_model),
                   started_at = LEAST(sessions.started_at, EXCLUDED.started_at),
                   ended_at = GREATEST(sessions.ended_at, EXCLUDED.ended_at),
                   visibility = CASE WHEN $21 THEN EXCLUDED.visibility ELSE sessions.visibility END,
                   last_ingested_at = EXCLUDED.last_ingested_at
                 WHERE sessions.team_id = EXCLUDED.team_id
                   AND sessions.actor_handle = EXCLUDED.actor_handle
                   AND ($20::TEXT[] IS NULL OR sessions.repo_slug = ANY($20))",
                &[
                    &uid,
                    &team_id,
                    &actor_handle,
                    &eff_vis,
                    &h_s,
                    &ses.external_session_id,
                    &parent,
                    &title,
                    &ses.repo_slug,
                    &ses.git_branch,
                    &ses.cwd_hash,
                    &ses.primary_model,
                    &started,
                    &batch.redaction_proof.redactor_version,
                    &batch.redaction_proof.ruleset_sha256,
                    &now,
                    &ses.parent_link.map(SessionLink::as_str),
                    &crate::assumed_link(ses),
                    &ses.parent_call_id.as_deref().filter(|id| !id.is_empty()),
                    &allowed_repos,
                    &turns_private,
                    &seen_from,
                ],
            )
            .await
            .map_err(pg_err)?;
                    if written == 0 && owns_row(&tx, OWNS_SESSION, &uid, &owner).await? {
                        let row = tx
                            .query_one(REPO_OF_SESSION, &[&uid])
                            .await
                            .map_err(pg_err)?;
                        return Err(crate::outside_the_token(row.get(0)));
                    }
                    if written > 0 {
                        tx.execute(
                            crate::FIRST_TIME_FROM_HERE,
                            &[&uploader, &ses.repo_slug, &eff_vis, &uid],
                        )
                        .await
                        .map_err(pg_err)?;
                        if uid != ses.session_uid {
                            // why: sub-agents that arrived first still name the id that somebody else now has
                            tx.execute(
                                "UPDATE sessions SET parent_session_uid = $1
                                 WHERE parent_session_uid = $2 AND team_id = $3 AND actor_handle = $4",
                                &[&uid, &ses.session_uid, &team_id, &actor_handle],
                            )
                            .await
                            .map_err(pg_err)?;
                        }
                        if ses.parent_call_id.is_none() {
                            let call = tx
                                .query_opt(
                                    crate::FIND_STARTING_CALL_SQL,
                                    &[&ses.session_uid, &team_id, &actor_handle],
                                )
                                .await
                                .map_err(pg_err)?;
                            if let Some(r) = call {
                                let (starter, id): (String, String) = (r.get(0), r.get(1));
                                tx.execute(
                                    crate::NAME_STARTING_CALL_SQL,
                                    &[&id, &starter, &uid, &uid, &team_id, &actor_handle],
                                )
                                .await
                                .map_err(pg_err)?;
                            }
                        }
                        if ses.title_from_tool || count_markers(title) > 0 {
                            settle_title(&tx, &uid, title, ses.title_from_tool).await?;
                        }
                        stored_sessions.insert(&ses.session_uid, uid);
                        break;
                    }
                }
            }
            if let Some(ev) = first_event
                && !stored_sessions.contains_key(raw_uid)
            {
                let occ = ev.occurred_at.to_rfc3339();
                for uid in owner.ids_to_try("ses", &ev.session_uid) {
                    tx.execute(
                        "INSERT INTO sessions
                         (session_uid, team_id, actor_handle, visibility, harness, external_session_id,
                          started_at, ended_at, redactor_version, ruleset_sha256,
                          first_ingested_at, last_ingested_at, seen_from)
                         VALUES ($1,$2,$3,'private','generic-jsonl',$1,$4,$4,$5,$6,$7,$7,$8)
                         ON CONFLICT(session_uid) DO NOTHING",
                        &[
                            &uid,
                            &team_id,
                            &actor_handle,
                            &occ,
                            &batch.redaction_proof.redactor_version,
                            &batch.redaction_proof.ruleset_sha256,
                            &now,
                            &seen_from,
                        ],
                    )
                    .await
                    .map_err(pg_err)?;
                    if owns_row(&tx, OWNS_SESSION, &uid, &owner).await? {
                        tx.execute(
                            "SELECT 1 FROM sessions WHERE session_uid = $1 FOR UPDATE",
                            &[&uid],
                        )
                        .await
                        .map_err(pg_err)?;
                        tx.execute(
                            crate::FIRST_TIME_FROM_HERE,
                            &[&events_only, &None::<String>, &"private", &uid],
                        )
                        .await
                        .map_err(pg_err)?;
                        stored_sessions.insert(&ev.session_uid, uid);
                        break;
                    }
                }
            }
        }

        let mut accepted = 0u64;
        let mut deduped = 0u64;
        for (ev, (raw_zst, dict_id, raw_sha, raw_uncomp)) in
            batch.events.iter().zip(compressed_raws)
        {
            let mut occ = ev.occurred_at.to_rfc3339();
            let kind_s = ev.event_kind.as_str();
            let red_cnt = crate::hidden_in(ev);
            let Some(session_uid) = stored_sessions.get(ev.session_uid.as_str()) else {
                return Err(StoreError::Conflict(format!(
                    "session '{}'",
                    ev.session_uid
                )));
            };
            let moved = *session_uid != ev.session_uid;
            let parent_event = match &ev.parent_event_uid {
                Some(p) if moved => Some(owner.private_id("evt", p)),
                other => other.clone(),
            };

            let span = SpanNumbers::of(ev);
            let mut stored_event = None;
            for uid in owner.event_ids_to_try(&ev.event_uid, moved) {
                let ins = tx
                    .execute(
                        "INSERT INTO events
                     (event_uid, session_uid, team_id, seq_num, parent_event_uid, event_kind,
                      role, model, occurred_at, ingested_at, text_body, raw_zstd, raw_sha256,
                      raw_bytes_uncomp, zstd_dict_id, redaction_count, batch_key,
                      duration_ms, ttft_ms, cost_usd, span_kind,
                      cost_estimated)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,
                             $18,$19,$20,$21,$22)
                     ON CONFLICT(event_uid) DO NOTHING",
                        &[
                            &uid,
                            session_uid,
                            &team_id,
                            &ev.seq_num,
                            &parent_event,
                            &kind_s,
                            &ev.role,
                            &ev.model,
                            &occ,
                            &now,
                            &ev.text_body,
                            &raw_zst,
                            &raw_sha,
                            &raw_uncomp,
                            &dict_id,
                            &red_cnt,
                            &stored_key,
                            &span.duration_ms,
                            &span.ttft_ms,
                            &span.cost_usd,
                            &span.span_kind,
                            &span.cost_estimated,
                        ],
                    )
                    .await
                    .map_err(pg_err)?;
                if ins > 0 {
                    stored_event = Some((uid, true));
                    break;
                }
                if owns_row(&tx, OWNS_EVENT, &uid, &owner).await? {
                    stored_event = Some((uid, false));
                    break;
                }
            }
            let Some((event_uid, is_new)) = stored_event else {
                deduped += 1;
                continue;
            };
            let ses_harness: String = tx
                .query_opt(
                    "SELECT harness FROM sessions WHERE session_uid = $1 FOR UPDATE",
                    &[session_uid],
                )
                .await
                .map_err(pg_err)?
                .map(|r| r.get(0))
                .unwrap_or_else(|| "generic-jsonl".into());

            if let Some((started, id)) = crate::started_by(ev) {
                let mut targets = [started.clone(), owner.private_id("ses", started)];
                if let Some(allowed) = &allowed_repos {
                    // why: a token limited to a repository must not move a session of another one below its own chat
                    for uid in &mut targets {
                        let row = tx
                            .query_opt(REPO_OF_SESSION, &[uid])
                            .await
                            .map_err(pg_err)?;
                        let repo: Option<String> = row.and_then(|r| r.get(0));
                        if !repo.is_some_and(|r| allowed.contains(&r)) {
                            uid.clear();
                        }
                    }
                }
                let [named, twin] = &targets;
                tx.execute(
                    crate::NAME_STARTING_CALL_SQL,
                    &[&id, session_uid, named, twin, &team_id, &actor_handle],
                )
                .await
                .map_err(pg_err)?;
                if !is_new {
                    tx.execute(crate::NAME_STARTED_LATER_SQL, &[started, &event_uid])
                        .await
                        .map_err(pg_err)?;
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
                let Some(first_seen) = take_newer_copy(&tx, session_uid, &event_uid, &new).await?
                else {
                    continue;
                };
                occ = first_seen;
                usage_key = usage_key_of_event(&tx, &event_uid).await?;
                if !span.is_empty() {
                    tx.execute(
                        crate::RAISE_SPAN_SQL,
                        &[
                            &event_uid,
                            &span.duration_ms,
                            &span.ttft_ms,
                            &span.cost_usd,
                            &span.span_kind,
                            &span.cost_estimated,
                        ],
                    )
                    .await
                    .map_err(pg_err)?;
                }
            }

            let (mut tc_inc, mut err_inc) = (0i64, 0i64);
            if let Some(tc) = ev.tool_call.as_ref().filter(|_| is_new) {
                let same = match call_id(tc) {
                    Some(id) => Some(earlier_rows_of_call(&tx, session_uid, id).await?),
                    None => None,
                };
                (tc_inc, err_inc) = count_increments(ev, tc, same.as_ref());
                let mut tool_name = tc.tool_name.clone();
                if let Some(same) = same.filter(|s| s.rows > 0) {
                    if is_result_event(ev) {
                        tool_name = same.call_name.unwrap_or(tool_name);
                    } else {
                        tx.execute(
                            &name_results_sql("$1", "$2", "$3"),
                            &[
                                session_uid,
                                &tc.call_id,
                                &same.name_for_results(&tc.tool_name),
                            ],
                        )
                        .await
                        .map_err(pg_err)?;
                    }
                }
                let tc_uid = derive_tool_call_uid(
                    &event_uid,
                    tc.call_id.as_deref().unwrap_or(""),
                    &tc.tool_name,
                );
                let st_s = tc.status.as_str();
                tx.execute(
                    "INSERT INTO tool_calls
                     (tool_call_uid, event_uid, session_uid, team_id, harness, tool_name, call_id,
                      status, exit_code, error_fingerprint, error_summary, duration_ms, occurred_at,
                      started_session_uid)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
                     ON CONFLICT(tool_call_uid) DO NOTHING",
                    &[
                        &tc_uid,
                        &event_uid,
                        session_uid,
                        &team_id,
                        &ses_harness,
                        &tool_name,
                        &tc.call_id,
                        &st_s,
                        &tc.exit_code,
                        &tc.error_fingerprint,
                        &tc.error_summary,
                        &tc.duration_ms,
                        &occ,
                        &tc.started_session_uid,
                    ],
                )
                .await
                .map_err(pg_err)?;
            }

            let mut added = [0i64; 5];
            if let Some(u) = &ev.usage {
                let values = usage_values(u);
                let model_s = ev.model.as_deref().unwrap_or("unknown");
                let keys = usage_key
                    .map_or_else(|| owner.ids_to_try("use", &u.dedup_key), |key| vec![key]);
                for key in keys {
                    let u_ins = tx
                        .execute(
                            "INSERT INTO usage_tokens
                         (usage_dedup_key, session_uid, event_uid, team_id, actor_handle, harness,
                          model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                          reasoning_tokens, occurred_at)
                         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
                         ON CONFLICT(usage_dedup_key) DO NOTHING",
                            &[
                                &key,
                                session_uid,
                                &event_uid,
                                &team_id,
                                &actor_handle,
                                &ses_harness,
                                &model_s,
                                &values[0],
                                &values[1],
                                &values[2],
                                &values[3],
                                &values[4],
                                &occ,
                            ],
                        )
                        .await
                        .map_err(pg_err)?;
                    let total = if u_ins > 0 {
                        added = values;
                        values
                    } else if owns_row(&tx, OWNS_USAGE, &key, &owner).await? {
                        let total;
                        (added, total) = raise_stored_usage(&tx, session_uid, &key, u).await?;
                        total
                    } else {
                        continue;
                    };
                    if added != [0; 5]
                        && let Some(usd) = crate::estimated_cost(&ses_harness, ev, total)
                    {
                        tx.execute(crate::RAISE_ESTIMATE_SQL, &[&key, &usd])
                            .await
                            .map_err(pg_err)?;
                    }
                    break;
                }
            }
            let [u_in, u_out, u_cr, u_cw, u_reas] = added;

            for ft in &ev.files_touched {
                let op_s = ft.op.as_str();
                tx.execute(
                    "INSERT INTO files_touched (event_uid, session_uid, team_id, path_rel, op, occurred_at)
                     VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
                    &[&event_uid, session_uid, &team_id, &ft.path_rel, &op_s, &occ],
                )
                .await
                .map_err(pg_err)?;
            }

            tx.execute(
                "UPDATE sessions SET
                   event_count = event_count + $11,
                   tool_call_count = tool_call_count + $2,
                   error_count = error_count + $3,
                   input_tokens = input_tokens + $4,
                   output_tokens = output_tokens + $5,
                   cache_read_tokens = cache_read_tokens + $6,
                   cache_write_tokens = cache_write_tokens + $7,
                   reasoning_tokens = reasoning_tokens + $8,
                   ended_at = GREATEST(ended_at, $9),
                   last_ingested_at = $10
                 WHERE session_uid = $1",
                &[
                    session_uid,
                    &tc_inc,
                    &err_inc,
                    &u_in,
                    &u_out,
                    &u_cr,
                    &u_cw,
                    &u_reas,
                    &latest_seen,
                    &now,
                    &i64::from(is_new),
                ],
            )
            .await
            .map_err(pg_err)?;
        }

        if let Some(allowed) = &allowed_repos {
            for uid in stored_sessions.values() {
                let repo: Option<String> = tx
                    .query_one(REPO_OF_SESSION, &[uid])
                    .await
                    .map_err(pg_err)?
                    .get(0);
                if !repo.as_ref().is_some_and(|r| allowed.contains(r)) {
                    return Err(crate::outside_the_token(repo.as_deref()));
                }
            }
        }

        let acc_i = accepted as i64;
        let ded_i = deduped as i64;
        tx.execute(
            "UPDATE ingest_batches SET accepted_count = $2, dedup_count = $3 WHERE batch_idempotency_key = $1",
            &[&stored_key, &acc_i, &ded_i],
        )
        .await
        .map_err(pg_err)?;
        pg_audit(
            &tx,
            &NewAuditEntry {
                actor_type: "token".into(),
                actor_id: token_id.clone(),
                actor_handle,
                action: "ingest.batch".into(),
                target_type: Some("batch".into()),
                target_id: Some(batch_idempotency_key.to_string()),
                outcome: "allow".into(),
                detail_json: crate::ingest_detail(accepted, deduped, hidden),
            },
            &now,
        )
        .await?;
        let feed = &self.observer.feed;
        let seen = after_upload(
            &PgDb(&tx),
            &owner.team_id,
            &batch,
            &stored_sessions,
            accepted > 0 && feed.is_watched(),
        )
        .await?;
        // why: uploads of one collector share this row, so it is written last and held only for a moment
        note_upload(&tx, &owner, &batch.client_id).await?;
        tx.commit().await.map_err(pg_err)?;
        feed.publish(seen);
        note_token_use(&client, &token_id, Utc::now()).await;

        Ok(IngestAck {
            batch_idempotency_key: batch_idempotency_key.to_string(),
            accepted,
            deduplicated: deduped,
            batch_replayed: false,
        })
    }

    async fn list_sessions(
        &self,
        caller: &CallerContext,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, StoreError> {
        if caller.team_ids.is_empty() {
            return Ok(vec![]);
        }
        let client = self.client().await?;
        let can_audit = caller.role.can_audit_private();
        let limit = filter.limit.clamp(1, MAX_SESSIONS_PER_PAGE) as i64;
        let offset = filter.offset as i64;
        let q = search_text(filter.query.as_deref());
        let tsquery = q.and_then(tsquery_expression);
        let since = filter.since.map(|d| d.to_rfc3339());
        let until = filter.until.map(|d| d.to_rfc3339());

        let found = found_by_search("$10", "$11");
        let kind = filter.kind.sql_condition(readable);
        let or_below = if filter.chat_fails_with_sub_agent {
            format!(
                "OR {}",
                chat_with_failed_sub_agent_sql(readable, &below_a_chat_sql(readable))
            )
        } else {
            String::new()
        };
        let under = if filter.under.is_some() {
            let below = below_sql(readable, "s.session_uid = $14");
            format!("s.session_uid <> $14 AND s.session_uid IN ({below} SELECT uid FROM below)")
        } else {
            "$14::TEXT IS NULL".into()
        };
        let forks = if filter.forks_of.is_some() {
            crate::forks_of_sql(readable, "$15")
        } else {
            "$15::TEXT IS NULL".into()
        };
        let has_signal = crate::has_signal_sql("$18");
        let page = format!(
            "SELECT s.* FROM sessions s
                 WHERE s.team_id = ANY($1)
                   AND (s.visibility = 'team' OR s.actor_handle = $2 OR $3)
                   AND ($5::TEXT IS NULL OR s.harness = $5)
                   AND ($6::TEXT IS NULL OR s.repo_slug = $6)
                   AND ($7::TEXT IS NULL OR s.actor_handle = $7)
                   AND ($8::TEXT IS NULL OR s.primary_model = $8)
                   AND ($9::BOOL IS NULL OR (s.error_count > 0 {or_below}) = $9)
                   AND {found}
                   AND ($12::TEXT IS NULL OR s.ended_at COLLATE \"C\" >= $12)
                   AND ($13::TEXT IS NULL OR s.started_at COLLATE \"C\" <= $13)
                   AND ($4::TEXT[] IS NULL OR s.repo_slug = ANY($4))
                   AND {under}
                   AND {forks}
                   AND ($18::TEXT IS NULL OR {has_signal})
                   {kind}
                 ORDER BY s.started_at DESC, s.session_uid DESC
                 LIMIT $16 OFFSET $17"
        );
        let rows = client
            .query(
                &crate::session_rows_sql(&page, readable),
                &[
                    &caller.team_ids,
                    &caller.actor_handle,
                    &can_audit,
                    &caller.allowed_repos,
                    &filter.harness,
                    &filter.repo_slug,
                    &filter.actor_handle,
                    &filter.model,
                    &filter.has_error,
                    &q,
                    &tsquery,
                    &since,
                    &until,
                    &filter.under,
                    &filter.forks_of,
                    &limit,
                    &offset,
                    &filter.signal,
                ],
            )
            .await
            .map_err(pg_err)?;
        let found: Vec<SessionSummary> = rows.iter().map(session_summary).collect();
        // why: the audit takes a connection of its own, and searches that each hold one would wait for each other
        drop(client);
        if let Some(entry) = crate::private_search_audit(caller, filter, &found) {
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
        let mut client = self.client().await?;
        let ses = session_row(&client, caller, session_uid)
            .await?
            .ok_or_else(|| crate::no_such_session(session_uid))?;

        let in_team = caller.team_ids.iter().any(|t| t == &ses.team_id);
        let repo_ok = caller.allowed_repos.as_ref().is_none_or(|limit| {
            ses.repo_slug
                .as_ref()
                .is_some_and(|repo| limit.contains(repo))
        });
        let allowed = in_team
            && repo_ok
            && (ses.visibility == Visibility::Team
                || ses.actor_handle == caller.actor_handle
                || caller.role.can_audit_private());
        if !allowed {
            return Err(crate::no_such_session(session_uid));
        }
        if ses.visibility == Visibility::Private && ses.actor_handle != caller.actor_handle {
            let tx = client.transaction().await.map_err(pg_err)?;
            pg_audit(
                &tx,
                &NewAuditEntry {
                    actor_type: caller.actor_type.clone(),
                    actor_id: caller.actor_id.clone(),
                    actor_handle: caller.actor_handle.clone(),
                    action: "session.audit_read_private".into(),
                    target_type: Some("session".into()),
                    target_id: Some(ses.session_uid.clone()),
                    outcome: "allow".into(),
                    detail_json: serde_json::json!({ "owner": ses.actor_handle }).to_string(),
                },
                &Utc::now().to_rfc3339(),
            )
            .await?;
            tx.commit().await.map_err(pg_err)?;
        }

        let limit = event_limit.clamp(1, MAX_EVENTS_PER_PAGE) as i64;
        let (offset, after) = match start {
            PageStart::Offset(n) => (i64::from(n), None),
            PageStart::After(uid) => (0, Some(uid)),
        };
        let from: (i64, String, String) = match after {
            None => (i64::MIN, String::new(), String::new()),
            Some(uid) => client
                .query_opt(
                    "SELECT seq_num, occurred_at, event_uid FROM events
                     WHERE event_uid = $1 AND session_uid = $2",
                    &[&uid, &session_uid],
                )
                .await
                .map_err(pg_err)?
                .map(|r| (r.get(0), r.get(1), r.get(2)))
                .ok_or_else(|| unknown_start(uid))?,
        };
        let erows = client
            .query(
                "SELECT e.event_uid, e.session_uid, e.seq_num, e.parent_event_uid, e.event_kind,
                        e.role, e.model, e.occurred_at, e.text_body, e.redaction_count, e.raw_zstd,
                        e.zstd_dict_id, tc.tool_name, tc.status, tc.error_summary, tc.call_id,
                        e.raw_bytes_uncomp, e.raw_sha256,
                        COALESCE(e.duration_ms, tc.duration_ms), e.ttft_ms, e.cost_usd, e.span_kind,
                        e.cost_estimated
                 FROM events e
                 LEFT JOIN tool_calls tc ON tc.event_uid = e.event_uid
                 WHERE e.session_uid = $1 AND e.seq_num >= $4
                   AND (e.seq_num, e.occurred_at, e.event_uid) > ($4, $5, $6)
                 ORDER BY e.seq_num ASC, e.occurred_at ASC, e.event_uid ASC
                 LIMIT $2 OFFSET $3",
                &[&session_uid, &limit, &offset, &from.0, &from.1, &from.2],
            )
            .await
            .map_err(pg_err)?;

        let call_ids: Vec<Option<String>> = erows.iter().map(|r| r.get(15)).collect();
        let mut events: Vec<StoredEvent> = erows
            .into_iter()
            .map(|r| {
                let raw_zst: Vec<u8> = r.get(10);
                let dict_id: i32 = r.get(11);
                let (event_uid, raw_len): (String, i64) = (r.get(0), r.get(16));
                let sha256: Vec<u8> = r.get(17);
                let mut text_body: String = r.get(8);
                let (raw_json, is_unreadable) = include_raw
                    .then(|| {
                        crate::raw_or_reason(
                            &raw_zst,
                            dict_id,
                            raw_len,
                            &sha256,
                            &event_uid,
                            &mut text_body,
                        )
                    })
                    .unzip();
                StoredEvent {
                    event_uid,
                    session_uid: r.get(1),
                    seq_num: r.get(2),
                    parent_event_uid: r.get(3),
                    event_kind: r.get(4),
                    role: r.get(5),
                    model: r.get(6),
                    occurred_at: r.get(7),
                    text_body,
                    redaction_count: r.get(9),
                    raw_verbatim_json: raw_json,
                    is_unreadable: is_unreadable == Some(true),
                    tool_name: r.get(12),
                    tool_status: r.get(13),
                    error_summary: r.get(14),
                    started_session_uid: None,
                    duration_ms: r.get(18),
                    ttft_ms: r.get(19),
                    cost_usd: r.get(20),
                    cost_estimated: r.get(22),
                    span_kind: r.get(21),
                }
            })
            .collect();
        let started = client
            .query(
                &crate::started_by_calls_sql(readable, "$5"),
                &[
                    &caller.team_ids,
                    &caller.actor_handle,
                    &caller.role.can_audit_private(),
                    &caller.allowed_repos,
                    &session_uid,
                ],
            )
            .await
            .map_err(pg_err)?
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect::<HashMap<String, String>>();
        crate::name_started_sessions(&mut events, &call_ids, &started);

        let frows = client
            .query(
                "SELECT DISTINCT path_rel, op FROM files_touched WHERE session_uid = $1 ORDER BY path_rel ASC, op ASC",
                &[&session_uid],
            )
            .await
            .map_err(pg_err)?;
        let files_touched = frows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
        drop(client);

        let mut detail = SessionDetail {
            session: ses,
            events,
            files_touched,
        };
        self.look(move |db| {
            Box::pin(async move {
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
        let client = self.client().await?;
        let can_audit = caller.role.can_audit_private();
        let limit = limit.clamp(1, 100) as i64;
        let rows = client
            .query(
                "SELECT tc.harness, tc.tool_name, COALESCE(tc.error_fingerprint, 'unknown'),
                        COALESCE(MAX(tc.error_summary), ''), COUNT(DISTINCT COALESCE(tc.session_uid || ' ' || NULLIF(tc.call_id, ''),
                                                tc.tool_call_uid)) AS failed_calls,
                        MAX(tc.occurred_at)
                 FROM tool_calls tc
                 JOIN sessions s ON s.session_uid = tc.session_uid
                 WHERE tc.status IN ('error', 'timeout', 'denied')
                   AND s.team_id = ANY($1)
                   AND (s.visibility = 'team' OR s.actor_handle = $2 OR $3)
                   AND ($4::TEXT IS NULL OR s.repo_slug = $4)
                   AND ($5::TEXT IS NULL OR tc.harness = $5)
                   AND ($7::TEXT[] IS NULL OR s.repo_slug = ANY($7))
                 GROUP BY tc.harness, tc.tool_name, tc.error_fingerprint
                 ORDER BY failed_calls DESC, MAX(tc.occurred_at) DESC
                 LIMIT $6",
                &[
                    &caller.team_ids,
                    &caller.actor_handle,
                    &can_audit,
                    &repo_slug,
                    &harness,
                    &limit,
                    &caller.allowed_repos,
                ],
            )
            .await
            .map_err(pg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| FailureAggregate {
                harness: r.get(0),
                tool_name: r.get(1),
                error_fingerprint: r.get(2),
                sample_summary: r.get(3),
                occurrences: r.get(4),
                last_seen_at: r.get(5),
            })
            .collect())
    }

    async fn archive_stats(&self, caller: &CallerContext) -> Result<ArchiveStats, StoreError> {
        let client = self.client().await?;
        let can_audit = caller.role.can_audit_private();
        let r = client
            .query_one(
                "SELECT COUNT(*), COALESCE(SUM(event_count),0)::BIGINT, COALESCE(SUM(tool_call_count),0)::BIGINT,
                        COALESCE(SUM(error_count),0)::BIGINT, COALESCE(SUM(input_tokens),0)::BIGINT,
                        COALESCE(SUM(output_tokens),0)::BIGINT, COALESCE(SUM(cache_read_tokens),0)::BIGINT
                 FROM sessions
                 WHERE team_id = ANY($1) AND (visibility = 'team' OR actor_handle = $2 OR $3)
                   AND ($4::TEXT[] IS NULL OR repo_slug = ANY($4))",
                &[&caller.team_ids, &caller.actor_handle, &can_audit, &caller.allowed_repos],
            )
            .await
            .map_err(pg_err)?;
        let rr = client
            .query_one(
                "SELECT COALESCE(SUM(OCTET_LENGTH(raw_zstd)),0)::BIGINT, COALESCE(SUM(raw_bytes_uncomp),0)::BIGINT
                 FROM events
                 WHERE session_uid IN (
                     SELECT session_uid FROM sessions
                     WHERE team_id = ANY($1) AND (visibility = 'team' OR actor_handle = $2 OR $3)
                   AND ($4::TEXT[] IS NULL OR repo_slug = ANY($4)))",
                &[&caller.team_ids, &caller.actor_handle, &can_audit, &caller.allowed_repos],
            )
            .await
            .map_err(pg_err)?;
        let hrows = client
            .query(
                "SELECT harness, COUNT(*) FROM sessions
                 WHERE team_id = ANY($1) AND (visibility = 'team' OR actor_handle = $2 OR $3)
                   AND ($4::TEXT[] IS NULL OR repo_slug = ANY($4))
                 GROUP BY harness ORDER BY COUNT(*) DESC",
                &[
                    &caller.team_ids,
                    &caller.actor_handle,
                    &can_audit,
                    &caller.allowed_repos,
                ],
            )
            .await
            .map_err(pg_err)?;
        Ok(ArchiveStats {
            session_count: r.get(0),
            event_count: r.get(1),
            tool_call_count: r.get(2),
            error_count: r.get(3),
            total_input_tokens: r.get(4),
            total_output_tokens: r.get(5),
            total_cache_read_tokens: r.get(6),
            total_raw_compressed_bytes: rr.get(0),
            total_raw_uncompressed_bytes: rr.get(1),
            by_harness: hrows.into_iter().map(|hr| (hr.get(0), hr.get(1))).collect(),
        })
    }

    async fn session_counts(
        &self,
        caller: &CallerContext,
        query: Option<&str>,
    ) -> Result<SessionCounts, StoreError> {
        let client = self.client().await?;
        let q = search_text(query);
        let tsquery = q.and_then(tsquery_expression);
        let found = found_by_search("$5", "$6");
        let parent = parent_joined(readable);
        let rows = client
            .query(
                &format!(
                    "SELECT {}, s.actor_handle, s.harness, s.repo_slug,
                            CASE WHEN s.error_count > 0 OR {} THEN TRUE ELSE FALSE END,
                            COUNT(*) FILTER (WHERE {found})
                     FROM sessions s {} WHERE {}
                     GROUP BY 1, 2, 3, 4, 5",
                    parent.below_a_chat,
                    chat_with_failed_sub_agent_sql(readable, &parent.below_a_chat),
                    parent.join,
                    readable("s."),
                ),
                &[
                    &caller.team_ids,
                    &caller.actor_handle,
                    &caller.role.can_audit_private(),
                    &caller.allowed_repos,
                    &q,
                    &tsquery,
                ],
            )
            .await
            .map_err(pg_err)?;
        Ok(SessionCounts::from_rows(rows.iter().map(|r| CountRow {
            is_sub_agent: r.get(0),
            actor: r.get(1),
            harness: r.get(2),
            repo: r.get(3),
            has_errors: r.get(4),
            sessions: r.get(5),
        })))
    }

    async fn families(
        &self,
        caller: &CallerContext,
        session_uids: &[String],
    ) -> Result<HashMap<String, Family>, StoreError> {
        let client = self.client().await?;
        let sql = FamilySql::new(readable, "s.session_uid = ANY($5)");
        let can_audit = caller.role.can_audit_private();
        let who: [&(dyn tokio_postgres::types::ToSql + Sync); 5] = [
            &caller.team_ids,
            &caller.actor_handle,
            &can_audit,
            &caller.allowed_repos,
            &session_uids,
        ];
        let mut out: HashMap<String, Family> = HashMap::new();
        for r in client.query(&sql.sub_agents, &who).await.map_err(pg_err)? {
            let family = out.entry(r.get(0)).or_default();
            (family.sub_agents, family.sub_agent_errors) = (r.get(1), r.get(2));
        }
        for r in client.query(&sql.parents, &who).await.map_err(pg_err)? {
            let start: String = r.get(0);
            let parent = SessionName {
                session_uid: r.get(1),
                title: r.get(2),
                sub_agent: r.get(3),
            };
            out.entry(start.clone())
                .or_default()
                .add_parent(&start, parent);
        }
        for r in client.query(&sql.starts, &who).await.map_err(pg_err)? {
            out.entry(r.get(0)).or_default().started_by_event = r.get(1);
        }
        Ok(out)
    }

    async fn append_audit(&self, entry: NewAuditEntry) -> Result<i64, StoreError> {
        let mut client = self.client().await?;
        let now = Utc::now().to_rfc3339();
        let tx = client.transaction().await.map_err(pg_err)?;
        let seq = pg_audit(&tx, &entry, &now).await?;
        tx.commit().await.map_err(pg_err)?;
        Ok(seq)
    }

    async fn list_audit(
        &self,
        caller: &CallerContext,
        limit: u32,
    ) -> Result<Vec<AuditEntry>, StoreError> {
        let client = self.client().await?;
        let limit = limit.clamp(1, 500) as i64;
        let rows = client
            .query(
                "SELECT audit_seq, occurred_at, actor_type, actor_id, actor_handle,
                        action, target_type, target_id, outcome, detail_json
                 FROM audit_log a
                 WHERE NOT EXISTS (SELECT 1 FROM teams WHERE team_id <> ALL($2))
                    OR EXISTS (SELECT 1 FROM tokens t
                               WHERE t.token_id IN (a.actor_id, a.target_id)
                                 AND t.team_id = ANY($2))
                    OR EXISTS (SELECT 1 FROM operator_teams ot
                               WHERE ot.operator_id IN (a.actor_id, a.target_id)
                                 AND ot.team_id = ANY($2))
                    OR (a.actor_id = 'unknown' AND EXISTS (
                        SELECT 1 FROM operators o
                        JOIN operator_teams ot ON ot.operator_id = o.operator_id
                        WHERE o.handle = a.actor_handle AND ot.team_id = ANY($2)))
                 ORDER BY audit_seq DESC LIMIT $1",
                &[&limit, &caller.team_ids],
            )
            .await
            .map_err(pg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| AuditEntry {
                audit_seq: r.get(0),
                occurred_at: r.get(1),
                actor_type: r.get(2),
                actor_id: r.get(3),
                actor_handle: r.get(4),
                action: r.get(5),
                target_type: r.get(6),
                target_id: r.get(7),
                outcome: r.get(8),
                detail_json: r.get(9),
            })
            .collect())
    }

    async fn health_check(&self) -> Result<(), StoreError> {
        let client = self.client().await?;
        client.simple_query("SELECT 1").await.map_err(pg_err)?;
        Ok(())
    }

    async fn diagnostics(&self) -> Result<StorageDiagnostics, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_one(
                "SELECT
                   (SELECT COUNT(*) FROM sessions),
                   (SELECT COUNT(*) FROM events),
                   (SELECT COUNT(*) FROM operators),
                   (SELECT COUNT(*) FROM tokens WHERE revoked_at IS NULL),
                   pg_database_size(current_database()),
                   (SELECT COALESCE(MAX(version), 0)::BIGINT FROM tapekeep_schema_migrations)",
                &[],
            )
            .await
            .map_err(pg_err)?;
        Ok(StorageDiagnostics {
            backend: "postgresql".into(),
            schema_version: row.get(5),
            journal_mode: "wal".into(),
            integrity_ok: true,
            storage_bytes: row.get::<_, i64>(4).max(0).cast_unsigned(),
            sessions_count: row.get(0),
            events_count: row.get(1),
            operators_count: row.get(2),
            active_tokens_count: row.get(3),
        })
    }

    async fn compact(&self) -> Result<CompactReport, StoreError> {
        let mut client = self.client().await?;
        let before = client
            .query_one(
                "SELECT COALESCE(SUM(OCTET_LENGTH(raw_zstd)), 0)::BIGINT,
                        pg_database_size(current_database())
                 FROM events",
                &[],
            )
            .await
            .map_err(pg_err)?;
        let raw_bytes_before = before.get::<_, i64>(0).max(0).cast_unsigned();
        let storage_bytes_before = before.get::<_, i64>(1).max(0).cast_unsigned();

        let mut rows_scanned = 0u64;
        let mut rows_recompressed = 0u64;
        let mut last_uid = String::new();
        loop {
            let batch = client
                .query(
                    "SELECT event_uid, raw_zstd, zstd_dict_id, raw_bytes_uncomp
                     FROM events
                     WHERE zstd_dict_id != $1 AND event_uid > $2
                     ORDER BY event_uid ASC
                     LIMIT 256",
                    &[&ZSTD_DICT_V1_ID, &last_uid],
                )
                .await
                .map_err(pg_err)?;
            if batch.is_empty() {
                break;
            }
            let mut updates: Vec<(String, Vec<u8>, i32)> = Vec::new();
            for row in batch {
                let uid: String = row.get(0);
                let old_zst: Vec<u8> = row.get(1);
                let old_dict: i32 = row.get(2);
                last_uid = uid.clone();
                rows_scanned += 1;
                if let Ok(raw) = crate::stored_raw(&old_zst, old_dict, row.get(3))
                    && let Ok((new_zst, new_dict)) = zstd_compress_adaptive(&raw, 7)
                    && new_zst.len() < old_zst.len()
                {
                    updates.push((uid, new_zst, new_dict));
                }
            }
            if !updates.is_empty() {
                let tx = client.transaction().await.map_err(pg_err)?;
                for (uid, new_zst, new_dict) in updates {
                    tx.execute(
                        "UPDATE events SET raw_zstd = $2, zstd_dict_id = $3 WHERE event_uid = $1",
                        &[&uid, &new_zst, &new_dict],
                    )
                    .await
                    .map_err(pg_err)?;
                    rows_recompressed += 1;
                }
                tx.commit().await.map_err(pg_err)?;
            }
        }

        let after = client
            .query_one(
                "SELECT COALESCE(SUM(OCTET_LENGTH(raw_zstd)), 0)::BIGINT,
                        pg_database_size(current_database())
                 FROM events",
                &[],
            )
            .await
            .map_err(pg_err)?;
        Ok(CompactReport {
            backend: "postgresql".into(),
            rows_scanned,
            rows_recompressed,
            raw_bytes_before,
            raw_bytes_after: after.get::<_, i64>(0).max(0).cast_unsigned(),
            storage_bytes_before,
            storage_bytes_after: after.get::<_, i64>(1).max(0).cast_unsigned(),
            target_dict_id: ZSTD_DICT_V1_ID,
        })
    }
}

async fn settle_title(
    tx: &tokio_postgres::Transaction<'_>,
    session_uid: &str,
    new: &str,
    is_from_tool: bool,
) -> Result<(), StoreError> {
    let old: String = tx
        .query_one(
            "SELECT title FROM sessions WHERE session_uid = $1",
            &[&session_uid],
        )
        .await
        .map_err(pg_err)?
        .get(0);
    if old == new || new.is_empty() {
        return Ok(());
    }
    let mut is_better = hides_cut_secret(&old, new);
    if !is_better && is_from_tool {
        let first_prompt: Option<String> = tx
            .query_opt(crate::FIRST_PROMPT_SQL, &[&session_uid])
            .await
            .map_err(pg_err)?
            .map(|r| r.get(0));
        is_better = crate::replaces_prompt(&old, new, first_prompt.as_deref());
    }
    if is_better {
        tx.execute(
            "UPDATE sessions SET title = $2 WHERE session_uid = $1",
            &[&session_uid, &new],
        )
        .await
        .map_err(pg_err)?;
    }
    Ok(())
}

async fn take_newer_copy(
    tx: &tokio_postgres::Transaction<'_>,
    session_uid: &str,
    event_uid: &str,
    new: &NewCopy<'_>,
) -> Result<Option<String>, StoreError> {
    let Some(r) = tx
        .query_opt(
            "SELECT text_body, raw_bytes_uncomp, raw_sha256, event_kind, role, model,
                    parent_event_uid, seq_num, occurred_at, redaction_count
             FROM events WHERE event_uid = $1 AND session_uid = $2 FOR UPDATE",
            &[&event_uid, &session_uid],
        )
        .await
        .map_err(pg_err)?
    else {
        return Ok(None);
    };
    let mut stored = EventCopy {
        text: r.get(0),
        raw_markers: 0,
        raw_len: r.get(1),
        raw_sha: r.get(2),
        kind: r.get(3),
        role: r.get(4),
        model: r.get(5),
        parent: r.get(6),
        seq: r.get(7),
        occurred_at: r.get(8),
        redactions: r.get(9),
    };
    if only_raw_differs(&stored, &new.copy) {
        let r = tx
            .query_one(
                "SELECT raw_zstd, zstd_dict_id FROM events WHERE event_uid = $1",
                &[&event_uid],
            )
            .await
            .map_err(pg_err)?;
        let raw_zstd: Vec<u8> = r.get(0);
        stored.raw_markers = markers_in_stored_raw(&raw_zstd, r.get(1), stored.raw_len)?;
    }
    let Some(merged) = merge(&stored, &new.copy) else {
        return Ok(None);
    };
    let copy = merged.copy;
    if merged.takes_new_content {
        tx.execute(
            "UPDATE events SET text_body = $2, raw_zstd = $3, raw_sha256 = $4,
                    raw_bytes_uncomp = $5, zstd_dict_id = $6, batch_key = $7
             WHERE event_uid = $1",
            &[
                &event_uid,
                &copy.text,
                &new.raw_zstd,
                &copy.raw_sha,
                &copy.raw_len,
                &new.zstd_dict_id,
                &new.batch_key,
            ],
        )
        .await
        .map_err(pg_err)?;
    }
    if copy != stored {
        tx.execute(
            "UPDATE events SET event_kind = $2, role = $3, model = $4, parent_event_uid = $5,
                    seq_num = $6, occurred_at = $7, redaction_count = $8
             WHERE event_uid = $1",
            &[
                &event_uid,
                &copy.kind,
                &copy.role,
                &copy.model,
                &copy.parent,
                &copy.seq,
                &copy.occurred_at,
                &copy.redactions,
            ],
        )
        .await
        .map_err(pg_err)?;
    }
    if copy.occurred_at != stored.occurred_at {
        for table in ["tool_calls", "files_touched"] {
            tx.execute(
                &format!("UPDATE {table} SET occurred_at = $2 WHERE event_uid = $1"),
                &[&event_uid, &copy.occurred_at],
            )
            .await
            .map_err(pg_err)?;
        }
    }
    let tool_changed = take_newer_tool_state(tx, session_uid, event_uid, new, &copy).await?;
    if tool_changed || copy.kind != stored.kind || copy.role != stored.role {
        for sql in tool_counts_sql("$1", "$1") {
            tx.execute(&sql, &[&session_uid]).await.map_err(pg_err)?;
        }
    }
    Ok(Some(copy.occurred_at))
}

async fn take_newer_tool_state(
    tx: &tokio_postgres::Transaction<'_>,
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
        .query_opt(
            "SELECT call_id, tool_name, status, exit_code, duration_ms, error_fingerprint,
                    error_summary
             FROM tool_calls WHERE event_uid = $1",
            &[&event_uid],
        )
        .await
        .map_err(pg_err)?
        .map(|r| ToolCallRecord {
            started_session_uid: None,
            call_id: r.get(0),
            tool_name: r.get(1),
            status: tool_status(r.get(2)),
            exit_code: r.get(3),
            duration_ms: r.get(4),
            error_fingerprint: r.get(5),
            error_summary: r.get(6),
        });
    let stored = stored.map(|tc| ToolState::new(tc, is_result));
    if stored >= Some(ToolState::new(tc.clone(), is_result)) {
        return Ok(false);
    }
    tx.execute("DELETE FROM tool_calls WHERE event_uid = $1", &[&event_uid])
        .await
        .map_err(pg_err)?;
    let call_id = tc.call_id.as_deref().unwrap_or("");
    tx.execute(
        "INSERT INTO tool_calls
         (tool_call_uid, event_uid, session_uid, team_id, harness, tool_name, call_id, status,
          exit_code, error_fingerprint, error_summary, duration_ms, occurred_at,
          started_session_uid)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
        &[
            &derive_tool_call_uid(event_uid, call_id, &tc.tool_name),
            &event_uid,
            &session_uid,
            &new.team_id,
            &new.harness,
            &tc.tool_name,
            &tc.call_id,
            &tc.status.as_str(),
            &tc.exit_code,
            &tc.error_fingerprint,
            &tc.error_summary,
            &tc.duration_ms,
            &copy.occurred_at,
            &tc.started_session_uid,
        ],
    )
    .await
    .map_err(pg_err)?;
    Ok(true)
}

async fn usage_key_of_event(
    tx: &tokio_postgres::Transaction<'_>,
    event_uid: &str,
) -> Result<Option<String>, StoreError> {
    let row = tx
        .query_one(
            "SELECT MIN(usage_dedup_key) FROM usage_tokens WHERE event_uid = $1",
            &[&event_uid],
        )
        .await
        .map_err(pg_err)?;
    Ok(row.get(0))
}

async fn earlier_rows_of_call(
    tx: &deadpool_postgres::Transaction<'_>,
    session_uid: &str,
    call_id: &str,
) -> Result<SameCall, StoreError> {
    let r = tx
        .query_one(
            &format!(
                "SELECT COUNT(*), COUNT(CASE WHEN tc.status IN {FAILED_STATUSES_SQL} THEN 1 END),
                        MIN(CASE WHEN NOT {RESULT_EVENT_SQL} THEN tc.tool_name END)
                 FROM tool_calls tc JOIN events e ON e.event_uid = tc.event_uid
                 WHERE tc.session_uid = $1 AND tc.call_id = $2"
            ),
            &[&session_uid, &call_id],
        )
        .await
        .map_err(pg_err)?;
    Ok(SameCall {
        rows: r.get(0),
        failed_rows: r.get(1),
        call_name: r.get(2),
    })
}

async fn raise_stored_usage(
    tx: &deadpool_postgres::Transaction<'_>,
    session_uid: &str,
    key: &str,
    u: &UsageRecord,
) -> Result<([i64; 5], [i64; 5]), StoreError> {
    let Some(r) = tx
        .query_opt(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    reasoning_tokens
             FROM usage_tokens WHERE usage_dedup_key = $1 AND session_uid = $2 FOR UPDATE",
            &[&key, &session_uid],
        )
        .await
        .map_err(pg_err)?
    else {
        return Ok(([0; 5], [0; 5]));
    };
    let stored: [i64; 5] = std::array::from_fn(|i| r.get(i));
    let added = usage_increase(stored, u);
    if added != [0; 5] {
        tx.execute(
            "UPDATE usage_tokens SET
               input_tokens = input_tokens + $2,
               output_tokens = output_tokens + $3,
               cache_read_tokens = cache_read_tokens + $4,
               cache_write_tokens = cache_write_tokens + $5,
               reasoning_tokens = reasoning_tokens + $6
             WHERE usage_dedup_key = $1",
            &[&key, &added[0], &added[1], &added[2], &added[3], &added[4]],
        )
        .await
        .map_err(pg_err)?;
    }
    Ok((added, std::array::from_fn(|i| stored[i] + added[i])))
}

fn search_text(query: Option<&str>) -> Option<&str> {
    query.map(str::trim).filter(|s| !s.is_empty())
}

// why: with EXISTS, PostgreSQL checks session by session for a common word and uses the search index for a rare one
fn found_by_search(text: &str, words: &str) -> String {
    format!(
        "({text}::TEXT IS NULL
          OR strpos(lower(s.title), lower({text})) > 0
          OR strpos(lower(s.repo_slug), lower({text})) > 0
          OR strpos(lower(s.harness), lower({text})) > 0
          OR strpos(lower(s.actor_handle), lower({text})) > 0
          OR EXISTS (
              SELECT 1 FROM events e
              WHERE e.session_uid = s.session_uid
                AND e.text_tsv @@ to_tsquery('simple', {words})))"
    )
}

fn tsquery_expression(query: &str) -> Option<String> {
    let words: Vec<String> = search_words(query)
        .map(|w| {
            let parts: Vec<String> = w
                .split(|c: char| !c.is_alphanumeric())
                .filter(|p| !p.is_empty())
                .map(|p| format!("'{p}'"))
                .collect();
            format!("({}:*)", parts.join(" <-> "))
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" & "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_migrations_are_monotonically_versioned_and_non_empty() {
        assert_eq!(POSTGRES_MIGRATIONS.len() as i64, CURRENT_PG_SCHEMA_VERSION);
        let mut prev = 0;
        for &(ver, desc, ddl) in POSTGRES_MIGRATIONS {
            assert_eq!(ver, prev + 1);
            assert!(!desc.trim().is_empty());
            assert!(!ddl.trim().is_empty());
            prev = ver;
        }
        assert!(POSTGRES_MIGRATION_TABLE_DDL.contains("tapekeep_schema_migrations"));
    }
}
