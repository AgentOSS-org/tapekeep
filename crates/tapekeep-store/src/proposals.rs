use std::collections::BTreeSet;

use chrono::Utc;
use serde_json::{Value, json};
use tapekeep_schema::new_ulid;
use tapekeep_schema::observability::{
    ApproveSignalProposal, ApprovedSignalProposal, DismissSignalProposal, MAX_PENDING_PROPOSALS,
    MAX_PROPOSAL_SAMPLES, NewSignalProposal, NewSignalRule, ProposalSource, ProposalStatus,
    SignalMode, SignalPreview, SignalPreviewRequest, SignalProposal,
};

use crate::db::{Db, Row, args, caller_args, one_row};
use crate::observability::{audit, bad_input, no_secrets_in, optional_text, team_of};
use crate::signals::{
    self, may_read, only_managers, preview, rule_name, rule_text, severity as severity_of,
};
use crate::{CallerContext, StoreError};

const MAX_TEXT: usize = 1000;
const MAX_UID_CHARS: usize = 200;
const MAX_PROPOSALS_LISTED: u32 = 200;

const COLUMNS: &str = "p.proposal_id, p.name, p.description, p.mode, p.rule_json, p.severity,
    p.rationale, p.sample_sessions_json, p.preview_matched_count, p.preview_scanned_count,
    p.proposed_by_actor, p.proposed_by_source, p.status, p.reviewed_by_actor, p.review_note,
    p.created_signal_id, p.created_at, p.reviewed_at";

pub(crate) struct Ready {
    name: String,
    description: String,
    mode: SignalMode,
    rule_json: String,
    severity: &'static str,
    rationale: String,
    samples: Vec<String>,
    preview: SignalPreview,
    source: ProposalSource,
}

fn from_row(row: &Row) -> Result<SignalProposal, StoreError> {
    let unknown =
        |what: &str| StoreError::Conflict(format!("a stored proposal has no valid {what}"));
    Ok(SignalProposal {
        proposal_id: row.text(0),
        name: row.text(1),
        description: row.text(2),
        mode: SignalMode::parse_str(&row.text(3)).ok_or_else(|| unknown("mode"))?,
        rule_json: serde_json::from_str(&row.text(4)).unwrap_or(Value::Null),
        severity: row.text(5),
        rationale: row.text(6),
        sample_session_uids: serde_json::from_str(&row.text(7)).unwrap_or_default(),
        preview_matched_count: row.int(8),
        preview_scanned_count: row.int(9),
        proposed_by_actor: row.text(10),
        proposed_by_source: ProposalSource::parse_str(&row.text(11))
            .ok_or_else(|| unknown("source"))?,
        status: ProposalStatus::parse_str(&row.text(12)).ok_or_else(|| unknown("status"))?,
        reviewed_by_actor: row.opt_text(13),
        review_note: row.opt_text(14),
        created_signal_id: row.opt_text(15),
        created_at: row.text(16),
        reviewed_at: row.opt_text(17),
    })
}

fn sample_uids(told: Vec<String>) -> Result<Vec<String>, StoreError> {
    let mut uids: Vec<String> = Vec::new();
    for uid in told {
        let uid = uid.trim().to_string();
        if uid.is_empty() || uid.chars().count() > MAX_UID_CHARS || uid.contains('\0') {
            return Err(bad_input(format!(
                "each of sample_session_uids must have 1 to {MAX_UID_CHARS} characters"
            )));
        }
        if !uids.contains(&uid) {
            uids.push(uid);
        }
    }
    if uids.len() > MAX_PROPOSAL_SAMPLES {
        return Err(bad_input(format!(
            "sample_session_uids may name at most {MAX_PROPOSAL_SAMPLES} sessions"
        )));
    }
    Ok(uids)
}

