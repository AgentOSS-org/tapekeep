use std::collections::BTreeSet;
use std::pin::pin;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, params};
use serde_json::{Value, json};
use tapekeep_schema::new_ulid;
use tapekeep_schema::observability::SqlQueryResponse;

use crate::db::{BY_BYTES, Who};
use crate::postgres::pg_err;
use crate::sql_guard::{CheckedQuery, FUNCTIONS, TABLE_FUNCTIONS, VIEWS};
use crate::{CallerContext, StoreError};

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;
const MAX_VALUE_BYTES: i32 = 1_000_000;
const MAX_COLUMNS: usize = 200;
pub(crate) const PG_VIEW_PREFIX: &str = "tk_sql_";
const PG_CALLER: &str = "NULLIF(current_setting('tapekeep.sql_caller', true), '')::JSONB";

const TABLES_OF_VIEWS: [&str; 10] = [
    "sessions",
    "events",
    "tool_calls",
    "usage_tokens",
    "scores",
    "signal_rules",
    "signal_hits",
    "datasets",
    "dataset_items",
    "eval_runs",
];

fn failed(why: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidInput(format!("the query failed: {why}"))
}

fn too_slow() -> StoreError {
    StoreError::InvalidInput(format!(
        "the query was stopped after {} seconds. Narrow it, for example with WHERE trace_uid = '...' or a LIMIT",
        TIMEOUT.as_secs()
    ))
}

// why: the user's own conditions must never run on a row before the check of who may see it, or an error in one would tell what the hidden row holds
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fence {
    Sqlite { has_statistics: bool },
    Postgres,
}

