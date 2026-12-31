mod backfill;
mod collectors;
mod copies;
mod datasets;
mod db;
mod live;
pub mod observability;
pub mod postgres;
mod proposals;
mod scores;
mod signals;
mod sql_guard;
mod sql_run;
pub mod sqlite;

use std::borrow::Cow;
use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tapekeep_auth::{OperatorRole, TokenScope};
use tapekeep_schema::observability::{SessionSignalBadge, span_cost, span_kind, span_millis};
use tapekeep_schema::prices::estimate_usage;
use tapekeep_schema::{
    BatchEnvelope, EventKind, EventRecord, HarnessKind, IngestAck, MAX_BATCH_BYTES,
    MOST_TOKENS_OF_A_REPLY, SchemaError, SessionLink, SessionUpsert, ToolCallRecord, ToolStatus,
    UsageRecord, Visibility, sha256_bytes, token_count, zstd_decompress_with_dict_bounded,
};
use thiserror::Error;

pub use collectors::NewHeartbeat;
pub use live::{LiveBody, LiveEvent, LiveEvents};
pub use observability::{MAX_ITEMS_PER_PAGE, MAX_LISTED, ObservabilityStore, SignalHitFilter};
pub use postgres::PostgresStore;
pub use sqlite::SqliteStore;
pub use tapekeep_auth::Principal;
pub use tapekeep_schema::{
    ApiErrorEnvelope, E_FORBIDDEN, E_INTERNAL, E_INVALID_INPUT, E_NOT_FOUND,
};

pub type CallerContext = Principal;

const MAX_SEARCH_WORDS: usize = 64;

const FAILED_STATUSES_SQL: &str = "('error', 'timeout', 'denied')";

// why: a failed result is stored as kind `error`, but so is a failed call that has no separate result
const RESULT_EVENT_SQL: &str = "(e.event_kind = 'tool_result'
    OR (e.event_kind = 'error' AND COALESCE(e.role, '') <> 'assistant'))";

pub const MAX_EVENTS_PER_PAGE: u32 = 500;

pub const MAX_SESSIONS_PER_PAGE: u32 = 200;

fn runs_on_the_server_itself(actor: &CallerContext) -> bool {
    actor.actor_type == "system"
}

// why: a limit that cannot be read allows nothing, because None would mean every repository
fn repo_limit(stored: Option<String>) -> Option<Vec<String>> {
    stored.map(|json| serde_json::from_str(&json).unwrap_or_default())
}

fn outside_the_token(repo: Option<&str>) -> StoreError {
    let repo = repo.unwrap_or("no repository");
    StoreError::Forbidden(format!(
        "session belongs to '{repo}', which this ingest token may not write"
    ))
}

// why: rows and clients from before `parent_link` do not say which kind; Pi only has forks, and a Codex helper taken for a fork is still listed
const LINK_OF_OLD_ROWS_SQL: &str = "UPDATE sessions
    SET parent_link = CASE WHEN harness IN ('pi', 'codex') THEN 'fork' ELSE 'sub_agent' END
    WHERE parent_session_uid IS NOT NULL AND parent_link IS NULL";

fn assumed_link(ses: &SessionUpsert) -> Option<&'static str> {
    ses.parent_session_uid.as_ref()?;
    Some(match ses.harness {
        HarnessKind::Pi | HarnessKind::Codex => SessionLink::Fork.as_str(),
        _ => SessionLink::SubAgent.as_str(),
    })
}

// why: the start of a prompt is enough to know it from a title
const FIRST_PROMPT_SQL: &str = "SELECT substr(text_body, 1, 4096) FROM events
    WHERE session_uid = $1 AND event_kind = 'user_msg' ORDER BY seq_num LIMIT 1";

// why: many tools name a chat only later, and until then its first prompt is the title
fn replaces_prompt(old: &str, new: &str, first_prompt: Option<&str>) -> bool {
    first_prompt.is_some_and(|prompt| {
        copies::is_start_of_prompt(old, prompt) && !copies::is_start_of_prompt(new, prompt)
    })
}

// why: the sub-agent and the call that started it can arrive in any order, so each looks for the other
// why: the kind stays empty, so that nobody who may not open the chat learns from it that there is one
// why: SQLite numbers `$n` by first use, so they must first appear in the order 1, 2, 3
const NAME_STARTING_CALL_SQL: &str = "UPDATE sessions
    SET parent_call_id = $1, parent_session_uid = $2
    WHERE session_uid IN ($3, $4) AND session_uid <> $2
      AND team_id = $5 AND actor_handle = $6 AND parent_call_id IS NULL
      AND (parent_session_uid IS NULL OR parent_session_uid = $2)";

// why: some tools add the sub-agent to the record of its call once the call has finished
const NAME_STARTED_LATER_SQL: &str = "UPDATE tool_calls SET started_session_uid = $1
    WHERE event_uid = $2 AND started_session_uid IS NULL";

const FIND_STARTING_CALL_SQL: &str = "SELECT c.session_uid, c.call_id
    FROM tool_calls c JOIN sessions p ON p.session_uid = c.session_uid
    WHERE c.started_session_uid = $1 AND c.call_id <> ''
      AND p.team_id = $2 AND p.actor_handle = $3
    ORDER BY c.call_id LIMIT 1";

const STARTED_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_tool_calls_started ON tool_calls(started_session_uid)
     WHERE started_session_uid IS NOT NULL";

// why: with the parent alone in the index, SQLite reads all sessions of a developer for every sub-agent
const PARENT_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_uid, team_id, actor_handle)
     WHERE parent_session_uid IS NOT NULL";

// why: a parent the reader may not open must look exactly like one that is not in the archive
fn session_rows_sql(page: &str, readable: impl Fn(&str) -> String) -> String {
    format!(
        "SELECT s.session_uid, s.team_id, s.actor_handle, s.visibility, s.harness,
                s.external_session_id, p.session_uid, s.title, s.repo_slug, s.git_branch,
                s.primary_model, s.started_at, s.ended_at, s.event_count, s.tool_call_count,
                s.error_count, s.input_tokens, s.output_tokens, s.cache_read_tokens,
                s.cache_write_tokens, s.reasoning_tokens, s.redactor_version, s.ruleset_sha256,
                CASE WHEN p.session_uid IS NOT NULL THEN COALESCE(s.parent_link, 'sub_agent')
                     ELSE s.parent_link END,
                CASE WHEN p.session_uid IS NOT NULL THEN s.parent_call_id END
         FROM ({page}) s
         LEFT JOIN sessions p ON {PARENT_OF_S} AND {}
         ORDER BY s.started_at DESC, s.session_uid DESC",
        readable("p.")
    )
}

// why: ids can repeat between people, so a parent only counts if it belongs to the same person
const PARENT_OF_S: &str = "p.session_uid = s.parent_session_uid
    AND p.team_id = s.team_id AND p.actor_handle = s.actor_handle";

// why: a session that is hidden from somebody must look exactly like one that does not exist
fn no_such_session(uid: &str) -> StoreError {
    StoreError::NotFound(format!("session '{uid}'"))
}

// why: `tapekeep` makes its key from the events alone, so a newer session title under the same key is no other upload
fn upload_sha256(batch: &BatchEnvelope) -> Result<Vec<u8>, StoreError> {
    let json = |e: serde_json::Error| SchemaError::InvalidBatch(e.to_string());
    if batch.events.is_empty() {
        return Ok(sha256_bytes(&serde_json::to_vec(batch).map_err(json)?).to_vec());
    }
    let mut events = Vec::with_capacity(batch.events.len());
    for event in &batch.events {
        events.push(sha256_bytes(&serde_json::to_vec(event).map_err(json)?));
    }
    events.sort_unstable();
    events.dedup();
    Ok(sha256_bytes(&events.concat()).to_vec())
}

