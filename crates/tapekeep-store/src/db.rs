use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use rusqlite::types::{Assign, ValueRef};
use rusqlite::{Connection, params_from_iter};
use tokio_postgres::types::{ToSql, Type};

use crate::{CallerContext, StoreError};

pub(crate) type Work<'a, T> = Pin<Box<dyn Future<Output = Result<T, StoreError>> + Send + 'a>>;

#[derive(Debug, Clone)]
pub(crate) enum Arg {
    Text(Option<String>),
    Int(Option<i64>),
    Real(Option<f64>),
    Bool(bool),
    Texts(Option<Vec<String>>),
}

macro_rules! arg_from {
    ($($from:ty => |$v:ident| $arg:expr),* $(,)?) => {
        $(impl From<$from> for Arg {
            fn from($v: $from) -> Self {
                $arg
            }
        })*
    };
}

arg_from! {
    &str => |v| Self::Text(Some(v.to_string())),
    &String => |v| Self::Text(Some(v.clone())),
    String => |v| Self::Text(Some(v)),
    Option<String> => |v| Self::Text(v),
    &Option<String> => |v| Self::Text(v.clone()),
    Option<&str> => |v| Self::Text(v.map(str::to_string)),
    i64 => |v| Self::Int(Some(v)),
    Option<i64> => |v| Self::Int(v),
    Option<f64> => |v| Self::Real(v),
    f64 => |v| Self::Real(Some(v)),
    bool => |v| Self::Bool(v),
    Vec<String> => |v| Self::Texts(Some(v)),
    Option<Vec<String>> => |v| Self::Texts(v),
}

macro_rules! args {
    ($($value:expr),* $(,)?) => {
        [$($crate::db::Arg::from($value)),*]
    };
}
pub(crate) use args;

impl rusqlite::ToSql for Arg {
    fn to_sql(&self, to: Assign<'_>) -> rusqlite::Result<()> {
        match self {
            Self::Text(v) => rusqlite::ToSql::to_sql(v, to),
            Self::Int(v) => rusqlite::ToSql::to_sql(v, to),
            Self::Real(v) => rusqlite::ToSql::to_sql(v, to),
            Self::Bool(v) => rusqlite::ToSql::to_sql(v, to),
            Self::Texts(v) => {
                let list = v.as_ref().map(|list| serde_json::json!(list).to_string());
                rusqlite::ToSql::to_sql(&list, to)
            }
        }
    }
}