// why: a uid that stays or goes must tell nobody whether a session they may not read exists
async fn visible_ones(
    db: &dyn Db,
    caller: &CallerContext,
    uids: Vec<String>,
) -> Result<BTreeSet<String>, StoreError> {
    if uids.is_empty() || !may_read(caller) {
        return Ok(BTreeSet::new());
    }
    let who = db.who();
    let named = if who.is_postgres {
        "= ANY($5::TEXT[])"
    } else {
        "IN (SELECT value FROM json_each($5))"
    };
    let sql = format!(
        "SELECT s.session_uid FROM sessions s WHERE s.session_uid {named} AND {}",
        who.session("s")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(uids.into());
    let rows = db.rows(&sql, &args).await?;
    Ok(rows.iter().map(|row| row.text(0)).collect())
}

async fn check_place(db: &dyn Db, team: &str, name: &str) -> Result<(), StoreError> {
    let sql = "SELECT signal_id FROM signal_rules WHERE team_id = $1 AND name = $2";
    if one_row(db, sql, &args![team, name]).await?.is_some() {
        return Err(StoreError::Conflict(format!(
            "a signal rule named '{name}' already exists. Propose another name, or change that rule"
        )));
    }
    let sql = "SELECT proposal_id FROM signal_proposals
               WHERE team_id = $1 AND name = $2 AND status = 'pending'";
    if let Some(same) = one_row(db, sql, &args![team, name]).await? {
        return Err(StoreError::Conflict(format!(
            "'{name}' is proposed already and waits for a review: {}",
            same.text(0)
        )));
    }
    let sql = "SELECT COUNT(*) FROM signal_proposals WHERE team_id = $1 AND status = 'pending'";
    let pending = one_row(db, sql, &args![team]).await?;
    if pending.map_or(0, |row| row.int(0)) >= i64::from(MAX_PENDING_PROPOSALS) {
        return Err(StoreError::Conflict(format!(
            "{MAX_PENDING_PROPOSALS} proposals wait for a review already. An owner or an admin has to approve or dismiss some of them first"
        )));
    }
    Ok(())
}

pub(crate) async fn prepare(
    db: &dyn Db,
    caller: &CallerContext,
    new: NewSignalProposal,
) -> Result<Ready, StoreError> {
    let team = team_of(caller)?;
    let name = rule_name(&new.name)?;
    let rule_json = rule_text(new.mode, &new.rule_json)?;
    let severity = severity_of(new.severity.as_deref())?;
    let description =
        optional_text("description", Some(new.description), MAX_TEXT)?.unwrap_or_default();
    let rationale = optional_text("rationale", Some(new.rationale), MAX_TEXT)?.ok_or_else(|| {
        bad_input(format!(
            "rationale must have 1 to {MAX_TEXT} characters. Say what you saw and why the rule helps"
        ))
    })?;
    let mut samples = sample_uids(new.sample_session_uids)?;
    no_secrets_in([description.as_str(), rationale.as_str()])?;
    check_place(db, team, &name).await?;
    let visible = visible_ones(db, caller, samples.clone()).await?;
    samples.retain(|uid| visible.contains(uid));
    let preview = match new.mode {
        SignalMode::Deterministic => {
            let asked = SignalPreviewRequest {
                rule_json: new.rule_json,
                ..SignalPreviewRequest::default()
            };
            preview(db, caller, &asked).await?.0
        }
        SignalMode::Llm => SignalPreview::default(),
    };
    Ok(Ready {
        name,
        description,
        mode: new.mode,
        rule_json,
        severity,
        rationale,
        samples,
        preview,
        source: new.proposed_by_source,
    })
}

pub(crate) async fn create(
    db: &dyn Db,
    caller: &CallerContext,
    ready: Ready,
) -> Result<SignalProposal, StoreError> {
    let team = team_of(caller)?;
    if db.who().is_postgres {
        // why: two proposals at the same moment would each count 49 others. This lock leaves uploads alone
        let sql = "SELECT team_id FROM teams WHERE team_id = $1 FOR NO KEY UPDATE";
        db.rows(sql, &args![team]).await?;
    }
    check_place(db, team, &ready.name).await?;
    let id = format!("sigp_{}", new_ulid());
    db.run(
        "INSERT INTO signal_proposals
         (proposal_id, team_id, name, description, mode, rule_json, severity, rationale,
          sample_sessions_json, preview_matched_count, preview_scanned_count, proposed_by_actor,
          proposed_by_source, status, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,'pending',$14)",
        &args![
            &id,
            team,
            &ready.name,
            &ready.description,
            ready.mode.as_str(),
            &ready.rule_json,
            ready.severity,
            &ready.rationale,
            json!(ready.samples).to_string(),
            ready.preview.matched_count,
            ready.preview.sessions_scanned,
            &caller.actor_handle,
            ready.source.as_str(),
            Utc::now().to_rfc3339(),
        ],
    )
    .await?;
    audit(
        db,
        caller,
        "signal_proposal.create",
        ("signal_proposal", &id),
        &json!({
            "name": ready.name,
            "mode": ready.mode,
            "rule_json": ready.rule_json,
            "source": ready.source,
        }),
    )
    .await?;
    find(db, caller, &id).await
}

async fn find(
    db: &dyn Db,
    caller: &CallerContext,
    proposal_id: &str,
) -> Result<SignalProposal, StoreError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM signal_proposals p WHERE p.team_id {} AND p.proposal_id = $2",
        db.who().in_teams
    );
    let row = one_row(db, &sql, &args![caller.team_ids.clone(), proposal_id]).await?;
    let row =
        row.ok_or_else(|| StoreError::NotFound(format!("signal proposal '{proposal_id}'")))?;
    let found = shown_to(db, caller, vec![from_row(&row)?]).await?;
    found
        .into_iter()
        .next()
        .ok_or_else(|| StoreError::NotFound(format!("signal proposal '{proposal_id}'")))
}

// why: whoever proposed a rule may have seen private sessions that the people who read the proposal may not
async fn shown_to(
    db: &dyn Db,
    caller: &CallerContext,
    mut proposals: Vec<SignalProposal>,
) -> Result<Vec<SignalProposal>, StoreError> {
    let named: BTreeSet<&String> = proposals
        .iter()
        .flat_map(|p| &p.sample_session_uids)
        .collect();
    let named = named.into_iter().cloned().collect();
    let visible = visible_ones(db, caller, named).await?;
    for proposal in &mut proposals {
        proposal
            .sample_session_uids
            .retain(|uid| visible.contains(uid));
    }
    Ok(proposals)
}