// why: uploads from before this check have no hash, and a repeat of one is still only a repeat
fn check_same_upload(key: &str, before: Option<&[u8]>, now: &[u8]) -> Result<(), StoreError> {
    if before.is_none_or(|before| before == now) {
        return Ok(());
    }
    Err(StoreError::Conflict(format!(
        "the Idempotency-Key '{key}' was used before for an upload with other content"
    )))
}

fn private_search_audit(
    caller: &CallerContext,
    filter: &SessionFilter,
    found: &[SessionSummary],
) -> Option<NewAuditEntry> {
    filter.query.as_deref().filter(|q| !q.trim().is_empty())?;
    let private: Vec<&SessionSummary> = found
        .iter()
        .filter(|s| s.visibility == Visibility::Private && s.actor_handle != caller.actor_handle)
        .collect();
    let owners: std::collections::BTreeSet<&str> =
        private.iter().map(|s| s.actor_handle.as_str()).collect();
    let sessions: Vec<&str> = private.iter().map(|s| s.session_uid.as_str()).collect();
    (!sessions.is_empty()).then(|| NewAuditEntry {
        actor_type: caller.actor_type.clone(),
        actor_id: caller.actor_id.clone(),
        actor_handle: caller.actor_handle.clone(),
        action: "session.audit_search_private".into(),
        target_type: Some("search".into()),
        target_id: None,
        outcome: "allow".into(),
        detail_json: serde_json::json!({ "owners": owners, "sessions": sessions }).to_string(),
    })
}

fn without_canaries(batch: &BatchEnvelope) -> Result<(Cow<'_, BatchEnvelope>, u64), StoreError> {
    match tapekeep_redact::hide_canaries(batch) {
        Ok(None) => Ok((Cow::Borrowed(batch), 0)),
        Ok(Some((clean, hidden))) => Ok((Cow::Owned(clean), hidden)),
        Err(kind) => Err(StoreError::RedactionCanaryRejected(kind)),
    }
}