fn view_sql(view: &str, who: &Who, fence: Fence) -> String {
    let on_postgres = fence == Fence::Postgres;
    let m = who.schema;
    let decimal = |x: &str| {
        let kind = if on_postgres { "NUMERIC" } else { "REAL" };
        format!("CAST({x} AS {kind})")
    };
    let time = |x: &str| {
        if on_postgres {
            format!("{x} {BY_BYTES}")
        } else {
            x.to_string()
        }
    };
    let session = who.session("s");
    let select = match view {
        "v_traces" => {
            let longest = format!(
                "(SELECT MAX(e.duration_ms) FROM {m}events e WHERE e.session_uid = s.session_uid)"
            );
            let lasted = if on_postgres {
                // why: a year that PostgreSQL cannot read would fail the query of everybody who may see the session
                let is_date = |x: &str| format!("{x} ~ '^[1-9][0-9]{{3}}-'");
                format!(
                    "GREATEST({longest}, CASE WHEN {} AND {} THEN
                       GREATEST(0, (EXTRACT(EPOCH FROM (s.ended_at::TIMESTAMPTZ
                                                        - s.started_at::TIMESTAMPTZ)) * 1000)::BIGINT)
                     END)",
                    is_date("s.started_at"),
                    is_date("s.ended_at")
                )
            } else {
                format!(
                    "MAX(0, COALESCE({longest}, 0), CAST(ROUND(
                       (julianday(s.ended_at) - julianday(s.started_at)) * 86400000.0) AS INTEGER))"
                )
            };
            format!(
                "SELECT s.session_uid AS trace_uid, s.harness, s.actor_handle, s.repo_slug,
                        s.git_branch, s.primary_model, s.title, {started} AS started_at,
                        s.event_count, s.error_count, s.input_tokens, s.output_tokens,
                        s.cache_read_tokens,
                        CASE WHEN s.input_tokens + s.cache_read_tokens > 0
                             THEN {cached} / (s.input_tokens + s.cache_read_tokens)
                        END AS cache_hit_ratio,
                        (SELECT {cost} FROM {m}events e WHERE e.session_uid = s.session_uid)
                          AS cost_usd,
                        (SELECT {estimated} FROM {m}events e WHERE e.session_uid = s.session_uid)
                          AS cost_estimated,
                        {lasted} AS duration_ms,
                        (SELECT CAST(COALESCE(SUM(e.redaction_count), 0) AS BIGINT)
                         FROM {m}events e WHERE e.session_uid = s.session_uid) AS redaction_count
                 FROM {m}sessions s WHERE {session}",
                started = time("s.started_at"),
                cached = decimal("s.cache_read_tokens"),
                cost = decimal("SUM(e.cost_usd)"),
                estimated = if on_postgres {
                    "COALESCE(BOOL_OR(e.cost_estimated AND e.cost_usd IS NOT NULL), FALSE)"
                } else {
                    "COALESCE(MAX(e.cost_estimated AND e.cost_usd IS NOT NULL), 0)"
                },
            )
        }
        "v_spans" => {
            // why: SQLite reads the entries of a visible session through this index only, so it never even opens a hidden entry
            let from = if on_postgres {
                "FROM sessions s
                 JOIN events e ON e.session_uid = s.session_uid
                 LEFT JOIN tool_calls tc ON tc.event_uid = e.event_uid
                 LEFT JOIN usage_tokens u ON u.event_uid = e.event_uid
                 WHERE "
                    .to_string()
                    + &session
            } else {
                format!(
                    "FROM (SELECT s.session_uid FROM {m}sessions s WHERE {session}
                           LIMIT -1 OFFSET 0) s
                     CROSS JOIN {m}events e INDEXED BY idx_events_session_seq
                       ON e.session_uid = s.session_uid
                     LEFT JOIN {m}tool_calls tc INDEXED BY idx_tool_calls_event
                       ON tc.event_uid = e.event_uid
                     LEFT JOIN {m}usage_tokens u INDEXED BY idx_usage_event
                       ON u.event_uid = e.event_uid"
                )
            };
            format!(
                "SELECT e.event_uid AS span_uid, s.session_uid AS trace_uid,
                        e.parent_event_uid AS parent_span_uid, e.seq_num, e.event_kind,
                        COALESCE(e.span_kind, CASE e.event_kind
                          WHEN 'tool_call' THEN 'tool' WHEN 'tool_result' THEN 'tool'
                          WHEN 'error' THEN 'error' WHEN 'assistant_msg' THEN 'llm'
                          WHEN 'thinking' THEN 'llm' WHEN 'usage' THEN 'llm' END) AS span_kind,
                        e.role, e.model, tc.tool_name, tc.status AS tool_status,
                        {occurred} AS occurred_at,
                        COALESCE(e.duration_ms, tc.duration_ms) AS duration_ms, e.ttft_ms,
                        {cost} AS cost_usd, e.cost_estimated, u.input_tokens, u.output_tokens,
                        u.cache_read_tokens, e.redaction_count
                 {from}",
                occurred = time("e.occurred_at"),
                cost = decimal("e.cost_usd"),
            )
        }
        "v_scores" => format!(
            "SELECT c.score_uid, c.session_uid AS trace_uid, c.event_uid AS span_uid, c.name,
                    {value} AS value_num, c.label, c.source, c.comment, c.actor_handle,
                    {created} AS created_at
             FROM {m}scores c JOIN {m}sessions s ON s.session_uid = c.session_uid
             WHERE {session}",
            value = decimal("c.value_num"),
            created = time("c.created_at"),
        ),
        "v_signals" => format!(
            "SELECT r.signal_id, r.name, r.description, r.mode, r.severity, r.enabled,
                    {} AS created_at
             FROM {m}signal_rules r WHERE r.team_id {}",
            time("r.created_at"),
            who.in_teams
        ),
        "v_signal_hits" => format!(
            "SELECT h.hit_uid, h.signal_id, r.name AS signal_name, h.session_uid AS trace_uid,
                    h.event_uid AS span_uid, r.severity, h.reason, {} AS created_at
             FROM {m}signal_hits h
             JOIN {m}signal_rules r ON r.signal_id = h.signal_id
             JOIN {m}sessions s ON s.session_uid = h.session_uid
             WHERE {session}",
            time("h.created_at"),
        ),
        "v_datasets" => format!(
            "SELECT d.dataset_id, d.name, d.description, {} AS created_at
             FROM {m}datasets d WHERE {}",
            time("d.created_at"),
            who.dataset("d")
        ),
        _ => format!(
            "SELECT r.run_uid, r.dataset_id, d.name AS dataset_name, r.name, r.git_sha, r.model,
                    r.total_cases, r.passed_cases,
                    ROUND({rate} / NULLIF(r.total_cases, 0), 4) AS pass_rate, r.p95_ms,
                    {cost} AS total_cost_usd, {created} AS created_at
             FROM {m}eval_runs r JOIN {m}datasets d ON d.dataset_id = r.dataset_id
             WHERE {run}",
            rate = decimal("r.passed_cases"),
            cost = decimal("r.total_cost_usd"),
            created = time("r.created_at"),
            run = who.eval_run("r"),
        ),
    };
    match fence {
        Fence::Postgres => select,
        Fence::Sqlite {
            has_statistics: false,
        } if view == "v_spans" => select,
        Fence::Sqlite { .. } => format!("{select} LIMIT -1 OFFSET 0"),
    }
}