pub(crate) async fn list(
    db: &dyn Db,
    caller: &CallerContext,
    status: Option<ProposalStatus>,
    limit: u32,
) -> Result<Vec<SignalProposal>, StoreError> {
    let who = db.who();
    let sql = format!(
        "SELECT {COLUMNS} FROM signal_proposals p
         WHERE p.team_id {} AND (CAST($2 AS TEXT) IS NULL OR p.status = $2)
         ORDER BY p.created_at {} DESC, p.proposal_id DESC LIMIT $3",
        who.in_teams, who.by_bytes
    );
    let args = args![
        caller.team_ids.clone(),
        status.map(ProposalStatus::as_str),
        i64::from(limit.clamp(1, MAX_PROPOSALS_LISTED)),
    ];
    let rows = db.rows(&sql, &args).await?;
    let found = rows.iter().map(from_row).collect::<Result<_, _>>()?;
    shown_to(db, caller, found).await
}

async fn pending(
    db: &dyn Db,
    caller: &CallerContext,
    proposal_id: &str,
) -> Result<SignalProposal, StoreError> {
    let found = find(db, caller, proposal_id).await?;
    if found.status != ProposalStatus::Pending {
        return Err(reviewed_already(proposal_id, Some(found.status)));
    }
    Ok(found)
}

fn reviewed_already(proposal_id: &str, status: Option<ProposalStatus>) -> StoreError {
    let status = status.map_or("reviewed", ProposalStatus::as_str);
    StoreError::Conflict(format!("proposal '{proposal_id}' is {status} already"))
}

async fn close(
    db: &dyn Db,
    caller: &CallerContext,
    proposal_id: &str,
    status: ProposalStatus,
    note: Option<String>,
    signal_id: Option<&str>,
) -> Result<SignalProposal, StoreError> {
    let changed = db
        .run(
            "UPDATE signal_proposals SET status = $2, reviewed_by_actor = $3, review_note = $4,
                    created_signal_id = $5, reviewed_at = $6
             WHERE proposal_id = $1 AND status = 'pending'",
            &args![
                proposal_id,
                status.as_str(),
                &caller.actor_handle,
                note,
                signal_id,
                Utc::now().to_rfc3339(),
            ],
        )
        .await?;
    // why: somebody else can have reviewed it since it was read, and the error takes the new rule back too
    if changed == 0 {
        return Err(reviewed_already(proposal_id, None));
    }
    find(db, caller, proposal_id).await
}

fn note_of(note: Option<String>) -> Result<Option<String>, StoreError> {
    let note = optional_text("review_note", note, MAX_TEXT)?;
    no_secrets_in(note.as_deref())?;
    Ok(note)
}

pub(crate) async fn approve(
    db: &dyn Db,
    caller: &CallerContext,
    proposal_id: &str,
    edits: ApproveSignalProposal,
) -> Result<ApprovedSignalProposal, StoreError> {
    only_managers(caller)?;
    let old = pending(db, caller, proposal_id).await?;
    let note = note_of(edits.review_note)?;
    let rule = NewSignalRule {
        name: edits.name.unwrap_or(old.name),
        description: edits.description.unwrap_or(old.description),
        mode: old.mode,
        rule_json: edits.rule_json.unwrap_or(old.rule_json),
        severity: Some(edits.severity.unwrap_or(old.severity)),
        enabled: edits.enabled,
        webhook_url: edits.webhook_url,
    };
    let signal = signals::create(db, caller, rule).await?;
    let signal_id = signal.rule.signal_id.as_str();
    let status = ProposalStatus::Approved;
    let proposal = close(db, caller, proposal_id, status, note, Some(signal_id)).await?;
    audit(
        db,
        caller,
        "signal_proposal.approve",
        ("signal_proposal", proposal_id),
        &json!({
            "name": signal.rule.name,
            "signal_id": signal_id,
            "proposed_by": proposal.proposed_by_actor,
            "note": proposal.review_note,
        }),
    )
    .await?;
    Ok(ApprovedSignalProposal { proposal, signal })
}

pub(crate) async fn dismiss(
    db: &dyn Db,
    caller: &CallerContext,
    proposal_id: &str,
    why: DismissSignalProposal,
) -> Result<SignalProposal, StoreError> {
    only_managers(caller)?;
    pending(db, caller, proposal_id).await?;
    let note = note_of(why.review_note)?;
    let status = ProposalStatus::Dismissed;
    let proposal = close(db, caller, proposal_id, status, note, None).await?;
    audit(
        db,
        caller,
        "signal_proposal.dismiss",
        ("signal_proposal", proposal_id),
        &json!({
            "name": proposal.name,
            "proposed_by": proposal.proposed_by_actor,
            "note": proposal.review_note,
        }),
    )
    .await?;
    Ok(proposal)
}
