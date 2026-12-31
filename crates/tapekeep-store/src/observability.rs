use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use tapekeep_redact::server_canary_scan;
use tapekeep_schema::collectors::CollectorsStatus;
use tapekeep_schema::observability::{
    ApproveSignalProposal, ApprovedSignalProposal, BackfillRequest, BackfillResult, DatasetItem,
    DatasetSummary, DismissSignalProposal, EvalCompareResponse, EvalRunDetail, EvalRunSummary,
    MAX_SQL_ROWS, NewDataset, NewDatasetItem, NewEvalRun, NewScore, NewSignalProposal,
    NewSignalRule, ProposalStatus, ScoreRecord, SignalHit, SignalPreview, SignalPreviewRequest,
    SignalProposal, SignalRulePatch, SignalRuleWithStats, SignalTestResult, SqlQueryResponse,
};
use tokio::sync::Semaphore;

use crate::db::{Db, Row, Work, args, caller_args, one_row};
use crate::live::{LiveEvents, LiveFeed, SessionOwner};
use crate::sql_guard::{self, CheckedQuery};
use crate::{
    CallerContext, NewHeartbeat, SessionSummary, StoreError, Visibility, backfill, collectors,
    datasets, proposals, scores, signals,
};

const MAX_SQL_AT_ONCE: usize = 3;
const MAX_PREVIEWS_AT_ONCE: usize = 3;