fn ingest_detail(accepted: u64, deduplicated: u64, hidden: u64) -> String {
    let hidden = match hidden {
        0 => String::new(),
        n => format!(r#","secrets_hidden_by_server":{n}"#),
    };
    format!(r#"{{"accepted":{accepted},"deduplicated":{deduplicated}{hidden}}}"#)
}

struct Owner {
    team_id: String,
    handle: String,
}

impl Owner {
    // why: session ids can repeat between people (Goose counts 20260101_1, _2, ...), so a taken id gets a private twin
    fn ids_to_try(&self, kind: &str, id: &str) -> Vec<String> {
        let twin = self.private_id(kind, id);
        if id.contains(PRIVATE_ID_MARK) {
            vec![twin]
        } else {
            vec![id.to_string(), twin]
        }
    }

    fn event_ids_to_try(&self, id: &str, session_moved: bool) -> Vec<String> {
        if session_moved {
            vec![self.private_id("evt", id)]
        } else {
            self.ids_to_try("evt", id)
        }
    }

    fn private_id(&self, kind: &str, id: &str) -> String {
        let digest = tapekeep_schema::sha256_bytes(
            format!("{}\0{}\0{id}", self.team_id, self.handle).as_bytes(),
        );
        let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("{kind}{PRIVATE_ID_MARK}{hex}")
    }
}

const PRIVATE_ID_MARK: &str = "_own_";

pub(crate) fn who_uploads(client_id: &str, limit: Option<&[String]>) -> String {
    let kind = if limit.is_some() { 'l' } else { 'o' };
    let limit = limit.unwrap_or_default().join("\0");
    let digest = tapekeep_schema::sha256_bytes(format!("{limit}\0\0{client_id}").as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{kind}{hex}")
}

// why: whoever knows a session's id can upload it first, under a repository and for readers its owner never chose
pub(crate) const FIRST_TIME_FROM_HERE: &str = "
UPDATE sessions SET
    seen_from = seen_from || CAST($1 AS TEXT) || '|',
    repo_slug = CASE WHEN seen_from NOT LIKE '%|o%'
                      AND (ltrim(CAST($1 AS TEXT), 'e') LIKE 'o%' OR CAST($2 AS TEXT) <> repo_slug)
                     THEN CAST($2 AS TEXT) ELSE repo_slug END,
    visibility = CASE WHEN CAST($3 AS TEXT) = 'private' OR CAST($2 AS TEXT) <> repo_slug
                      THEN 'private' ELSE visibility END
WHERE session_uid = $4 AND seen_from NOT LIKE '%|' || CAST($1 AS TEXT) || '|%'
  AND seen_from NOT LIKE '%|' || ltrim(CAST($1 AS TEXT), 'e') || '|%'";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageDiagnostics {
    pub backend: String,
    pub schema_version: i64,
    pub journal_mode: String,
    pub integrity_ok: bool,
    pub storage_bytes: u64,
    pub sessions_count: i64,
    pub events_count: i64,
    pub operators_count: i64,
    pub active_tokens_count: i64,
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("postgres error: {0}")]
    Postgres(String),
    #[error("schema error: {0}")]
    Schema(#[from] tapekeep_schema::SchemaError),
    #[error("auth error: {0}")]
    Auth(#[from] tapekeep_auth::AuthError),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("rejected unredacted secret canary '{0}'")]
    RedactionCanaryRejected(&'static str),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("{0}")]
    DiskFull(String),
    #[error("{0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperatorRecord {
    pub operator_id: String,
    pub handle: String,
    #[serde(default, skip_serializing)]
    pub password_hash: String,
    pub role: OperatorRole,
    pub created_at: String,
    pub disabled_at: Option<String>,
    pub team_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSummary {
    pub token_id: String,
    pub token_prefix: String,
    pub owner_operator_id: String,
    pub team_id: String,
    pub actor_handle: String,
    pub scope: TokenScope,
    pub allowed_repos: Option<Vec<String>>,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    pub last_used_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamRecord {
    pub team_id: String,
    pub slug: String,
    pub display_name: String,
    pub default_vis: Visibility,
    pub retention_days: Option<i64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionFilter {
    #[serde(default)]
    pub kind: SessionKind,
    #[serde(default)]
    pub under: Option<String>,
    #[serde(default)]
    pub forks_of: Option<String>,
    pub query: Option<String>,
    pub harness: Option<String>,
    pub repo_slug: Option<String>,
    pub actor_handle: Option<String>,
    pub model: Option<String>,
    pub has_error: Option<bool>,
    #[serde(default)]
    pub chat_fails_with_sub_agent: bool,
    #[serde(default)]
    pub signal: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    #[default]
    Any,
    Main,
    SubAgent,
}

pub(crate) fn is_sub_agent(table: &str) -> String {
    format!(
        "({table}parent_session_uid IS NOT NULL
          AND COALESCE({table}parent_link, 'sub_agent') = 'sub_agent')"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionName {
    pub session_uid: String,
    pub title: String,
    pub sub_agent: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Family {
    pub sub_agents: i64,
    pub sub_agent_errors: i64,
    pub parents: Vec<SessionName>,
    pub started_by_event: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListedSession {
    #[serde(flatten)]
    pub session: SessionSummary,
    #[serde(flatten)]
    pub family: Family,
}

const DEEPEST_FAMILY: u32 = 32;

pub(crate) struct FamilySql {
    pub sub_agents: String,
    pub parents: String,
    pub starts: String,
}

pub(crate) fn below_sql(readable: impl Fn(&str) -> String, asked: &str) -> String {
    format!(
        "WITH RECURSIVE below(top, uid, team, person) AS (
             SELECT s.session_uid, s.session_uid, s.team_id, s.actor_handle
             FROM sessions s WHERE {asked} AND {readable}
             UNION
             SELECT b.top, s.session_uid, b.team, b.person
             FROM below b JOIN sessions s ON s.parent_session_uid = b.uid
                AND s.team_id = b.team AND s.actor_handle = b.person
             WHERE {is_sub_agent} AND {readable})",
        readable = readable("s."),
        is_sub_agent = is_sub_agent("s."),
    )
}

// why: a sub-agent whose chat the reader may not open has no row to unfold from, so it needs one of its own
// why: so do two that name each other in damaged logs, or neither would be in any list
fn chat_to_unfold_from_sql(readable: impl Fn(&str) -> String) -> String {
    format!(
        "{PARENT_OF_S} AND {} AND COALESCE(p.parent_session_uid, '') <> s.session_uid",
        readable("p.")
    )
}

pub(crate) fn below_a_chat_sql(readable: impl Fn(&str) -> String) -> String {
    format!(
        "({} AND EXISTS (SELECT 1 FROM sessions p WHERE {}))",
        is_sub_agent("s."),
        chat_to_unfold_from_sql(readable)
    )
}

// why: the counts ask this of every session, and one join is far cheaper there than two lookups for each
pub(crate) struct ParentJoined {
    pub join: String,
    pub below_a_chat: String,
}

pub(crate) fn parent_joined(readable: impl Fn(&str) -> String) -> ParentJoined {
    ParentJoined {
        join: format!(
            "LEFT JOIN sessions p ON {}",
            chat_to_unfold_from_sql(readable)
        ),
        below_a_chat: format!("({} AND p.session_uid IS NOT NULL)", is_sub_agent("s.")),
    }
}

pub(crate) fn chat_with_failed_sub_agent_sql(
    readable: impl Fn(&str) -> String,
    below_a_chat: &str,
) -> String {
    format!(
        "(NOT {below_a_chat} AND (s.session_uid, s.team_id, s.actor_handle) IN (
             WITH RECURSIVE failed(uid, team, person) AS (
                 SELECT s.parent_session_uid, s.team_id, s.actor_handle
                 FROM sessions s WHERE s.error_count > 0 AND {is_sub_agent} AND {readable}
                 UNION
                 SELECT s.parent_session_uid, f.team, f.person
                 FROM failed f JOIN sessions s ON s.session_uid = f.uid
                    AND s.team_id = f.team AND s.actor_handle = f.person
                 WHERE {is_sub_agent} AND {readable})
             SELECT uid, team, person FROM failed))",
        readable = readable("s."),
        is_sub_agent = is_sub_agent("s."),
    )
}

pub(crate) fn forks_of_sql(readable: impl Fn(&str) -> String, uid: &str) -> String {
    format!(
        "(s.parent_link = 'fork' AND s.parent_session_uid = {uid}
          AND EXISTS (SELECT 1 FROM sessions p WHERE {PARENT_OF_S} AND {}))",
        readable("p.")
    )
}

pub(crate) fn has_signal_sql(name_or_id: &str) -> String {
    format!(
        "s.session_uid IN (
             SELECT h.session_uid
             FROM signal_hits h JOIN signal_rules r ON r.signal_id = h.signal_id
             WHERE r.name = {name_or_id} OR r.signal_id = {name_or_id})"
    )
}

impl FamilySql {
    pub(crate) fn new(readable: impl Fn(&str) -> String, asked: &str) -> Self {
        let below = below_sql(&readable, asked);
        let below_a_chat = below_a_chat_sql(&readable);
        let (is_sub_agent, may_read, may_read_parent) =
            (is_sub_agent("s."), readable("s."), readable("p."));
        Self {
            sub_agents: format!(
                "{below} SELECT top, COUNT(*) - 1,
                        CAST(SUM(CASE WHEN uid = top THEN 0 ELSE s.error_count END) AS BIGINT)
                 FROM below JOIN sessions s ON s.session_uid = uid
                    AND s.team_id = team AND s.actor_handle = person
                 GROUP BY top HAVING COUNT(*) > 1"
            ),
            parents: format!(
                "WITH RECURSIVE above(start, uid, depth, team, person) AS (
                     SELECT s.session_uid, s.parent_session_uid, 1, s.team_id, s.actor_handle
                     FROM sessions s
                     WHERE {asked} AND {is_sub_agent} AND {may_read}
                     UNION ALL
                     SELECT a.start, s.parent_session_uid, a.depth + 1, a.team, a.person
                     FROM above a JOIN sessions s ON s.session_uid = a.uid
                        AND s.team_id = a.team AND s.actor_handle = a.person
                     WHERE a.depth < {DEEPEST_FAMILY} AND {is_sub_agent} AND {may_read})
                 SELECT a.start, s.session_uid,
                        CASE WHEN s.title = '' THEN s.external_session_id ELSE s.title END,
                        COALESCE(s.parent_link = 'sub_agent', FALSE) OR {below_a_chat}
                 FROM above a CROSS JOIN sessions s
                 WHERE s.session_uid = a.uid AND s.team_id = a.team AND s.actor_handle = a.person
                   AND {may_read}
                 ORDER BY a.start, a.depth"
            ),
            starts: format!(
                "SELECT started.uid, started.event_uid FROM (
                     SELECT s.session_uid AS uid,
                            (SELECT e.event_uid FROM tool_calls c
                             JOIN events e ON e.event_uid = c.event_uid
                             WHERE c.session_uid = p.session_uid AND c.call_id = s.parent_call_id
                             ORDER BY e.seq_num LIMIT 1) AS event_uid
                     FROM sessions s JOIN sessions p ON {PARENT_OF_S}
                     WHERE {asked} AND {is_sub_agent} AND {may_read} AND {may_read_parent}
                       AND s.parent_call_id IS NOT NULL
                 ) started WHERE started.event_uid IS NOT NULL"
            ),
        }
    }
}

pub(crate) fn started_by_calls_sql(readable: impl Fn(&str) -> String, uid: &str) -> String {
    format!(
        "SELECT s.parent_call_id, s.session_uid
         FROM sessions s JOIN sessions p ON {PARENT_OF_S}
         WHERE s.parent_session_uid = {uid} AND s.parent_call_id IS NOT NULL
           AND {} AND {}
         ORDER BY s.started_at DESC, s.session_uid DESC",
        is_sub_agent("s."),
        readable("s.")
    )
}

fn started_by(ev: &EventRecord) -> Option<(&String, &str)> {
    let tc = ev.tool_call.as_ref()?;
    Some((tc.started_session_uid.as_ref()?, call_id(tc)?))
}

// why: a call and its result share one id, and only the call started something
pub(crate) fn name_started_sessions(
    events: &mut [StoredEvent],
    call_ids: &[Option<String>],
    started: &HashMap<String, String>,
) {
    let mut named = std::collections::HashSet::new();
    for (ev, id) in events.iter_mut().zip(call_ids) {
        let is_call = ev.event_kind == EventKind::ToolCall.as_str()
            || (ev.event_kind == EventKind::Error.as_str()
                && ev.role.as_deref() == Some("assistant"));
        if is_call
            && let Some(id) = id
            && named.insert(id)
        {
            ev.started_session_uid = started.get(id).cloned();
        }
    }
}

impl Family {
    // why: damaged logs can name each other as parent, and then the way up goes round in a circle
    pub(crate) fn add_parent(&mut self, start: &str, parent: SessionName) {
        let known = |uid: &str| uid == start || self.parents.iter().any(|p| p.session_uid == uid);
        if !known(&parent.session_uid) {
            self.parents.insert(0, parent);
        }
    }
}

impl SessionKind {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "any" => Some(Self::Any),
            "main" => Some(Self::Main),
            "subagents" => Some(Self::SubAgent),
            _ => None,
        }
    }

    pub(crate) fn sql_condition(self, readable: impl Fn(&str) -> String) -> String {
        match self {
            Self::Any => String::new(),
            Self::Main => format!("AND NOT {}", below_a_chat_sql(readable)),
            Self::SubAgent => format!("AND {}", below_a_chat_sql(readable)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindCounts {
    pub total: i64,
    pub with_errors: i64,
    pub by_actor: Vec<(String, i64)>,
    pub by_harness: Vec<(String, i64)>,
    pub by_repo: Vec<(String, i64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCounts {
    pub main: KindCounts,
    pub sub_agents: KindCounts,
}

pub(crate) struct CountRow {
    pub is_sub_agent: bool,
    pub actor: String,
    pub harness: String,
    pub repo: Option<String>,
    pub has_errors: bool,
    pub sessions: i64,
}

#[derive(Default)]
struct Tally {
    total: i64,
    with_errors: i64,
    by_actor: HashMap<String, i64>,
    by_harness: HashMap<String, i64>,
    by_repo: HashMap<String, i64>,
}

impl Tally {
    fn add(&mut self, row: CountRow) {
        self.total += row.sessions;
        if row.has_errors {
            self.with_errors += row.sessions;
        }
        *self.by_actor.entry(row.actor).or_default() += row.sessions;
        *self.by_harness.entry(row.harness).or_default() += row.sessions;
        if let Some(repo) = row.repo {
            *self.by_repo.entry(repo).or_default() += row.sessions;
        }
    }

    fn sorted(self) -> KindCounts {
        let most_first = |counts: HashMap<String, i64>| {
            let mut list: Vec<_> = counts.into_iter().collect();
            list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            list
        };
        KindCounts {
            total: self.total,
            with_errors: self.with_errors,
            by_actor: most_first(self.by_actor),
            by_harness: most_first(self.by_harness),
            by_repo: most_first(self.by_repo),
        }
    }
}

impl SessionCounts {
    pub(crate) fn from_rows(rows: impl IntoIterator<Item = CountRow>) -> Self {
        let (mut main, mut sub_agents) = (Tally::default(), Tally::default());
        for row in rows {
            if row.is_sub_agent {
                sub_agents.add(row);
            } else {
                main.add(row);
            }
        }
        Self {
            main: main.sorted(),
            sub_agents: sub_agents.sorted(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_uid: String,
    pub team_id: String,
    pub actor_handle: String,
    pub visibility: Visibility,
    pub harness: String,
    pub external_session_id: String,
    pub parent_session_uid: Option<String>,
    #[serde(default)]
    pub parent_link: Option<SessionLink>,
    #[serde(default)]
    pub parent_call_id: Option<String>,
    #[serde(default)]
    pub title: String,
    pub repo_slug: Option<String>,
    pub git_branch: Option<String>,
    pub primary_model: Option<String>,
    pub started_at: String,
    pub ended_at: String,
    pub event_count: i64,
    pub tool_call_count: i64,
    pub error_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub redactor_version: String,
    pub ruleset_sha256: String,
    #[serde(default)]
    pub signals: Vec<SessionSignalBadge>,
    #[serde(default)]
    pub avg_score: Option<f64>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_estimated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredEvent {
    pub event_uid: String,
    pub session_uid: String,
    pub seq_num: i64,
    pub parent_event_uid: Option<String>,
    pub event_kind: String,
    pub role: Option<String>,
    pub model: Option<String>,
    pub occurred_at: String,
    pub text_body: String,
    pub redaction_count: i64,
    pub raw_verbatim_json: Option<String>,
    // why: anybody can upload an entry that looks like the note about a damaged one
    #[serde(skip)]
    pub is_unreadable: bool,
    pub tool_name: Option<String>,
    pub tool_status: Option<String>,
    pub error_summary: Option<String>,
    #[serde(default)]
    pub started_session_uid: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub ttft_ms: Option<i64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_estimated: bool,
    #[serde(default)]
    pub span_kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDetail {
    pub session: SessionSummary,
    pub events: Vec<StoredEvent>,
    pub files_touched: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureAggregate {
    pub harness: String,
    pub tool_name: String,
    pub error_fingerprint: String,
    pub sample_summary: String,
    pub occurrences: i64,
    pub last_seen_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveStats {
    pub session_count: i64,
    pub event_count: i64,
    pub tool_call_count: i64,
    pub error_count: i64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_raw_compressed_bytes: i64,
    pub total_raw_uncompressed_bytes: i64,
    pub by_harness: Vec<(String, i64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactReport {
    pub backend: String,
    pub rows_scanned: u64,
    pub rows_recompressed: u64,
    pub raw_bytes_before: u64,
    pub raw_bytes_after: u64,
    pub storage_bytes_before: u64,
    pub storage_bytes_after: u64,
    pub target_dict_id: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub audit_seq: i64,
    pub occurred_at: String,
    pub actor_type: String,
    pub actor_id: String,
    pub actor_handle: String,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub outcome: String,
    pub detail_json: String,
}

#[derive(Debug, Clone)]
pub struct DisabledUser {
    pub had_login: bool,
    pub tokens_revoked: u64,
    pub made_for_others: Vec<TokenSummary>,
    pub same_name_in: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EnabledUser {
    pub has_login: bool,
    pub team_ids: Vec<String>,
}

pub(crate) struct Person {
    pub has_login: bool,
    pub team_ids: Vec<String>,
    pub same_name_in: Vec<String>,
}

// why: a login's name is unique on the server, but a name that only has tokens can be someone else in each team
pub(crate) fn person_in_one_team(
    handle: &str,
    login_teams: Option<Vec<(String, String)>>,
    token_teams: Vec<(String, String)>,
    wanted: Option<&str>,
) -> Result<Person, StoreError> {
    let mut people: Vec<(bool, Vec<(String, String)>)> = Vec::new();
    let has_login = login_teams.is_some();
    let login_teams = login_teams.unwrap_or_default();
    let others = token_teams.into_iter().filter(|t| !login_teams.contains(t));
    let others: Vec<_> = others.map(|t| (false, vec![t])).collect();
    if has_login {
        people.push((true, login_teams));
    }
    people.extend(others);
    if wanted.is_none() && people.len() > 1 {
        let teams: Vec<&str> = people
            .iter()
            .flat_map(|(_, teams)| teams.iter().map(|(_, slug)| slug.as_str()))
            .collect();
        return Err(StoreError::Conflict(format!(
            "'{handle}' exists in more than one team ({}) and may be a different person in each. Nothing was changed. Say which one with --team.",
            teams.join(", ")
        )));
    }
    let chosen = people
        .iter()
        .position(|(_, teams)| wanted.is_none_or(|w| teams.iter().any(|(id, _)| id == w)))
        .ok_or_else(|| {
            let place = if wanted.is_some() {
                " in that team"
            } else {
                ""
            };
            StoreError::NotFound(format!("user '{handle}'{place}"))
        })?;
    let (has_login, teams) = people.remove(chosen);
    Ok(Person {
        has_login,
        team_ids: teams.into_iter().map(|(id, _)| id).collect(),
        same_name_in: people
            .into_iter()
            .flat_map(|(_, teams)| teams.into_iter().map(|(_, slug)| slug))
            .collect(),
    })
}

pub(crate) const TEAMS_OF_LOGIN: &str = "
SELECT t.team_id, t.slug FROM teams t JOIN operator_teams ot ON ot.team_id = t.team_id
WHERE ot.operator_id = $1 ORDER BY t.slug";

pub(crate) const TEAMS_WITH_TOKENS_OF: &str = "
SELECT team_id, slug FROM teams
WHERE team_id IN (SELECT team_id FROM tokens WHERE actor_handle = $1) ORDER BY slug";

// why: someone without a login has no row to mark as disabled, so the audit log is what remembers it
pub(crate) const IS_DISABLED: &str = "
SELECT COALESCE(
    (SELECT o.disabled_at IS NOT NULL
     FROM operators o JOIN operator_teams ot ON ot.operator_id = o.operator_id
     WHERE ot.team_id = $1 AND o.handle = $2),
    (SELECT a.action = 'operator.disable' FROM audit_log a
     WHERE a.target_type = 'person' AND a.target_id = $3
     ORDER BY a.audit_seq DESC LIMIT 1),
    FALSE)";

// why: the maker was checked before this change began, and may have been disabled since
pub(crate) const LOGIN_STILL_WORKS: &str =
    "SELECT disabled_at IS NULL FROM operators WHERE operator_id = $1";
pub(crate) const TOKEN_STILL_WORKS: &str =
    "SELECT revoked_at IS NULL FROM tokens WHERE token_id = $1";

pub(crate) fn login_changed() -> StoreError {
    StoreError::Unauthorized("the login was disabled or got a new password while signing in".into())
}

pub(crate) fn maker_is_disabled(maker: &CallerContext) -> StoreError {
    StoreError::Unauthorized(format!(
        "@{} may no longer make tokens: the login is disabled or the token is revoked",
        maker.actor_handle
    ))
}

pub(crate) fn person_id(team_id: &str, handle: &str) -> String {
    format!("{team_id}/{handle}")
}

pub(crate) fn person_is_disabled(handle: &str) -> StoreError {
    StoreError::Conflict(format!(
        "@{handle} is disabled, so nobody can make a token in this name. To undo that, run `tapekeepd user enable --handle {handle}` on the server."
    ))
}

pub(crate) fn person_is_not_disabled(handle: &str) -> StoreError {
    StoreError::Conflict(format!("'{handle}' is not disabled. Nothing was changed."))
}

pub(crate) fn person_entry(
    action: &str,
    actor: &CallerContext,
    handle: &str,
    login: Option<String>,
    team_ids: &[String],
    tokens_revoked: Option<u64>,
) -> NewAuditEntry {
    let tokens = tokens_revoked
        .map(|n| format!(r#","tokens_revoked":{n}"#))
        .unwrap_or_default();
    let (target_type, target_id) = match login {
        Some(id) => ("operator", id),
        None => ("person", person_id(&team_ids.join(","), handle)),
    };
    NewAuditEntry {
        actor_type: actor.actor_type.clone(),
        actor_id: actor.actor_id.clone(),
        actor_handle: actor.actor_handle.clone(),
        action: action.into(),
        target_type: Some(target_type.into()),
        target_id: Some(target_id),
        outcome: "allow".into(),
        detail_json: format!(r#"{{"handle":"{handle}"{tokens}}}"#),
    }
}

pub(crate) fn may_revoke(
    actor: &CallerContext,
    token_repos: Option<String>,
) -> Result<(), StoreError> {
    let Some(allowed) = &actor.allowed_repos else {
        return Ok(());
    };
    let inside = repo_limit(token_repos)
        .is_some_and(|repos| !repos.is_empty() && repos.iter().all(|r| allowed.contains(r)));
    if inside {
        return Ok(());
    }
    Err(StoreError::Forbidden(format!(
        "this admin token is limited to {}, so it can revoke only tokens with the same limit",
        allowed.join(", ")
    )))
}

pub(crate) fn revoked_with_maker(
    actor: &CallerContext,
    token: &TokenSummary,
    maker: &str,
) -> NewAuditEntry {
    NewAuditEntry {
        actor_type: actor.actor_type.clone(),
        actor_id: actor.actor_id.clone(),
        actor_handle: actor.actor_handle.clone(),
        action: "token.revoke".into(),
        target_type: Some("token".into()),
        target_id: Some(token.token_id.clone()),
        outcome: "allow".into(),
        detail_json: serde_json::json!({"made_by": maker}).to_string(),
    }
}

// why: an admin may not open private sessions, and a reading token in a member's name would open that member's
pub(crate) fn may_make_token(
    maker: &CallerContext,
    handle: &str,
    scope: TokenScope,
) -> Result<(), StoreError> {
    let own = maker.actor_handle.trim().to_ascii_lowercase();
    if scope == TokenScope::Ingest
        || maker.role == OperatorRole::Owner
        || runs_on_the_server_itself(maker)
        || own == handle
    {
        return Ok(());
    }
    Err(StoreError::Forbidden(format!(
        "Admins can make {} tokens only in their own name (@{own}). For @{handle}, an owner can make it in the console, or someone can run `tapekeepd token mint` on the server. Upload tokens (ingest) you can make for anyone.",
        scope.as_str()
    )))
}

pub(crate) fn server_start() -> CallerContext {
    CallerContext {
        workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
        actor_type: "system".into(),
        actor_id: "server-start".into(),
        actor_handle: "tapekeepd".into(),
        role: OperatorRole::Owner,
        team_ids: Vec::new(),
        token_id: None,
        token_scope: None,
        allowed_repos: None,
    }
}

pub(crate) const TOKENS_MADE_IN_OTHER_NAMES: &str = "
WITH RECURSIVE made(token_id, maker) AS (
    SELECT t.token_id, a.actor_handle
    FROM audit_log a
    JOIN tokens t ON t.token_id = a.target_id
    LEFT JOIN operators o ON o.operator_id = a.actor_id
    WHERE a.action = 'token.mint' AND t.scope <> 'ingest'
      AND LOWER(a.actor_handle) <> t.actor_handle
      AND (a.actor_type = 'token'
           OR (a.actor_type = 'operator' AND COALESCE(o.role, '') <> 'owner'))
    UNION
    SELECT t.token_id, a.actor_handle
    FROM made m
    JOIN audit_log a ON a.actor_id = m.token_id
    JOIN tokens t ON t.token_id = a.target_id
    WHERE a.action = 'token.mint' AND a.actor_type = 'token' AND t.scope <> 'ingest'
)
SELECT t.token_id, t.token_prefix, t.owner_operator_id, t.team_id, t.actor_handle, t.scope,
       t.allowed_repos_json, t.created_at, t.expires_at, t.revoked_at, t.last_used_at, m.maker
FROM tokens t JOIN made m ON m.token_id = t.token_id
WHERE t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > $1)
ORDER BY t.created_at DESC";

pub(crate) const WORKING_TOKENS_MADE_BY: &str = "
WITH RECURSIVE made(token_id) AS (
    SELECT target_id FROM audit_log
    WHERE action = 'token.mint' AND actor_type <> 'system' AND LOWER(actor_handle) = $1
    UNION
    SELECT a.target_id FROM audit_log a JOIN made m ON a.actor_id = m.token_id
    WHERE a.action = 'token.mint' AND a.actor_type = 'token'
)
SELECT t.token_id, t.token_prefix, t.owner_operator_id, t.team_id, t.actor_handle, t.scope,
       t.allowed_repos_json, t.created_at, t.expires_at, t.revoked_at, t.last_used_at
FROM tokens t JOIN made m ON m.token_id = t.token_id
WHERE t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > $2)
ORDER BY t.created_at DESC";

#[derive(Debug, Clone)]
pub struct NewAuditEntry {
    pub actor_type: String,
    pub actor_id: String,
    pub actor_handle: String,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub outcome: String,
    pub detail_json: String,
}

#[derive(Debug, Clone)]
pub struct NewTokenParams<'a> {
    pub token_id: &'a str,
    pub token_hash: &'a [u8],
    pub token_prefix: &'a str,
    pub owner_operator_id: &'a str,
    pub team_id: &'a str,
    pub actor_handle: &'a str,
    pub scope: TokenScope,
    pub allowed_repos: Option<&'a [String]>,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
pub struct StoppedToken {
    pub token_id: String,
    pub actor_handle: String,
}

#[async_trait]
pub trait ArchiveStore: ObservabilityStore {
    async fn ensure_team(
        &self,
        slug: &str,
        display_name: &str,
        default_vis: Visibility,
    ) -> Result<TeamRecord, StoreError>;

    async fn list_teams(&self) -> Result<Vec<TeamRecord>, StoreError>;

    async fn create_operator(
        &self,
        handle: &str,
        password_hash: &str,
        role: OperatorRole,
        team_id: &str,
    ) -> Result<OperatorRecord, StoreError>;

    async fn find_operator_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<OperatorRecord>, StoreError>;

    async fn list_operators(
        &self,
        caller: Option<&CallerContext>,
    ) -> Result<Vec<OperatorRecord>, StoreError>;

    async fn reset_operator_password(
        &self,
        handle: &str,
        new_password_hash: &str,
        actor: &CallerContext,
    ) -> Result<(), StoreError>;

    async fn disable_operator(
        &self,
        handle: &str,
        team_id: Option<&str>,
        also_made_for_others: bool,
        actor: &CallerContext,
    ) -> Result<DisabledUser, StoreError>;

    async fn enable_operator(
        &self,
        handle: &str,
        team_id: Option<&str>,
        actor: &CallerContext,
    ) -> Result<EnabledUser, StoreError>;

    async fn create_operator_session(
        &self,
        login: &OperatorRecord,
        session_hash: &[u8],
        expires_at: DateTime<Utc>,
        ip_prefix: &str,
    ) -> Result<(), StoreError>;

    async fn verify_operator_session(
        &self,
        session_hash: &[u8],
    ) -> Result<Option<CallerContext>, StoreError>;

    async fn revoke_operator_session(&self, session_hash: &[u8]) -> Result<(), StoreError>;

    async fn revoke_tokens_made_in_other_names(&self) -> Result<Vec<TokenSummary>, StoreError>;

    async fn insert_token(
        &self,
        params: NewTokenParams<'_>,
        actor: &CallerContext,
    ) -> Result<TokenSummary, StoreError>;

    async fn list_tokens(&self, caller: &CallerContext) -> Result<Vec<TokenSummary>, StoreError>;

    async fn verify_bearer_token(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<CallerContext>, StoreError>;

    // why: the audit log names the person behind a token that stopped working
    async fn find_stopped_token(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<StoppedToken>, StoreError>;

    async fn revoke_token(&self, token_id: &str, actor: &CallerContext) -> Result<(), StoreError>;

    async fn ingest_batch(
        &self,
        token_hash: &[u8],
        batch_idempotency_key: &str,
        batch: &BatchEnvelope,
    ) -> Result<IngestAck, StoreError>;

    async fn list_sessions(
        &self,
        caller: &CallerContext,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, StoreError>;

    async fn get_session_page(
        &self,
        caller: &CallerContext,
        session_uid: &str,
        include_raw: bool,
        event_limit: u32,
        start: PageStart<'_>,
    ) -> Result<SessionDetail, StoreError>;

    async fn get_session_detail(
        &self,
        caller: &CallerContext,
        session_uid: &str,
        include_raw: bool,
        event_limit: u32,
        event_offset: u32,
    ) -> Result<SessionDetail, StoreError> {
        let start = PageStart::Offset(event_offset);
        self.get_session_page(caller, session_uid, include_raw, event_limit, start)
            .await
    }

    async fn top_failures(
        &self,
        caller: &CallerContext,
        repo_slug: Option<&str>,
        harness: Option<&str>,
        limit: u32,
    ) -> Result<Vec<FailureAggregate>, StoreError>;

    async fn archive_stats(&self, caller: &CallerContext) -> Result<ArchiveStats, StoreError>;

    async fn session_counts(
        &self,
        caller: &CallerContext,
        query: Option<&str>,
    ) -> Result<SessionCounts, StoreError>;

    async fn families(
        &self,
        caller: &CallerContext,
        session_uids: &[String],
    ) -> Result<HashMap<String, Family>, StoreError>;

    async fn append_audit(&self, entry: NewAuditEntry) -> Result<i64, StoreError>;

    async fn list_audit(
        &self,
        caller: &CallerContext,
        limit: u32,
    ) -> Result<Vec<AuditEntry>, StoreError>;

    async fn health_check(&self) -> Result<(), StoreError>;

    async fn diagnostics(&self) -> Result<StorageDiagnostics, StoreError>;

    async fn compact(&self) -> Result<CompactReport, StoreError>;
}

// why: an offset walks past every earlier event again, so later pages of a long session take ever longer
#[derive(Clone, Copy, Debug)]
pub enum PageStart<'a> {
    Offset(u32),
    After(&'a str),
}

impl<'a> PageStart<'a> {
    pub fn after_last(events: &'a [StoredEvent]) -> Self {
        events
            .last()
            .map_or(Self::Offset(0), |e| Self::After(&e.event_uid))
    }
}

pub(crate) fn unknown_start(event_uid: &str) -> StoreError {
    StoreError::NotFound(format!("event '{event_uid}' in this session"))
}

// why: the store returns at most one page per call, so without a cap this reads page after page
pub async fn load_session(
    store: &dyn ArchiveStore,
    caller: &CallerContext,
    session_uid: &str,
    include_raw: bool,
    start: PageStart<'_>,
    max_events: Option<u32>,
) -> Result<SessionDetail, StoreError> {
    let wanted = max_events.unwrap_or(u32::MAX);
    let first = wanted.min(MAX_EVENTS_PER_PAGE);
    let mut detail = store
        .get_session_page(caller, session_uid, include_raw, first, start)
        .await?;
    let mut loaded = page_len(&detail.events);
    let mut last_page_full = loaded == first;
    while last_page_full && loaded < wanted {
        let ask = (wanted - loaded).min(MAX_EVENTS_PER_PAGE);
        let page = store
            .get_session_page(
                caller,
                session_uid,
                include_raw,
                ask,
                PageStart::after_last(&detail.events),
            )
            .await?;
        let got = page_len(&page.events);
        detail.events.extend(page.events);
        loaded += got;
        last_page_full = got == ask;
    }
    Ok(detail)
}

// why: `max_sessions` replaces `filter.limit`, which the store caps at one page
pub async fn load_session_list(
    store: &dyn ArchiveStore,
    caller: &CallerContext,
    filter: &SessionFilter,
    max_sessions: Option<u32>,
) -> Result<Vec<SessionSummary>, StoreError> {
    let wanted = max_sessions.map_or(usize::MAX, |n| n as usize);
    let mut page_filter = filter.clone();
    page_filter.limit = MAX_SESSIONS_PER_PAGE;
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<SessionSummary> = Vec::new();
    loop {
        let page = store.list_sessions(caller, &page_filter).await?;
        let got = page_len(&page);
        // why: a session that arrives between two pages moves the rest down, so the next page can repeat one
        out.extend(
            page.into_iter()
                .filter(|s| seen.insert(s.session_uid.clone())),
        );
        if got < MAX_SESSIONS_PER_PAGE || out.len() >= wanted {
            out.truncate(wanted);
            return Ok(out);
        }
        page_filter.offset = page_filter.offset.saturating_add(got);
    }
}

pub async fn with_families(
    store: &dyn ArchiveStore,
    caller: &CallerContext,
    sessions: Vec<SessionSummary>,
) -> Result<Vec<ListedSession>, StoreError> {
    let uids: Vec<String> = sessions.iter().map(|s| s.session_uid.clone()).collect();
    let mut families = store.families(caller, &uids).await?;
    Ok(sessions
        .into_iter()
        .map(|session| ListedSession {
            family: families.remove(&session.session_uid).unwrap_or_default(),
            session,
        })
        .collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionFamily {
    pub parents: Vec<SessionName>,
    pub sub_agents: Vec<ListedSession>,
    pub forks: Vec<SessionSummary>,
}

pub async fn load_family(
    store: &dyn ArchiveStore,
    caller: &CallerContext,
    session_uid: &str,
    max_sessions: u32,
) -> Result<SessionFamily, StoreError> {
    let uid = session_uid.to_string();
    let own = store.families(caller, std::slice::from_ref(&uid)).await?;
    let below = SessionFilter {
        under: Some(uid.clone()),
        ..SessionFilter::default()
    };
    let forks = SessionFilter {
        forks_of: Some(uid),
        ..SessionFilter::default()
    };
    let sub_agents = load_session_list(store, caller, &below, Some(max_sessions)).await?;
    Ok(SessionFamily {
        parents: own.into_values().next().map_or(vec![], |f| f.parents),
        sub_agents: with_families(store, caller, sub_agents).await?,
        forks: load_session_list(store, caller, &forks, Some(max_sessions)).await?,
    })
}

// why: every request checks its token, and one write a minute is enough for a date
fn last_used_is_stale_before(now: DateTime<Utc>) -> String {
    (now - chrono::Duration::minutes(1)).to_rfc3339()
}

fn page_len<T>(page: &[T]) -> u32 {
    u32::try_from(page.len()).unwrap_or(u32::MAX)
}

fn search_words(query: &str) -> impl Iterator<Item = &str> {
    query
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .take(MAX_SEARCH_WORDS)
}

fn is_result_event(ev: &EventRecord) -> bool {
    match ev.event_kind {
        EventKind::ToolResult => true,
        EventKind::Error => ev.role.as_deref() != Some("assistant"),
        _ => false,
    }
}

fn is_failed(status: ToolStatus) -> bool {
    matches!(
        status,
        ToolStatus::Error | ToolStatus::Timeout | ToolStatus::Denied
    )
}

fn call_id(tc: &ToolCallRecord) -> Option<&str> {
    tc.call_id.as_deref().filter(|id| !id.is_empty())
}

struct SameCall {
    rows: i64,
    failed_rows: i64,
    call_name: Option<String>,
}

impl SameCall {
    // why: the smaller name wins, so the order in which rows arrive cannot change the outcome
    fn name_for_results(self, new_call: &str) -> String {
        match self.call_name {
            Some(known) if known.as_str() < new_call => known,
            _ => new_call.to_string(),
        }
    }
}

fn count_increments(
    ev: &EventRecord,
    tc: &ToolCallRecord,
    earlier: Option<&SameCall>,
) -> (i64, i64) {
    let new_call = match earlier {
        Some(same) => same.rows == 0,
        None => !is_result_event(ev),
    };
    let new_failure = is_failed(tc.status) && earlier.is_none_or(|same| same.failed_rows == 0);
    (i64::from(new_call), i64::from(new_failure))
}

fn usage_increase(stored: [i64; 5], u: &UsageRecord) -> [i64; 5] {
    let new = usage_values(u);
    std::array::from_fn(|i| new[i].saturating_sub(stored[i]).max(0))
}

// why: a few false numbers can add up to more than a column holds, and then nobody can read the archive any more
const MOST_HIDDEN_IN_AN_EVENT: u64 = 1_000_000_000;

fn usage_values(u: &UsageRecord) -> [i64; 5] {
    [
        u.input_tokens,
        u.output_tokens,
        u.cache_read_tokens,
        u.cache_write_tokens,
        u.reasoning_tokens,
    ]
    .map(|n| token_count(Some(n)))
}

const SPAN_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_events_session_spans
    ON events(session_uid, redaction_count, duration_ms, ttft_ms, cost_usd, cost_estimated)";

const DROP_OLD_SPAN_INDEX_SQL: &str = "DROP INDEX IF EXISTS idx_events_session_spans";

// why: copies of one entry arrive in any order, and the largest value is the same whichever comes first
// why: what a tool was charged replaces an estimate, however large that is, and never the other way round
const RAISE_SPAN_SQL: &str = "UPDATE events SET
      duration_ms = CASE WHEN CAST($2 AS BIGINT) IS NULL OR duration_ms >= $2
                         THEN duration_ms ELSE $2 END,
      ttft_ms = CASE WHEN CAST($3 AS BIGINT) IS NULL OR ttft_ms >= $3
                     THEN ttft_ms ELSE $3 END,
      cost_usd = CASE WHEN CAST($4 AS DOUBLE PRECISION) IS NOT NULL
                       AND (cost_usd IS NULL OR (cost_estimated AND NOT CAST($6 AS BOOLEAN))
                            OR (cost_estimated = CAST($6 AS BOOLEAN) AND cost_usd < $4))
                      THEN $4 ELSE cost_usd END,
      cost_estimated = CASE WHEN CAST($4 AS DOUBLE PRECISION) IS NOT NULL
                             AND (cost_usd IS NULL OR (cost_estimated AND NOT CAST($6 AS BOOLEAN)))
                            THEN CAST($6 AS BOOLEAN) ELSE cost_estimated END,
      span_kind = CASE WHEN CAST($5 AS TEXT) IS NULL OR span_kind >= $5
                       THEN span_kind ELSE $5 END
    WHERE event_uid = $1";

// why: several entries can repeat the usage of one reply, and only the entry that holds the stored count may cost something
const RAISE_ESTIMATE_SQL: &str = "UPDATE events SET cost_usd = $2, cost_estimated = TRUE
    WHERE event_uid = (SELECT event_uid FROM usage_tokens WHERE usage_dedup_key = $1)
      AND (cost_usd IS NULL OR (cost_estimated AND cost_usd < $2))";

fn estimated_cost(harness: &str, ev: &EventRecord, tokens: [i64; 5]) -> Option<f64> {
    let usage = ev.usage.as_ref().filter(|_| ev.cost_usd.is_none())?;
    estimate_usage(
        HarnessKind::parse_str(harness)?,
        ev.model.as_deref()?,
        ev.occurred_at,
        tokens,
        &usage.dedup_key,
        &ev.raw_verbatim_json,
    )
}

struct SpanNumbers {
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    cost_usd: Option<f64>,
    cost_estimated: bool,
    span_kind: Option<&'static str>,
}

impl SpanNumbers {
    fn of(ev: &EventRecord) -> Self {
        Self {
            duration_ms: span_millis(ev.duration_ms),
            ttft_ms: span_millis(ev.ttft_ms),
            cost_usd: span_cost(ev.cost_usd),
            cost_estimated: span_cost(ev.cost_usd).is_some() && ev.cost_estimated == Some(true),
            span_kind: span_kind(ev.span_kind.as_deref()),
        }
    }

    fn is_empty(&self) -> bool {
        self.duration_ms.is_none()
            && self.ttft_ms.is_none()
            && self.cost_usd.is_none()
            && self.span_kind.is_none()
    }
}

fn hidden_in(ev: &EventRecord) -> i64 {
    ev.redaction_count.min(MOST_HIDDEN_IN_AN_EVENT) as i64
}

const TOKEN_COLUMNS: [&str; 5] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
];

fn has_false_tokens_sql() -> String {
    let too_many = |c| format!("{c} < 0 OR {c} / {MOST_TOKENS_OF_A_REPLY} > event_count");
    format!("({})", TOKEN_COLUMNS.map(too_many).join(" OR "))
}

fn repair_false_tokens_sql() -> String {
    let is_false = has_false_tokens_sql();
    let true_number = |c| {
        format!("{c} = CASE WHEN {c} BETWEEN 0 AND {MOST_TOKENS_OF_A_REPLY} THEN {c} ELSE 0 END")
    };
    let sum = |c| format!("CAST(COALESCE(SUM({c}), 0) AS BIGINT)");
    format!(
        "UPDATE usage_tokens SET {}
         WHERE session_uid IN (SELECT session_uid FROM sessions WHERE {is_false});
         UPDATE sessions SET ({}) = (
             SELECT {} FROM usage_tokens u WHERE u.session_uid = sessions.session_uid)
         WHERE {is_false};",
        TOKEN_COLUMNS.map(true_number).join(", "),
        TOKEN_COLUMNS.join(", "),
        TOKEN_COLUMNS.map(sum).join(", "),
    )
}

fn name_results_sql(session_uid: &str, call_id: &str, name: &str) -> String {
    format!(
        "UPDATE tool_calls SET tool_name = {name}
         WHERE session_uid = {session_uid} AND call_id = {call_id}
           AND EXISTS (SELECT 1 FROM events e
                       WHERE e.event_uid = tool_calls.event_uid AND {RESULT_EVENT_SQL})"
    )
}

fn repair_tool_counts_sql() -> String {
    let [names, counts] = tool_counts_sql("tool_calls.session_uid", "sessions.session_uid");
    format!("{names}; {counts};")
}

fn tool_counts_sql(session_of_calls: &str, session: &str) -> [String; 2] {
    [
        format!(
            "UPDATE tool_calls SET tool_name = (
             SELECT MIN(c.tool_name) FROM tool_calls c JOIN events e ON e.event_uid = c.event_uid
             WHERE c.session_uid = tool_calls.session_uid AND c.call_id = tool_calls.call_id
               AND NOT {RESULT_EVENT_SQL})
         WHERE call_id <> '' AND tool_calls.session_uid = {session_of_calls}
           AND EXISTS (SELECT 1 FROM events e
                       WHERE e.event_uid = tool_calls.event_uid AND {RESULT_EVENT_SQL})
           AND EXISTS (SELECT 1 FROM tool_calls c JOIN events e ON e.event_uid = c.event_uid
                       WHERE c.session_uid = tool_calls.session_uid
                         AND c.call_id = tool_calls.call_id AND NOT {RESULT_EVENT_SQL})"
        ),
        format!(
            "UPDATE sessions SET (tool_call_count, error_count) = (
             SELECT COUNT(DISTINCT NULLIF(tc.call_id, ''))
                      + COUNT(CASE WHEN COALESCE(tc.call_id, '') = '' AND NOT {RESULT_EVENT_SQL}
                                   THEN 1 END),
                    COUNT(DISTINCT CASE WHEN tc.status IN {FAILED_STATUSES_SQL}
                                        THEN COALESCE(NULLIF(tc.call_id, ''), tc.tool_call_uid) END)
             FROM tool_calls tc JOIN events e ON e.event_uid = tc.event_uid
             WHERE tc.session_uid = sessions.session_uid)
         WHERE sessions.session_uid = {session}"
        ),
    ]
}

struct NewCopy<'a> {
    ev: &'a EventRecord,
    copy: copies::EventCopy,
    raw_zstd: &'a [u8],
    zstd_dict_id: i32,
    batch_key: &'a str,
    team_id: &'a str,
    harness: &'a str,
}

fn event_copy(
    ev: &EventRecord,
    parent: Option<String>,
    occurred_at: &str,
    raw_sha: &[u8],
    raw_len: i64,
) -> copies::EventCopy {
    copies::EventCopy {
        text: ev.text_body.clone(),
        raw_markers: copies::count_markers(&ev.raw_verbatim_json),
        raw_len,
        raw_sha: raw_sha.to_vec(),
        kind: ev.event_kind.as_str().to_string(),
        role: ev.role.clone(),
        model: ev.model.clone(),
        parent,
        seq: ev.seq_num,
        occurred_at: occurred_at.to_string(),
        redactions: hidden_in(ev),
    }
}

// why: the stored size is the limit, since a real output that repeats a line can shrink a thousandfold
fn stored_raw(raw_zstd: &[u8], dict_id: i32, raw_len: i64) -> Result<Vec<u8>, SchemaError> {
    let size = usize::try_from(raw_len).unwrap_or(0);
    let limit = size.min(MAX_BATCH_BYTES);
    let raw = zstd_decompress_with_dict_bounded(raw_zstd, dict_id, limit, usize::MAX)?;
    if raw.len() != size {
        let got = raw.len();
        return Err(SchemaError::Decompress(format!(
            "it has {got} bytes instead of {size}"
        )));
    }
    Ok(raw)
}

fn markers_in_stored_raw(raw_zstd: &[u8], dict_id: i32, raw_len: i64) -> Result<usize, StoreError> {
    let raw = stored_raw(raw_zstd, dict_id, raw_len)?;
    Ok(copies::count_markers(&String::from_utf8_lossy(&raw)))
}

// why: a page or an export that leaves something out without a word looks complete
fn raw_or_reason(
    raw_zstd: &[u8],
    dict_id: i32,
    raw_len: i64,
    sha256: &[u8],
    event_uid: &str,
    text_body: &mut String,
) -> (String, bool) {
    let raw = stored_raw(raw_zstd, dict_id, raw_len).map_err(|e| e.to_string());
    let raw = raw.and_then(|raw| {
        let is_as_saved = sha256.is_empty() || sha256_bytes(&raw) == *sha256;
        let changed = "it is not what was saved (its SHA-256 differs)";
        is_as_saved.then_some(raw).ok_or_else(|| changed.into())
    });
    match raw.and_then(|b| String::from_utf8(b).map_err(|e| e.to_string())) {
        Ok(raw) => (raw, false),
        Err(reason) => {
            let note = format!(
                "Tapekeep could not read the original of this entry ({event_uid}, {raw_len} bytes): {reason}"
            );
            if !text_body.is_empty() {
                text_body.push_str("\n\n");
            }
            text_body.push_str(&format!("[{note}]"));
            let marked = serde_json::json!({ "tapekeep_unreadable": note });
            (marked.to_string(), true)
        }
    }
}

pub fn count_unreadable(events: &[StoredEvent]) -> usize {
    events.iter().filter(|e| e.is_unreadable).count()
}

fn tool_status(stored: &str) -> ToolStatus {
    ToolStatus::parse_str(stored).unwrap_or(ToolStatus::Unknown)
}