fn who_in_sqlite(prefix: &str) -> Who {
    let told = |column: &str| format!("(SELECT {column} FROM temp.{prefix}_who)");
    Who {
        schema: "main.",
        in_teams: format!("IN (SELECT value FROM json_each({}))", told("teams")),
        handle: told("handle"),
        can_audit: told("can_audit"),
        is_unlimited: format!("{} IS NULL", told("repos")),
        in_repos: format!("IN (SELECT value FROM json_each({}))", told("repos")),
        by_bytes: "",
        is_postgres: false,
    }
}

fn who_in_postgres() -> Who {
    let list = |key: &str| {
        format!("= ANY(ARRAY(SELECT jsonb_array_elements_text({PG_CALLER} -> '{key}')))")
    };
    let flag = |key: &str| format!("COALESCE((SELECT ({PG_CALLER} ->> '{key}')::BOOLEAN), FALSE)");
    Who {
        schema: "",
        in_teams: list("teams"),
        handle: format!("(SELECT {PG_CALLER} ->> 'handle')"),
        can_audit: flag("can_audit"),
        is_unlimited: flag("is_unlimited"),
        in_repos: list("repos"),
        by_bytes: BY_BYTES,
        is_postgres: true,
    }
}

fn pg_view(view: &str) -> String {
    view.replacen("v_", PG_VIEW_PREFIX, 1)
}

// why: `security_barrier` makes PostgreSQL check who may see a row before it runs any condition of the user on it
pub(crate) fn postgres_views_ddl() -> String {
    let who = who_in_postgres();
    VIEWS
        .iter()
        .map(|view| {
            format!(
                "CREATE OR REPLACE VIEW {} WITH (security_barrier = true) AS {};\n",
                pg_view(view),
                view_sql(view, &who, Fence::Postgres)
            )
        })
        .collect()
}

struct Answer {
    rows: Vec<Vec<Value>>,
    bytes: usize,
    limit: usize,
    is_cut: bool,
}

impl Answer {
    fn new(limit: usize) -> Self {
        Self {
            rows: Vec::new(),
            bytes: 0,
            limit,
            is_cut: false,
        }
    }

    fn takes(&mut self, row_bytes: usize) -> bool {
        self.bytes += row_bytes;
        self.is_cut = self.rows.len() >= self.limit || self.bytes > MAX_ANSWER_BYTES;
        !self.is_cut
    }

    fn response(self, columns: Vec<String>, start: Instant, backend: &str) -> SqlQueryResponse {
        SqlQueryResponse {
            columns,
            row_count: self.rows.len(),
            rows: self.rows,
            truncated: self.is_cut,
            elapsed_ms: (start.elapsed().as_secs_f64() * 100_000.0).round() / 100.0,
            backend: backend.into(),
        }
    }
}

fn sqlite_failure(e: rusqlite::Error) -> StoreError {
    match (e.sqlite_error_code(), e) {
        (Some(ErrorCode::OperationInterrupted), _) => too_slow(),
        (_, rusqlite::Error::SqlInputError { msg, .. }) => failed(msg),
        (
            Some(
                ErrorCode::Unknown
                | ErrorCode::AuthorizationForStatementDenied
                | ErrorCode::TypeMismatch
                | ErrorCode::ParameterOutOfRange
                | ErrorCode::TooBig
                | ErrorCode::ReadOnly,
            ),
            rusqlite::Error::SqliteFailure(_, Some(message)),
        ) => failed(message),
        (_, e @ rusqlite::Error::InvalidParameterCount(..)) => failed(e),
        (_, e) => StoreError::Sqlite(e),
    }
}