impl Arg {
    // why: PostgreSQL guesses the type of a parameter from its use, and refuses a query that leaves one unused
    fn for_postgres(&self) -> (&(dyn ToSql + Sync), Type) {
        match self {
            Self::Text(v) => (v, Type::TEXT),
            Self::Int(v) => (v, Type::INT8),
            Self::Real(v) => (v, Type::FLOAT8),
            Self::Bool(v) => (v, Type::BOOL),
            Self::Texts(v) => (v, Type::TEXT_ARRAY),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cell {
    Null,
    Text(String),
    Int(i64),
    Real(f64),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub(crate) struct Row(Vec<Cell>);

impl Row {
    pub fn opt_text(&self, at: usize) -> Option<String> {
        match self.0.get(at) {
            Some(Cell::Text(v)) => Some(v.clone()),
            _ => None,
        }
    }

    pub fn text(&self, at: usize) -> String {
        self.opt_text(at).unwrap_or_default()
    }

    pub fn opt_int(&self, at: usize) -> Option<i64> {
        match self.0.get(at) {
            Some(Cell::Int(v)) => Some(*v),
            _ => None,
        }
    }

    pub fn int(&self, at: usize) -> i64 {
        self.opt_int(at).unwrap_or(0)
    }

    pub fn bytes(&self, at: usize) -> Option<&[u8]> {
        match self.0.get(at) {
            Some(Cell::Bytes(v)) => Some(v),
            _ => None,
        }
    }

    pub fn flag(&self, at: usize) -> bool {
        self.int(at) != 0
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn real(&self, at: usize) -> Option<f64> {
        match self.0.get(at) {
            Some(Cell::Real(v)) => Some(*v),
            Some(Cell::Int(v)) => Some(*v as f64),
            _ => None,
        }
    }
}

// why: every query of the observability features is written once, as `$1`, `$2`, ..., and runs on both databases
#[async_trait]
pub(crate) trait Db: Send + Sync {
    fn who(&self) -> Who;
    async fn rows(&self, sql: &str, args: &[Arg]) -> Result<Vec<Row>, StoreError>;
    async fn run(&self, sql: &str, args: &[Arg]) -> Result<u64, StoreError>;
}

pub(crate) async fn one_row(
    db: &dyn Db,
    sql: &str,
    args: &[Arg],
) -> Result<Option<Row>, StoreError> {
    Ok(db.rows(sql, args).await?.into_iter().next())
}

pub(crate) struct SqliteDb<'a>(Mutex<&'a mut Connection>);

impl<'a> SqliteDb<'a> {
    pub fn new(conn: &'a mut Connection) -> Self {
        Self(Mutex::new(conn))
    }
}

fn for_sqlite(sql: &str) -> String {
    sql.replace('$', "?")
}

#[async_trait]
impl Db for SqliteDb<'_> {
    fn who(&self) -> Who {
        Who::of_sqlite_args()
    }

    async fn rows(&self, sql: &str, args: &[Arg]) -> Result<Vec<Row>, StoreError> {
        let conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare_cached(&for_sqlite(sql))?;
        let columns = stmt.column_count();
        let found = stmt.query_map(params_from_iter(args), |r| {
            (0..columns)
                .map(|at| {
                    Ok(match r.get_ref(at)? {
                        ValueRef::Null => Cell::Null,
                        ValueRef::Integer(v) => Cell::Int(v),
                        ValueRef::Real(v) => Cell::Real(v),
                        ValueRef::Text(v) => Cell::Text(String::from_utf8_lossy(v).into_owned()),
                        ValueRef::Blob(v) => Cell::Bytes(v.to_vec()),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(Row)
        })?;
        Ok(found.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    async fn run(&self, sql: &str, args: &[Arg]) -> Result<u64, StoreError> {
        let conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let changed = conn
            .prepare_cached(&for_sqlite(sql))?
            .execute(params_from_iter(args))?;
        Ok(changed as u64)
    }
}

pub(crate) struct PgDb<'a>(pub &'a tokio_postgres::Transaction<'a>);

fn pg_cell(row: &tokio_postgres::Row, at: usize) -> Result<Cell, StoreError> {
    let kind = row.columns()[at].type_();
    let text = |v: Option<String>| v.map_or(Cell::Null, Cell::Text);
    let int = |v: Option<i64>| v.map_or(Cell::Null, Cell::Int);
    let real = |v: Option<f64>| v.map_or(Cell::Null, Cell::Real);
    let cell = match *kind {
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => row.try_get(at).map(text),
        Type::INT8 => row.try_get(at).map(int),
        Type::INT4 => row.try_get(at).map(|v: Option<i32>| int(v.map(i64::from))),
        Type::BOOL => row.try_get(at).map(|v: Option<bool>| int(v.map(i64::from))),
        Type::FLOAT8 => row.try_get(at).map(real),
        Type::BYTEA => row
            .try_get(at)
            .map(|v: Option<Vec<u8>>| v.map_or(Cell::Null, Cell::Bytes)),
        _ => {
            return Err(StoreError::Postgres(format!(
                "column {at} has the unexpected type {kind}"
            )));
        }
    };
    cell.map_err(crate::postgres::pg_err)
}

#[async_trait]
impl Db for PgDb<'_> {
    fn who(&self) -> Who {
        Who::of_postgres_args()
    }

    async fn rows(&self, sql: &str, args: &[Arg]) -> Result<Vec<Row>, StoreError> {
        let args: Vec<_> = args.iter().map(Arg::for_postgres).collect();
        let found = self.0.query_typed(sql, &args).await;
        found
            .map_err(crate::postgres::pg_err)?
            .iter()
            .map(|row| {
                (0..row.len())
                    .map(|at| pg_cell(row, at))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Row)
            })
            .collect()
    }

    async fn run(&self, sql: &str, args: &[Arg]) -> Result<u64, StoreError> {
        let args: Vec<_> = args.iter().map(Arg::for_postgres).collect();
        let changed = self.0.execute_typed(sql, &args).await;
        changed.map_err(crate::postgres::pg_err)
    }
}

// why: SQLite answers at once, so work written for both databases is done after one poll
pub(crate) fn done_at_once<T>(
    work: impl Future<Output = Result<T, StoreError>>,
) -> Result<T, StoreError> {
    let mut work = std::pin::pin!(work);
    match work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(done) => done,
        Poll::Pending => Err(StoreError::Postgres(
            "work on SQLite waited for something else".into(),
        )),
    }
}

// why: a database in another language sorts dates with a different number of digits out of order
pub(crate) const BY_BYTES: &str = "COLLATE \"C\"";

// why: who may see a row is decided in one place, for the API and for the views of `/v1/sql` alike
#[derive(Debug, Clone)]
pub(crate) struct Who {
    pub schema: &'static str,
    pub in_teams: String,
    pub handle: String,
    pub can_audit: String,
    pub is_unlimited: String,
    pub in_repos: String,
    pub by_bytes: &'static str,
    pub is_postgres: bool,
}

pub(crate) fn caller_args(caller: &CallerContext) -> [Arg; 4] {
    args![
        caller.team_ids.clone(),
        &caller.actor_handle,
        caller.role.can_audit_private(),
        caller.allowed_repos.clone(),
    ]
}

impl Who {
    fn of_sqlite_args() -> Self {
        Self {
            schema: "",
            in_teams: "IN (SELECT value FROM json_each($1))".into(),
            handle: "$2".into(),
            can_audit: "$3".into(),
            is_unlimited: "$4 IS NULL".into(),
            in_repos: "IN (SELECT value FROM json_each($4))".into(),
            by_bytes: "",
            is_postgres: false,
        }
    }

    fn of_postgres_args() -> Self {
        Self {
            schema: "",
            in_teams: "= ANY($1::TEXT[])".into(),
            handle: "$2::TEXT".into(),
            can_audit: "$3::BOOLEAN".into(),
            is_unlimited: "$4::TEXT[] IS NULL".into(),
            in_repos: "= ANY($4::TEXT[])".into(),
            by_bytes: BY_BYTES,
            is_postgres: true,
        }
    }

    pub fn session(&self, s: &str) -> String {
        let Self {
            in_teams,
            handle,
            can_audit,
            is_unlimited,
            in_repos,
            ..
        } = self;
        format!(
            "({s}.team_id {in_teams}
              AND ({s}.visibility = 'team' OR {s}.actor_handle = {handle} OR {can_audit})
              AND ({is_unlimited} OR {s}.repo_slug {in_repos}))"
        )
    }

    // why: rows without a session name the repositories of whoever made them, and a limit has to cover all of these
    fn repos_of(&self, row: &str) -> String {
        let (is_unlimited, in_repos) = (&self.is_unlimited, &self.in_repos);
        let (source, name) = if self.is_postgres {
            (
                format!("jsonb_array_elements_text({row}.repos_json::JSONB) AS named(repo)"),
                "named.repo",
            )
        } else {
            (format!("json_each({row}.repos_json) named"), "named.value")
        };
        format!(
            "({is_unlimited} OR ({row}.repos_json IS NOT NULL
              AND NOT EXISTS (SELECT 1 FROM {source} WHERE NOT ({name} {in_repos}))))"
        )
    }

    pub fn item(&self, i: &str) -> String {
        format!("({i}.deleted_at IS NULL AND {})", self.item_or_deleted(i))
    }

    pub fn item_or_deleted(&self, i: &str) -> String {
        let (schema, in_teams) = (self.schema, &self.in_teams);
        let (session, repos) = (self.session("src"), self.repos_of(i));
        format!(
            "({i}.team_id {in_teams}
              AND CASE WHEN {i}.source_session_uid IS NULL THEN {repos}
                       ELSE EXISTS (SELECT 1 FROM {schema}sessions src
                                    WHERE src.session_uid = {i}.source_session_uid AND {session})
                  END)"
        )
    }

    pub fn dataset(&self, d: &str) -> String {
        let (schema, in_teams) = (self.schema, &self.in_teams);
        let (repos, item) = (self.repos_of(d), self.item("held"));
        format!(
            "({d}.team_id {in_teams}
              AND ({repos} OR EXISTS (SELECT 1 FROM {schema}dataset_items held
                                      WHERE held.dataset_id = {d}.dataset_id AND {item})))"
        )
    }

    pub fn eval_run(&self, r: &str) -> String {
        format!("({r}.team_id {} AND {})", self.in_teams, self.repos_of(r))
    }
}
