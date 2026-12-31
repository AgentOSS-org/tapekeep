use chrono::{DateTime, Utc};
use serde_json::json;
use tapekeep_schema::HarnessKind;
use tapekeep_schema::observability::{
    BackfillRequest, BackfillResult, DEFAULT_BACKFILL_SESSIONS, MAX_BACKFILL_SESSIONS,
};
use tapekeep_schema::prices::{PRICES_AS_OF, estimate_usage, has_price, needs_raw_log};

use crate::db::{Db, Row, args, caller_args};
use crate::observability::{audit, bad_input};
use crate::signals::{ReadyRule, add_hits, ready_rules};
use crate::{CallerContext, PRIVATE_ID_MARK, StoreError, stored_raw};

const SESSIONS_PER_PART: usize = 25;
const MAX_RULE_CHARS: usize = 128;

pub(crate) struct Plan {
    sessions: Vec<String>,
    rules: Vec<ReadyRule>,
    only_rule: Option<String>,
    has_costs: bool,
}

impl Plan {
    pub fn parts(&self) -> usize {
        self.sessions.len().div_ceil(SESSIONS_PER_PART)
    }

    pub fn nothing_yet(&self) -> BackfillResult {
        BackfillResult {
            rules_evaluated: count(self.rules.len()),
            prices_as_of: PRICES_AS_OF.into(),
            ..BackfillResult::default()
        }
    }
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) async fn plan(
    db: &dyn Db,
    caller: &CallerContext,
    asked: BackfillRequest,
) -> Result<Plan, StoreError> {
    let most = i64::from(MAX_BACKFILL_SESSIONS);
    let limit = asked.limit.unwrap_or(i64::from(DEFAULT_BACKFILL_SESSIONS));
    if !(1..=most).contains(&limit) {
        return Err(bad_input(format!("limit must be from 1 to {most}")));
    }
    let only_rule = asked.rule_id.map(|id| id.trim().to_string());
    if only_rule
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.chars().count() > MAX_RULE_CHARS)
    {
        return Err(bad_input(format!(
            "rule_id must have 1 to {MAX_RULE_CHARS} characters"
        )));
    }
    let rules = ready_rules(db, caller, only_rule.as_deref()).await?;
    let who = db.who();
    let sql = format!(
        "SELECT s.session_uid FROM sessions s WHERE {}
         ORDER BY s.started_at {} DESC, s.session_uid DESC LIMIT $5",
        who.session("s"),
        who.by_bytes
    );
    let mut args = caller_args(caller).to_vec();
    args.push(limit.into());
    let sessions = db.rows(&sql, &args).await?;
    Ok(Plan {
        sessions: sessions.iter().map(|row| row.text(0)).collect(),
        rules,
        only_rule,
        has_costs: asked.include_costs.unwrap_or(true),
    })
}

pub(crate) async fn part(
    db: &dyn Db,
    caller: &CallerContext,
    plan: &Plan,
    part: usize,
) -> Result<BackfillResult, StoreError> {
    let uids = plan.sessions.chunks(SESSIONS_PER_PART).nth(part);
    let who = db.who();
    // why: an upload locks its sessions in this order before anything else, so the two cannot block each other
    let (of_part, lock) = if who.is_postgres {
        ("= ANY($5::TEXT[])", "FOR UPDATE OF s")
    } else {
        ("IN (SELECT value FROM json_each($5))", "")
    };
    let sql = format!(
        "SELECT s.session_uid, s.team_id, s.harness FROM sessions s
         WHERE s.session_uid {of_part} AND {} ORDER BY s.session_uid {} {lock}",
        who.session("s"),
        who.by_bytes
    );
    let mut args = caller_args(caller).to_vec();
    args.push(uids.unwrap_or_default().to_vec().into());
    let sessions = db.rows(&sql, &args).await?;
    let mut done = BackfillResult {
        sessions_scanned: count(sessions.len()),
        ..BackfillResult::default()
    };
    for ses in &sessions {
        let (uid, team) = (ses.text(0), ses.text(1));
        // why: a rule about the cost of a session needs the estimate first
        if plan.has_costs && estimate_costs(db, &uid, &ses.text(2)).await? {
            done.costs_estimated += 1;
        }
        for rule in &plan.rules {
            done.hits_added += count(add_hits(db, &team, &uid, rule).await?);
        }
    }
    Ok(done)
}

async fn estimate_costs(db: &dyn Db, session_uid: &str, harness: &str) -> Result<bool, StoreError> {
    let Some(harness) = HarnessKind::parse_str(harness) else {
        return Ok(false);
    };
    let raw = if needs_raw_log(harness) {
        ", e.raw_zstd, e.zstd_dict_id, e.raw_bytes_uncomp"
    } else {
        ""
    };
    let rows = db
        .rows(
            &format!(
                "SELECT e.event_uid, COALESCE(NULLIF(e.model, ''), u.model), e.occurred_at,
                        u.usage_dedup_key, u.input_tokens, u.output_tokens, u.cache_read_tokens,
                        u.cache_write_tokens, u.reasoning_tokens{raw}
                 FROM events e JOIN usage_tokens u ON u.event_uid = e.event_uid
                 WHERE e.session_uid = $1 AND e.cost_usd IS NULL"
            ),
            &args![session_uid],
        )
        .await?;
    let mut has_changed = false;
    for row in &rows {
        if let Some(usd) = estimate(harness, row) {
            let changed = db
                .run(
                    "UPDATE events SET cost_usd = $2, cost_estimated = TRUE
                     WHERE event_uid = $1 AND cost_usd IS NULL",
                    &args![row.text(0), usd],
                )
                .await?;
            has_changed |= changed > 0;
        }
    }
    Ok(has_changed)
}

fn estimate(harness: HarnessKind, row: &Row) -> Option<f64> {
    let model = row.text(1);
    if !has_price(&model) {
        return None;
    }
    let at = DateTime::parse_from_rfc3339(&row.text(2)).ok()?;
    let mut key = row.text(3);
    // why: a key that was taken lost the part that tells a total from a single request
    if harness == HarnessKind::Goose && key.contains(PRIVATE_ID_MARK) {
        key.push_str(":totals:");
    }
    let raw = if needs_raw_log(harness) {
        let dict_id = i32::try_from(row.int(10)).ok()?;
        String::from_utf8(stored_raw(row.bytes(9)?, dict_id, row.int(11)).ok()?).ok()?
    } else {
        String::new()
    };
    let tokens = std::array::from_fn(|i| row.int(4 + i));
    estimate_usage(harness, &model, at.with_timezone(&Utc), tokens, &key, &raw)
}

pub(crate) async fn note(
    db: &dyn Db,
    caller: &CallerContext,
    plan: &Plan,
    done: &BackfillResult,
) -> Result<(), StoreError> {
    let target = match (&plan.only_rule, plan.rules.first()) {
        (Some(_), Some(rule)) => rule.signal_id(),
        _ => "all",
    };
    let detail = json!({
        "sessions_scanned": done.sessions_scanned,
        "rules_evaluated": done.rules_evaluated,
        "hits_added": done.hits_added,
        "costs_estimated": done.costs_estimated,
        "include_costs": plan.has_costs,
    });
    audit(db, caller, "signals.backfill", ("signal", target), &detail).await
}