// why: the second guard. A name that only this query knows marks the inner views, so nothing in the user's text can pass for one
fn may_read(ctx: &AuthContext<'_>, prefix: &str, named: &BTreeSet<String>) -> bool {
    match ctx.action {
        AuthAction::Select | AuthAction::Recursive => true,
        AuthAction::Function { function_name } => {
            let name = function_name.to_ascii_lowercase();
            FUNCTIONS.contains(&name.as_str())
                || TABLE_FUNCTIONS.contains(&name.as_str())
                || ["like", "glob", "->", "->>"].contains(&name.as_str())
        }
        // why: SQLite asks this way about a table expression of the query from which only rows are counted
        AuthAction::Read {
            table_name,
            column_name: "",
        } if ctx.database_name.is_none() && named.contains(&table_name.to_lowercase()) => true,
        AuthAction::Read { table_name, .. } => {
            VIEWS.contains(&table_name)
                || table_name.starts_with(prefix)
                || matches!(table_name, "json_each" | "json_tree")
                || (ctx.accessor.is_some_and(|a| a.starts_with(prefix))
                    && TABLES_OF_VIEWS.contains(&table_name))
        }
        _ => false,
    }
}

fn set_up_views(
    conn: &Connection,
    caller: &CallerContext,
    prefix: &str,
) -> Result<(), rusqlite::Error> {
    let has_statistics = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.sqlite_master WHERE name = 'sqlite_stat1')",
        [],
        |r| r.get(0),
    )?;
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE {prefix}_who (teams TEXT, handle TEXT, can_audit INTEGER, repos TEXT)"
    ))?;
    conn.execute(
        &format!("INSERT INTO temp.{prefix}_who VALUES (?1, ?2, ?3, ?4)"),
        params![
            json!(caller.team_ids).to_string(),
            caller.actor_handle,
            caller.role.can_audit_private(),
            caller.allowed_repos.as_ref().map(|r| json!(r).to_string()),
        ],
    )?;
    let who = who_in_sqlite(prefix);
    for view in VIEWS {
        let select = view_sql(view, &who, Fence::Sqlite { has_statistics });
        conn.execute_batch(&format!(
            "CREATE TEMP VIEW {prefix}_{view} AS {select};
             CREATE TEMP VIEW {view} AS SELECT * FROM temp.{prefix}_{view};"
        ))?;
    }
    Ok(())
}

fn clean_up(conn: &Connection, prefix: &str) -> Result<(), rusqlite::Error> {
    conn.execute_batch("PRAGMA query_only = OFF; PRAGMA automatic_index = ON;")?;
    for view in VIEWS {
        conn.execute_batch(&format!(
            "DROP VIEW IF EXISTS temp.{view}; DROP VIEW IF EXISTS temp.{prefix}_{view};"
        ))?;
    }
    conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.{prefix}_who"))
}

pub(crate) fn run_on_sqlite(
    conn: &mut Connection,
    caller: &CallerContext,
    query: &CheckedQuery,
    limit: usize,
) -> Result<SqlQueryResponse, StoreError> {
    let prefix = format!("tk_{}", new_ulid().to_ascii_lowercase());
    let ready = set_up_views(conn, caller, &prefix)
        // why: an index that SQLite builds for one query could run a condition of the user on hidden rows
        .and_then(|()| conn.execute_batch("PRAGMA automatic_index = OFF; PRAGMA query_only = ON;"));
    let limits = [
        (Limit::SQLITE_LIMIT_LENGTH, MAX_VALUE_BYTES),
        (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 1000),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 50),
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
    ];
    let answer = ready.map_err(StoreError::Sqlite).and_then(|()| {
        let mut before = Vec::new();
        for (limit, value) in limits {
            before.push((limit, conn.limit(limit)?));
            conn.set_limit(limit, value)?;
        }
        let answer = guarded(conn, &prefix, query, limit);
        for (limit, value) in before {
            conn.set_limit(limit, value)?;
        }
        answer
    });
    clean_up(conn, &prefix)?;
    answer
}