// why: SQLite has no BIGINT or BOOLEAN of its own, but both names are fine there, so both databases share these tables
pub(crate) const TABLES_DDL: &str = "
CREATE TABLE IF NOT EXISTS scores (
    score_uid     TEXT PRIMARY KEY,
    session_uid   TEXT NOT NULL REFERENCES sessions(session_uid),
    event_uid     TEXT,
    team_id       TEXT NOT NULL,
    name          TEXT NOT NULL,
    value_num     DOUBLE PRECISION,
    label         TEXT,
    source        TEXT NOT NULL CHECK (source IN ('human','eval','api')),
    comment       TEXT,
    actor_handle  TEXT NOT NULL,
    created_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_scores_session ON scores(session_uid, score_uid);
CREATE INDEX IF NOT EXISTS idx_scores_team ON scores(team_id, score_uid);

CREATE TABLE IF NOT EXISTS signal_rules (
    signal_id     TEXT PRIMARY KEY,
    team_id       TEXT NOT NULL REFERENCES teams(team_id),
    name          TEXT NOT NULL,
    description   TEXT NOT NULL,
    mode          TEXT NOT NULL CHECK (mode IN ('deterministic','llm')),
    rule_json     TEXT NOT NULL,
    severity      TEXT NOT NULL CHECK (severity IN ('high','medium','info')),
    enabled       BOOLEAN NOT NULL,
    is_builtin    BOOLEAN NOT NULL,
    webhook_url   TEXT,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    UNIQUE (team_id, name)
);

CREATE TABLE IF NOT EXISTS signal_hits (
    hit_uid       TEXT PRIMARY KEY,
    signal_id     TEXT NOT NULL REFERENCES signal_rules(signal_id),
    session_uid   TEXT NOT NULL REFERENCES sessions(session_uid),
    team_id       TEXT NOT NULL,
    anchor        TEXT NOT NULL,
    event_uid     TEXT,
    reason        TEXT NOT NULL,
    detail_json   TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    UNIQUE (signal_id, session_uid, anchor)
);
CREATE INDEX IF NOT EXISTS idx_signal_hits_session ON signal_hits(session_uid);
CREATE INDEX IF NOT EXISTS idx_signal_hits_newest ON signal_hits(team_id, created_at);

CREATE TABLE IF NOT EXISTS datasets (
    dataset_id    TEXT PRIMARY KEY,
    team_id       TEXT NOT NULL REFERENCES teams(team_id),
    name          TEXT NOT NULL,
    description   TEXT NOT NULL,
    repos_json    TEXT,
    actor_handle  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    UNIQUE (team_id, name)
);

CREATE TABLE IF NOT EXISTS dataset_items (
    item_uid            TEXT PRIMARY KEY,
    dataset_id          TEXT NOT NULL REFERENCES datasets(dataset_id),
    team_id             TEXT NOT NULL,
    source_session_uid  TEXT,
    source_event_uid    TEXT,
    repos_json          TEXT,
    title               TEXT NOT NULL,
    input_json          TEXT NOT NULL,
    expected_json       TEXT NOT NULL,
    metadata_json       TEXT NOT NULL,
    actor_handle        TEXT NOT NULL,
    created_at          TEXT NOT NULL,
    deleted_at          TEXT
);
CREATE INDEX IF NOT EXISTS idx_dataset_items_dataset ON dataset_items(dataset_id, item_uid);

CREATE TABLE IF NOT EXISTS eval_runs (
    run_uid           TEXT PRIMARY KEY,
    dataset_id        TEXT NOT NULL REFERENCES datasets(dataset_id),
    team_id           TEXT NOT NULL,
    name              TEXT NOT NULL,
    git_sha           TEXT,
    model             TEXT,
    baseline_run_uid  TEXT,
    repos_json        TEXT,
    total_cases       BIGINT NOT NULL,
    passed_cases      BIGINT NOT NULL,
    p95_ms            BIGINT,
    total_cost_usd    DOUBLE PRECISION,
    actor_handle      TEXT NOT NULL,
    created_at        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_eval_runs_dataset ON eval_runs(dataset_id, run_uid);
CREATE INDEX IF NOT EXISTS idx_eval_runs_team ON eval_runs(team_id, run_uid);

CREATE TABLE IF NOT EXISTS eval_results (
    run_uid      TEXT NOT NULL REFERENCES eval_runs(run_uid),
    item_uid     TEXT NOT NULL REFERENCES dataset_items(item_uid),
    output_json  TEXT NOT NULL,
    passed       BOOLEAN NOT NULL,
    score_num    DOUBLE PRECISION,
    latency_ms   BIGINT,
    cost_usd     DOUBLE PRECISION,
    error_text   TEXT,
    PRIMARY KEY (run_uid, item_uid)
);

CREATE TABLE IF NOT EXISTS collector_heartbeats (
    team_id            TEXT NOT NULL REFERENCES teams(team_id),
    actor_handle       TEXT NOT NULL,
    client_id          TEXT NOT NULL,
    status             TEXT NOT NULL CHECK (status IN ('active','stopped')),
    collector_version  TEXT,
    last_seen_at       TEXT NOT NULL,
    last_upload_at     TEXT,
    PRIMARY KEY (team_id, actor_handle, client_id)
);

CREATE TABLE IF NOT EXISTS signal_proposals (
    proposal_id            TEXT PRIMARY KEY,
    team_id                TEXT NOT NULL REFERENCES teams(team_id),
    name                   TEXT NOT NULL,
    description            TEXT NOT NULL,
    mode                   TEXT NOT NULL CHECK (mode IN ('deterministic','llm')),
    rule_json              TEXT NOT NULL,
    severity               TEXT NOT NULL CHECK (severity IN ('high','medium','info')),
    rationale              TEXT NOT NULL,
    sample_sessions_json   TEXT NOT NULL,
    preview_matched_count  BIGINT NOT NULL,
    preview_scanned_count  BIGINT NOT NULL,
    proposed_by_actor      TEXT NOT NULL,
    proposed_by_source     TEXT NOT NULL CHECK (proposed_by_source IN ('mcp','cli','api')),
    status                 TEXT NOT NULL CHECK (status IN ('pending','approved','dismissed')),
    reviewed_by_actor      TEXT,
    review_note            TEXT,
    created_signal_id      TEXT,
    created_at             TEXT NOT NULL,
    reviewed_at            TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_signal_proposals_pending
    ON signal_proposals(team_id, name) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS idx_signal_proposals_newest
    ON signal_proposals(team_id, status, created_at);
";

// why: hits of this rule are leaked keys. A row whose two times differ was changed by somebody, and stays as it is
pub(crate) const RAISE_SECRET_SEVERITY_SQL: &str = "
UPDATE signal_rules SET severity = 'high'
WHERE name = 'secret-in-prompt' AND is_builtin AND severity = 'info' AND updated_at = created_at;
";

#[derive(Debug, Clone, Default)]
pub struct SignalHitFilter {
    pub signal: Option<String>,
    pub session_uid: Option<String>,
    pub limit: u32,
}

pub const MAX_LISTED: u32 = 500;
pub const MAX_ITEMS_PER_PAGE: u32 = 1000;

#[async_trait]
pub trait ObservabilityStore: Send + Sync {
    fn live_events(&self) -> Option<LiveEvents>;
    fn end_live_events(&self);

    async fn create_score(
        &self,
        caller: &CallerContext,
        score: NewScore,
    ) -> Result<ScoreRecord, StoreError>;
    async fn session_scores(
        &self,
        caller: &CallerContext,
        session_uid: &str,
    ) -> Result<Vec<ScoreRecord>, StoreError>;
    async fn delete_score(&self, caller: &CallerContext, score_uid: &str)
    -> Result<(), StoreError>;

    async fn list_signal_rules(
        &self,
        caller: &CallerContext,
    ) -> Result<Vec<SignalRuleWithStats>, StoreError>;
    async fn create_signal_rule(
        &self,
        caller: &CallerContext,
        rule: NewSignalRule,
    ) -> Result<SignalRuleWithStats, StoreError>;
    async fn update_signal_rule(
        &self,
        caller: &CallerContext,
        id_or_name: &str,
        patch: SignalRulePatch,
    ) -> Result<SignalRuleWithStats, StoreError>;
    async fn delete_signal_rule(
        &self,
        caller: &CallerContext,
        id_or_name: &str,
    ) -> Result<String, StoreError>;
    async fn list_signal_hits(
        &self,
        caller: &CallerContext,
        filter: SignalHitFilter,
    ) -> Result<Vec<SignalHit>, StoreError>;
    async fn test_signal_rule(
        &self,
        caller: &CallerContext,
        id_or_name: &str,
    ) -> Result<SignalTestResult, StoreError>;
    async fn preview_signal(
        &self,
        caller: &CallerContext,
        asked: SignalPreviewRequest,
    ) -> Result<SignalPreview, StoreError>;
    async fn backfill_signals(
        &self,
        caller: &CallerContext,
        asked: BackfillRequest,
    ) -> Result<BackfillResult, StoreError>;

    async fn propose_signal(
        &self,
        caller: &CallerContext,
        proposal: NewSignalProposal,
    ) -> Result<SignalProposal, StoreError>;
    async fn list_signal_proposals(
        &self,
        caller: &CallerContext,
        status: Option<ProposalStatus>,
        limit: u32,
    ) -> Result<Vec<SignalProposal>, StoreError>;
    async fn approve_signal_proposal(
        &self,
        caller: &CallerContext,
        proposal_id: &str,
        edits: ApproveSignalProposal,
    ) -> Result<ApprovedSignalProposal, StoreError>;
    async fn dismiss_signal_proposal(
        &self,
        caller: &CallerContext,
        proposal_id: &str,
        why: DismissSignalProposal,
    ) -> Result<SignalProposal, StoreError>;

    async fn note_heartbeat(
        &self,
        caller: &CallerContext,
        beat: NewHeartbeat,
    ) -> Result<(), StoreError>;
    async fn collectors_status(
        &self,
        caller: &CallerContext,
    ) -> Result<CollectorsStatus, StoreError>;

    async fn list_datasets(
        &self,
        caller: &CallerContext,
    ) -> Result<Vec<DatasetSummary>, StoreError>;
    async fn create_dataset(
        &self,
        caller: &CallerContext,
        dataset: NewDataset,
    ) -> Result<DatasetSummary, StoreError>;
    async fn list_dataset_items(
        &self,
        caller: &CallerContext,
        dataset: &str,
        limit: u32,
        after: Option<&str>,
    ) -> Result<Vec<DatasetItem>, StoreError>;
    async fn add_dataset_item(
        &self,
        caller: &CallerContext,
        dataset: &str,
        item: NewDatasetItem,
    ) -> Result<DatasetItem, StoreError>;
    async fn delete_dataset_item(
        &self,
        caller: &CallerContext,
        dataset: &str,
        item_uid: &str,
    ) -> Result<(), StoreError>;

    async fn list_eval_runs(
        &self,
        caller: &CallerContext,
        dataset: Option<&str>,
        limit: u32,
    ) -> Result<Vec<EvalRunSummary>, StoreError>;
    async fn create_eval_run(
        &self,
        caller: &CallerContext,
        run: NewEvalRun,
    ) -> Result<EvalRunDetail, StoreError>;
    async fn eval_run(
        &self,
        caller: &CallerContext,
        run_uid: &str,
    ) -> Result<EvalRunDetail, StoreError>;
    async fn compare_eval_runs(
        &self,
        caller: &CallerContext,
        baseline: &str,
        candidate: &str,
    ) -> Result<EvalCompareResponse, StoreError>;

    async fn query_sql(
        &self,
        caller: &CallerContext,
        sql: &str,
        limit: u32,
    ) -> Result<SqlQueryResponse, StoreError>;
}

#[derive(Clone)]
pub(crate) struct Observer {
    pub(crate) feed: LiveFeed,
    pub(crate) sql_slots: Arc<Semaphore>,
    pub(crate) backfill_slot: Arc<Semaphore>,
    pub(crate) preview_slots: Arc<Semaphore>,
}

impl Default for Observer {
    fn default() -> Self {
        Self {
            feed: LiveFeed::default(),
            sql_slots: Arc::new(Semaphore::new(MAX_SQL_AT_ONCE)),
            backfill_slot: Arc::new(Semaphore::new(1)),
            preview_slots: Arc::new(Semaphore::new(MAX_PREVIEWS_AT_ONCE)),
        }
    }
}

// why: what the two databases do differently. Everything else is written once, below
#[async_trait]
pub(crate) trait Backend: Send + Sync {
    fn observer(&self) -> &Observer;

    async fn change<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn Db) -> Work<'a, T> + Send + 'static;

    async fn look<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn Db) -> Work<'a, T> + Send + 'static;

    async fn run_query(
        &self,
        caller: &CallerContext,
        query: CheckedQuery,
        limit: usize,
    ) -> Result<SqlQueryResponse, StoreError>;
}

macro_rules! change {
    ($store:expr, $caller:expr, |$db:ident, $who:ident| $work:expr) => {{
        let caller = $caller.clone();
        $store
            .change(move |$db| {
                Box::pin(async move {
                    let $who = &caller;
                    $work.await
                })
            })
            .await
    }};
}

macro_rules! look {
    ($store:expr, $caller:expr, |$db:ident, $who:ident| $work:expr) => {{
        let caller = $caller.clone();
        $store
            .look(move |$db| {
                Box::pin(async move {
                    let $who = &caller;
                    $work.await
                })
            })
            .await
    }};
}

#[async_trait]
impl<B: Backend> ObservabilityStore for B {
    fn live_events(&self) -> Option<LiveEvents> {
        self.observer().feed.subscribe()
    }

    fn end_live_events(&self) {
        self.observer().feed.end();
    }

    async fn create_score(
        &self,
        caller: &CallerContext,
        score: NewScore,
    ) -> Result<ScoreRecord, StoreError> {
        let (record, event) = change!(self, caller, |db, who| scores::create(db, who, score))?;
        self.observer().feed.publish(vec![event]);
        Ok(record)
    }

    async fn session_scores(
        &self,
        caller: &CallerContext,
        session_uid: &str,
    ) -> Result<Vec<ScoreRecord>, StoreError> {
        let uid = session_uid.to_string();
        let (found, owner) = look!(self, caller, |db, who| scores::of_session(db, who, &uid))?;
        if owner.is_private_to_somebody_else(caller) {
            let uid = session_uid.to_string();
            let detail = serde_json::json!({ "owner": owner.actor_handle, "read": "scores" });
            change!(self, caller, |db, who| audit(
                db,
                who,
                "session.audit_read_private",
                ("session", &uid),
                &detail,
            ))?;
        }
        Ok(found)
    }

    async fn delete_score(
        &self,
        caller: &CallerContext,
        score_uid: &str,
    ) -> Result<(), StoreError> {
        let uid = score_uid.to_string();
        change!(self, caller, |db, who| scores::delete(db, who, &uid))
    }

    async fn list_signal_rules(
        &self,
        caller: &CallerContext,
    ) -> Result<Vec<SignalRuleWithStats>, StoreError> {
        look!(self, caller, |db, who| signals::list(db, who, None))
    }

    async fn create_signal_rule(
        &self,
        caller: &CallerContext,
        rule: NewSignalRule,
    ) -> Result<SignalRuleWithStats, StoreError> {
        change!(self, caller, |db, who| signals::create(db, who, rule))
    }

    async fn update_signal_rule(
        &self,
        caller: &CallerContext,
        id_or_name: &str,
        patch: SignalRulePatch,
    ) -> Result<SignalRuleWithStats, StoreError> {
        let id = id_or_name.to_string();
        change!(self, caller, |db, who| signals::update(db, who, &id, patch))
    }

    async fn delete_signal_rule(
        &self,
        caller: &CallerContext,
        id_or_name: &str,
    ) -> Result<String, StoreError> {
        let id = id_or_name.to_string();
        change!(self, caller, |db, who| signals::delete(db, who, &id))
    }

    async fn list_signal_hits(
        &self,
        caller: &CallerContext,
        filter: SignalHitFilter,
    ) -> Result<Vec<SignalHit>, StoreError> {
        look!(self, caller, |db, who| signals::hits(db, who, &filter))
    }

    async fn test_signal_rule(
        &self,
        caller: &CallerContext,
        id_or_name: &str,
    ) -> Result<SignalTestResult, StoreError> {
        let id = id_or_name.to_string();
        look!(self, caller, |db, who| signals::dry_run(db, who, &id))
    }

    async fn preview_signal(
        &self,
        caller: &CallerContext,
        asked: SignalPreviewRequest,
    ) -> Result<SignalPreview, StoreError> {
        let rule = asked.rule_json.clone();
        // why: a preview can read all text of 200 sessions, and uploads and other readers must go on meanwhile
        let slot = self.observer().preview_slots.acquire().await;
        let (preview, reads_private) =
            look!(self, caller, |db, who| signals::preview(db, who, &asked))?;
        drop(slot);
        if reads_private {
            let detail = serde_json::json!({
                "read": "preview",
                "rule_json": short(&rule.to_string(), 1000),
                "matched": preview.matched_count,
            });
            change!(self, caller, |db, who| audit(
                db,
                who,
                "session.audit_read_private",
                ("signal", "preview"),
                &detail,
            ))?;
        }
        Ok(preview)
    }

    async fn propose_signal(
        &self,
        caller: &CallerContext,
        proposal: NewSignalProposal,
    ) -> Result<SignalProposal, StoreError> {
        let slot = self.observer().preview_slots.acquire().await;
        let ready = look!(self, caller, |db, who| proposals::prepare(
            db, who, proposal
        ))?;
        drop(slot);
        change!(self, caller, |db, who| proposals::create(db, who, ready))
    }

    async fn list_signal_proposals(
        &self,
        caller: &CallerContext,
        status: Option<ProposalStatus>,
        limit: u32,
    ) -> Result<Vec<SignalProposal>, StoreError> {
        look!(self, caller, |db, who| proposals::list(
            db, who, status, limit
        ))
    }

    async fn approve_signal_proposal(
        &self,
        caller: &CallerContext,
        proposal_id: &str,
        edits: ApproveSignalProposal,
    ) -> Result<ApprovedSignalProposal, StoreError> {
        let id = proposal_id.to_string();
        change!(self, caller, |db, who| proposals::approve(
            db, who, &id, edits
        ))
    }

    async fn dismiss_signal_proposal(
        &self,
        caller: &CallerContext,
        proposal_id: &str,
        why: DismissSignalProposal,
    ) -> Result<SignalProposal, StoreError> {
        let id = proposal_id.to_string();
        change!(self, caller, |db, who| proposals::dismiss(
            db, who, &id, why
        ))
    }

    async fn backfill_signals(
        &self,
        caller: &CallerContext,
        asked: BackfillRequest,
    ) -> Result<BackfillResult, StoreError> {
        let Ok(_slot) = self.observer().backfill_slot.try_acquire() else {
            return Err(StoreError::Conflict(
                "a backfill is running already. Wait until it is done".into(),
            ));
        };
        let plan = look!(self, caller, |db, who| backfill::plan(db, who, asked))?;
        let mut done = plan.nothing_yet();
        let plan = Arc::new(plan);
        // why: uploads wait while a change is under way, so a long history is worked through in short ones
        for part in 0..plan.parts() {
            let plan = Arc::clone(&plan);
            let more = change!(self, caller, |db, who| backfill::part(db, who, &plan, part))?;
            done.sessions_scanned += more.sessions_scanned;
            done.hits_added += more.hits_added;
            done.costs_estimated += more.costs_estimated;
        }
        let told = done.clone();
        change!(self, caller, |db, who| backfill::note(
            db, who, &plan, &told
        ))?;
        Ok(done)
    }

    async fn note_heartbeat(
        &self,
        caller: &CallerContext,
        beat: NewHeartbeat,
    ) -> Result<(), StoreError> {
        change!(self, caller, |db, who| collectors::note(db, who, beat))
    }

    async fn collectors_status(
        &self,
        caller: &CallerContext,
    ) -> Result<CollectorsStatus, StoreError> {
        look!(self, caller, |db, who| collectors::status(db, who))
    }

    async fn list_datasets(
        &self,
        caller: &CallerContext,
    ) -> Result<Vec<DatasetSummary>, StoreError> {
        look!(self, caller, |db, who| datasets::list(db, who, None))
    }

    async fn create_dataset(
        &self,
        caller: &CallerContext,
        dataset: NewDataset,
    ) -> Result<DatasetSummary, StoreError> {
        change!(self, caller, |db, who| datasets::create(db, who, dataset))
    }

    async fn list_dataset_items(
        &self,
        caller: &CallerContext,
        dataset: &str,
        limit: u32,
        after: Option<&str>,
    ) -> Result<Vec<DatasetItem>, StoreError> {
        let (dataset, after) = (dataset.to_string(), after.map(str::to_string));
        look!(self, caller, |db, who| datasets::items(
            db, who, &dataset, limit, after
        ))
    }

    async fn add_dataset_item(
        &self,
        caller: &CallerContext,
        dataset: &str,
        item: NewDatasetItem,
    ) -> Result<DatasetItem, StoreError> {
        let dataset = dataset.to_string();
        change!(self, caller, |db, who| datasets::add_item(
            db, who, &dataset, item
        ))
    }

    async fn delete_dataset_item(
        &self,
        caller: &CallerContext,
        dataset: &str,
        item_uid: &str,
    ) -> Result<(), StoreError> {
        let (dataset, item) = (dataset.to_string(), item_uid.to_string());
        change!(self, caller, |db, who| datasets::delete_item(
            db, who, &dataset, &item
        ))
    }

    async fn list_eval_runs(
        &self,
        caller: &CallerContext,
        dataset: Option<&str>,
        limit: u32,
    ) -> Result<Vec<EvalRunSummary>, StoreError> {
        let dataset = dataset.map(str::to_string);
        look!(self, caller, |db, who| datasets::runs(
            db,
            who,
            dataset.as_deref(),
            limit
        ))
    }

    async fn create_eval_run(
        &self,
        caller: &CallerContext,
        run: NewEvalRun,
    ) -> Result<EvalRunDetail, StoreError> {
        change!(self, caller, |db, who| datasets::create_run(db, who, run))
    }

    async fn eval_run(
        &self,
        caller: &CallerContext,
        run_uid: &str,
    ) -> Result<EvalRunDetail, StoreError> {
        let uid = run_uid.to_string();
        look!(self, caller, |db, who| datasets::run_detail(db, who, &uid))
    }

    async fn compare_eval_runs(
        &self,
        caller: &CallerContext,
        baseline: &str,
        candidate: &str,
    ) -> Result<EvalCompareResponse, StoreError> {
        let (baseline, candidate) = (baseline.to_string(), candidate.to_string());
        look!(self, caller, |db, who| datasets::compare(
            db, who, &baseline, &candidate
        ))
    }

    async fn query_sql(
        &self,
        caller: &CallerContext,
        sql: &str,
        limit: u32,
    ) -> Result<SqlQueryResponse, StoreError> {
        let checked = sql_guard::check(sql);
        let limit = usize::try_from(limit.clamp(1, MAX_SQL_ROWS)).unwrap_or(1);
        let slot = self.observer().sql_slots.acquire().await;
        let answer = match checked {
            Ok(query) => self.run_query(caller, query, limit).await,
            Err(refused) => Err(refused),
        };
        drop(slot);
        let (outcome, detail) = match (&answer, server_canary_scan(sql)) {
            // why: an error message can repeat a part of the query
            (_, Some(kind)) => (
                if answer.is_ok() { "allow" } else { "error" },
                serde_json::json!({ "sql": format!("(left out: it holds a secret, {kind})") }),
            ),
            (Ok(found), None) => (
                "allow",
                serde_json::json!({ "rows": found.row_count, "sql": short(sql, 1000) }),
            ),
            (Err(e), None) => (
                "error",
                serde_json::json!({ "error": short(&e.to_string(), 300), "sql": short(sql, 1000) }),
            ),
        };
        change!(self, caller, |db, who| audit_outcome(
            db,
            who,
            "sql.query",
            ("archive", "views"),
            outcome,
            &detail,
        ))?;
        answer
    }
}

pub(crate) fn short(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

pub(crate) fn bad_input(message: impl Into<String>) -> StoreError {
    StoreError::InvalidInput(message.into())
}

pub(crate) async fn audit(
    db: &dyn Db,
    caller: &CallerContext,
    action: &str,
    target: (&str, &str),
    detail: &serde_json::Value,
) -> Result<(), StoreError> {
    audit_outcome(db, caller, action, target, "allow", detail).await
}

async fn audit_outcome(
    db: &dyn Db,
    caller: &CallerContext,
    action: &str,
    (target_type, target_id): (&str, &str),
    outcome: &str,
    detail: &serde_json::Value,
) -> Result<(), StoreError> {
    db.run(
        "INSERT INTO audit_log
         (occurred_at, actor_type, actor_id, actor_handle, action, target_type, target_id,
          outcome, detail_json)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        &args![
            Utc::now().to_rfc3339(),
            &caller.actor_type,
            &caller.actor_id,
            &caller.actor_handle,
            action,
            target_type,
            target_id,
            outcome,
            detail.to_string(),
        ],
    )
    .await?;
    Ok(())
}

// why: a team is the owner of whatever is made here, and nobody belongs to more than one
pub(crate) fn team_of(caller: &CallerContext) -> Result<&str, StoreError> {
    caller
        .team_ids
        .first()
        .map(String::as_str)
        .ok_or_else(|| StoreError::Forbidden("this account belongs to no team".into()))
}

pub(crate) fn no_secrets_in<'a>(
    texts: impl IntoIterator<Item = &'a str>,
) -> Result<(), StoreError> {
    match texts.into_iter().find_map(server_canary_scan) {
        Some(kind) => Err(StoreError::RedactionCanaryRejected(kind)),
        None => Ok(()),
    }
}

pub(crate) fn line_of_text(what: &str, text: &str, most: usize) -> Result<String, StoreError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > most || text.chars().any(char::is_control) {
        return Err(bad_input(format!(
            "{what} must be one line of 1 to {most} characters"
        )));
    }
    Ok(text.to_string())
}