fn guarded(
    conn: &mut Connection,
    prefix: &str,
    query: &CheckedQuery,
    limit: usize,
) -> Result<SqlQueryResponse, StoreError> {
    let start = Instant::now();
    let (known, named) = (prefix.to_string(), query.names().clone());
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        if may_read(&ctx, &known, &named) {
            Authorization::Allow
        } else {
            Authorization::Deny
        }
    }))?;
    conn.progress_handler(1000, Some(move || start.elapsed() > TIMEOUT))?;
    let answer = step_through(conn, query, limit, start).map_err(sqlite_failure);
    conn.progress_handler(0, None::<fn() -> bool>)?;
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    answer?
}

fn step_through(
    conn: &Connection,
    query: &CheckedQuery,
    limit: usize,
    start: Instant,
) -> Result<Result<SqlQueryResponse, StoreError>, rusqlite::Error> {
    let mut stmt = conn.prepare(query.sql())?;
    if !stmt.readonly() {
        return Ok(Err(failed("it would change something")));
    }
    let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
    if columns.len() > MAX_COLUMNS {
        return Ok(Err(failed(format!(
            "it has more than {MAX_COLUMNS} columns"
        ))));
    }
    let mut answer = Answer::new(limit);
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let mut bytes = 0;
        let mut values = Vec::with_capacity(columns.len());
        for at in 0..columns.len() {
            values.push(match row.get_ref(at)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(v) => v.into(),
                ValueRef::Real(v) => v.into(),
                ValueRef::Text(v) | ValueRef::Blob(v) => {
                    bytes += v.len();
                    String::from_utf8_lossy(v).into()
                }
            });
            bytes += 16;
        }
        if !answer.takes(bytes) {
            break;
        }
        answer.rows.push(values);
    }
    Ok(Ok(answer.response(columns, start, "sqlite")))
}

fn postgres_failure(e: tokio_postgres::Error) -> StoreError {
    let Some(db) = e.as_db_error() else {
        return pg_err(e);
    };
    let code = db.code().code();
    if code == "57014" {
        return too_slow();
    }
    // why: these classes are about what was asked. The others are trouble of the server and belong in its log
    if ["0A", "21", "22", "25", "42", "54"].contains(&&code[..2]) {
        return failed(db.message());
    }
    pg_err(e)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) async fn run_on_postgres(
    client: &mut deadpool_postgres::Object,
    caller: &CallerContext,
    query: &CheckedQuery,
    limit: usize,
) -> Result<SqlQueryResponse, StoreError> {
    let start = Instant::now();
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(pg_err)?;
    let known = json!({
        "teams": caller.team_ids,
        "handle": caller.actor_handle,
        "can_audit": caller.role.can_audit_private(),
        "is_unlimited": caller.allowed_repos.is_none(),
        "repos": caller.allowed_repos.as_deref().unwrap_or_default(),
    })
    .to_string();
    let schema: String = tx
        .query_one(
            "SELECT n.nspname::TEXT, set_config('tapekeep.sql_caller', $1, true)
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE c.oid = 'tk_sql_traces'::pg_catalog.regclass",
            &[&known],
        )
        .await
        .map_err(pg_err)?
        .get(0);
    // why: with only this path a plain name can never reach a table of the archive, whatever the query says
    tx.batch_execute(&format!(
        "SET LOCAL statement_timeout = {};
         SET LOCAL idle_in_transaction_session_timeout = 15000;
         SET LOCAL standard_conforming_strings = on;
         SET LOCAL search_path = pg_catalog",
        TIMEOUT.as_millis()
    ))
    .await
    .map_err(pg_err)?;
    let views: Vec<String> = VIEWS
        .iter()
        .map(|view| {
            format!(
                "{view} AS NOT MATERIALIZED (SELECT * FROM {}.{})",
                quoted(&schema),
                pg_view(view)
            )
        })
        .collect();
    let (views, sql) = (views.join(", "), query.sql());
    let asked = tx
        .prepare(&format!("WITH {views} SELECT * FROM ({sql}\n) AS q"))
        .await
        .map_err(postgres_failure)?;
    let columns: Vec<String> = asked
        .columns()
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    if columns.is_empty() || columns.len() > MAX_COLUMNS {
        return Err(failed(format!("it must have 1 to {MAX_COLUMNS} columns")));
    }
    check_locked_tables(&tx).await?;
    let names: Vec<String> = (0..columns.len()).map(|n| format!("c{n}")).collect();
    let most = MAX_VALUE_BYTES;
    let shown: Vec<String> = names
        .iter()
        .map(|c| format!("left(to_json(q.{c})::text, {most} + 1)"))
        .collect();
    let rows = tx
        .query_raw(
            &format!(
                "WITH {views} SELECT {} FROM ({sql}\n) AS q({}) LIMIT {}",
                shown.join(", "),
                names.join(", "),
                limit + 1
            ),
            std::iter::empty::<&str>(),
        )
        .await
        .map_err(postgres_failure)?;
    let mut rows = pin!(rows);
    let mut answer = Answer::new(limit);
    while let Some(row) = rows.try_next().await.map_err(postgres_failure)? {
        let texts: Vec<Option<&str>> = (0..columns.len()).map(|at| row.get(at)).collect();
        if texts
            .iter()
            .flatten()
            .any(|t| t.chars().count() > usize::try_from(most).unwrap_or(usize::MAX))
        {
            return Err(failed("a value is too big"));
        }
        if !answer.takes(texts.iter().flatten().map(|t| t.len() + 16).sum()) {
            break;
        }
        let values = texts.into_iter().map(|t| {
            t.map_or(Value::Null, |t| {
                serde_json::from_str(t).unwrap_or_else(|_| t.into())
            })
        });
        answer.rows.push(values.collect());
    }
    Ok(answer.response(columns, start, "postgres"))
}