pub(crate) fn optional_text(
    what: &str,
    text: Option<String>,
    most: usize,
) -> Result<Option<String>, StoreError> {
    let text = text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    match text {
        Some(t) if t.chars().count() > most || t.contains('\0') => Err(bad_input(format!(
            "{what} may have at most {most} characters"
        ))),
        text => Ok(text),
    }
}

impl SessionOwner {
    pub fn is_private_to_somebody_else(&self, caller: &CallerContext) -> bool {
        self.visibility == Visibility::Private && self.actor_handle != caller.actor_handle
    }

    pub fn from_row(row: &Row, at: usize) -> Self {
        Self {
            team_id: row.text(at),
            actor_handle: row.text(at + 1),
            visibility: Visibility::parse_str(&row.text(at + 2)).unwrap_or(Visibility::Private),
            repo_slug: row.opt_text(at + 3),
        }
    }
}

pub(crate) async fn readable_session(
    db: &dyn Db,
    caller: &CallerContext,
    session_uid: &str,
) -> Result<SessionOwner, StoreError> {
    let sql = format!(
        "SELECT s.team_id, s.actor_handle, s.visibility, s.repo_slug FROM sessions s
         WHERE s.session_uid = $5 AND {}",
        db.who().session("s")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(session_uid.into());
    one_row(db, &sql, &args)
        .await?
        .map(|row| SessionOwner::from_row(&row, 0))
        .ok_or_else(|| crate::no_such_session(session_uid))
}

// why: a fixed number of queries for a whole page, however many sessions it shows
pub(crate) async fn add_measures(
    db: &dyn Db,
    sessions: &mut [SessionSummary],
) -> Result<(), StoreError> {
    if sessions.is_empty() {
        return Ok(());
    }
    let uids: Vec<String> = sessions.iter().map(|s| s.session_uid.clone()).collect();
    let mut at: std::collections::HashMap<String, usize> = uids.iter().cloned().zip(0..).collect();
    let args = args![uids];
    let of_page = if db.who().is_postgres {
        "= ANY($1::TEXT[])"
    } else {
        "IN (SELECT value FROM json_each($1))"
    };
    let spans = db
        .rows(
            &format!(
                "SELECT session_uid, MAX(duration_ms), SUM(cost_usd),
                        MAX(CASE WHEN cost_estimated AND cost_usd IS NOT NULL THEN 1 ELSE 0 END)
                 FROM events
                 WHERE session_uid {of_page} GROUP BY session_uid"
            ),
            &args,
        )
        .await?;
    let averages = db
        .rows(
            &format!(
                "SELECT session_uid, AVG(value_num) FROM scores
                 WHERE session_uid {of_page} AND value_num IS NOT NULL GROUP BY session_uid"
            ),
            &args,
        )
        .await?;
    let badges = signals::badges(db, of_page, &args).await?;
    for ses in sessions.iter_mut() {
        ses.duration_ms = wall_millis(&ses.started_at, &ses.ended_at);
    }
    for row in spans {
        if let Some(ses) = at.get(&row.text(0)).and_then(|&i| sessions.get_mut(i)) {
            ses.duration_ms = ses.duration_ms.max(row.opt_int(1));
            ses.cost_usd = row.real(2);
            ses.cost_estimated = row.flag(3);
        }
    }
    for row in averages {
        if let Some(ses) = at.get(&row.text(0)).and_then(|&i| sessions.get_mut(i)) {
            ses.avg_score = row.real(1);
        }
    }
    for (uid, badges) in badges {
        if let Some(ses) = at.remove(&uid).and_then(|i| sessions.get_mut(i)) {
            ses.signals = badges;
        }
    }
    Ok(())
}

pub(crate) fn wall_millis(started: &str, ended: &str) -> Option<i64> {
    let at = |t: &str| chrono::DateTime::parse_from_rfc3339(t).ok();
    let millis = (at(ended)? - at(started)?).num_milliseconds();
    Some(millis.max(0))
}