// why: PostgreSQL locks every table that a query names, so this shows a table that should not be there before anything is read
async fn check_locked_tables(tx: &deadpool_postgres::Transaction<'_>) -> Result<(), StoreError> {
    let locked = tx
        .query(
            "SELECT c.relname::TEXT FROM pg_catalog.pg_locks l
             JOIN pg_catalog.pg_class c ON c.oid = l.relation
             WHERE l.pid = pg_catalog.pg_backend_pid() AND l.locktype = 'relation'
               AND c.relkind IN ('r', 'p', 'v', 'm', 'f')",
            &[],
        )
        .await
        .map_err(pg_err)?;
    for row in &locked {
        let name: &str = row.get(0);
        let is_ours = name.starts_with(PG_VIEW_PREFIX)
            || TABLES_OF_VIEWS.contains(&name)
            || ["pg_class", "pg_locks", "pg_namespace", "pg_type"].contains(&name);
        if !is_ours {
            return Err(StoreError::InvalidInput(format!(
                "this SQL is not allowed: it reads {name}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sql_guard::{REAL_TABLES, check};
    use crate::{PostgresStore, SqliteStore};
    use tapekeep_auth::OperatorRole;

    fn owner() -> CallerContext {
        CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: "op_1".into(),
            actor_handle: "owner".into(),
            role: OperatorRole::Owner,
            team_ids: vec!["team_1".into()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        }
    }

    fn archive() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        drop(SqliteStore::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        (dir, conn)
    }

    fn unread_names(found: Vec<String>) -> Vec<String> {
        let is_known = |name: &str| {
            REAL_TABLES.contains(&name)
                || name.starts_with("sqlite_")
                || name.starts_with(PG_VIEW_PREFIX)
        };
        found.into_iter().filter(|n| !is_known(n)).collect()
    }

    #[test]
    fn the_first_guard_knows_every_table() {
        let (_dir, conn) = archive();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")
            .unwrap();
        let found = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(unread_names(found), Vec::<String>::new());
    }

    // why: these skip the first guard, so only what the database itself refuses is left
    const PAST_THE_FIRST_GUARD: [&str; 14] = [
        "SELECT * FROM operators",
        "SELECT COUNT(*) FROM operators",
        "SELECT 1 FROM operators",
        "SELECT token_hash FROM tokens",
        "SELECT * FROM audit_log",
        "SELECT * FROM events",
        "SELECT * FROM v_traces, sessions",
        "SELECT (SELECT COUNT(*) FROM operator_sessions)",
        "WITH a AS (SELECT * FROM operators) SELECT COUNT(*) FROM a",
        "DELETE FROM sessions",
        "UPDATE sessions SET title = 'x'",
        "CREATE TABLE x (a INTEGER)",
        "DROP TABLE sessions",
        "SELECT 1 FROM v_traces WHERE 1 IN (SELECT 1 FROM teams)",
    ];

    fn unchecked(sql: &str) -> CheckedQuery {
        CheckedQuery::unchecked(sql)
    }

    #[test]
    fn sqlite_refuses_what_gets_past_the_first_guard() {
        let (_dir, mut conn) = archive();
        let more = [
            "SELECT * FROM sqlite_master",
            "SELECT * FROM main.operators",
            "SELECT * FROM temp.sqlite_temp_master",
            "SELECT 1 FROM v_traces WHERE 'x' IN operators",
            "SELECT * FROM pragma_table_info('operators')",
            "PRAGMA query_only = OFF",
            "ATTACH DATABASE ':memory:' AS x",
            "SELECT load_extension('x')",
            "SELECT writefile('x', 'y')",
            "SELECT * FROM events_fts",
            "VACUUM",
            "BEGIN",
        ];
        for sql in PAST_THE_FIRST_GUARD.iter().chain(&more) {
            let ran = run_on_sqlite(&mut conn, &owner(), &unchecked(sql), 10);
            assert!(
                matches!(ran, Err(StoreError::InvalidInput(_))),
                "{sql}: {ran:?}"
            );
        }
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_temp_master", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "a query left something behind");
        let query_only: i64 = conn
            .query_row("PRAGMA query_only", [], |r| r.get(0))
            .unwrap();
        assert_eq!(query_only, 0);
        conn.execute("DELETE FROM teams WHERE team_id = 'none'", [])
            .unwrap();
    }

    #[test]
    fn sqlite_finds_the_entries_of_a_session_by_index() {
        let (_dir, conn) = archive();
        set_up_views(&conn, &owner(), "tk_x").unwrap();
        for sql in [
            "SELECT * FROM v_spans WHERE trace_uid = 'x'",
            "SELECT * FROM v_spans WHERE span_uid = 'x'",
            "SELECT * FROM v_spans",
            "SELECT * FROM v_traces t JOIN v_spans s ON s.trace_uid = t.trace_uid",
        ] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan: Vec<String> = stmt
                .query_map([], |r| r.get(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let plan = plan.join("\n");
            assert!(
                plan.contains("SEARCH e USING INDEX idx_events_session_seq (session_uid=?"),
                "{sql}: {plan}"
            );
            for scan in ["SCAN e", "SCAN tc", "SCAN u"] {
                assert!(
                    !plan.lines().any(|l| l.trim().starts_with(scan)),
                    "{sql}: {plan}"
                );
            }
        }
    }

    #[tokio::test]
    async fn postgres_refuses_what_gets_past_the_first_guard() {
        let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
            eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
            return;
        };
        let store = PostgresStore::connect(&url).await.unwrap();
        let mut client = store.client().await.unwrap();
        let more = [
            "SELECT * FROM public.operators",
            "SELECT * FROM public.tokens",
            "SELECT 1 FROM public.v_traces, public.sessions",
            "SELECT * FROM pg_authid",
            "SELECT * FROM pg_catalog.pg_shadow",
            "SELECT * FROM information_schema.tables",
            "SELECT 1) AS q; DROP TABLE public.teams; --",
            "SELECT nextval('public.audit_log_audit_seq_seq')",
            "VACUUM",
            "SET search_path = public",
        ];
        for sql in PAST_THE_FIRST_GUARD.iter().chain(&more) {
            let ran = run_on_postgres(&mut client, &owner(), &unchecked(sql), 10).await;
            assert!(
                matches!(ran, Err(StoreError::InvalidInput(_))),
                "{sql}: {ran:?}"
            );
        }
        let ran =
            run_on_postgres(&mut client, &owner(), &check("SELECT 1 AS a").unwrap(), 10).await;
        assert_eq!(ran.unwrap().rows, [[json!(1)]]);
        let left: Option<String> = client
            .query_one(
                "SELECT NULLIF(current_setting('tapekeep.sql_caller', true), '')",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            left, None,
            "the next user of this connection would find a caller"
        );
        let found = client
            .query(
                "SELECT table_name::TEXT FROM information_schema.tables WHERE table_schema = 'public'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            unread_names(found.iter().map(|r| r.get(0)).collect()),
            Vec::<String>::new()
        );
    }
}
