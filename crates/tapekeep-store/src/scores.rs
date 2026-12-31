use chrono::Utc;
use serde_json::json;
use tapekeep_schema::new_ulid;
use tapekeep_schema::observability::{NewScore, ScoreCreated, ScoreRecord, ScoreSource};

use crate::db::{Db, Row, args, caller_args, one_row};
use crate::live::{LiveBody, LiveEvent, SessionOwner};
use crate::observability::{
    audit, bad_input, line_of_text, no_secrets_in, optional_text, readable_session,
};
use crate::{CallerContext, StoreError, unknown_start};

const MAX_COMMENT_CHARS: usize = 10_000;
const MAX_SCORES_OF_A_SESSION: i64 = 1000;
const COLUMNS: &str = "c.score_uid, c.session_uid, c.event_uid, c.name, c.value_num, c.label,
    c.source, c.comment, c.actor_handle, c.created_at";

fn from_row(row: &Row) -> ScoreRecord {
    ScoreRecord {
        score_uid: row.text(0),
        session_uid: row.text(1),
        event_uid: row.opt_text(2),
        name: row.text(3),
        value_num: row.real(4),
        label: row.opt_text(5),
        source: ScoreSource::parse_str(&row.text(6)).unwrap_or_default(),
        comment: row.opt_text(7),
        actor_handle: row.text(8),
        created_at: row.text(9),
    }
}

pub(crate) async fn create(
    db: &dyn Db,
    caller: &CallerContext,
    new: NewScore,
) -> Result<(ScoreRecord, LiveEvent), StoreError> {
    let owner = readable_session(db, caller, &new.session_uid).await?;
    let event_uid = new.event_uid.filter(|uid| !uid.is_empty());
    if let Some(uid) = &event_uid {
        one_row(
            db,
            "SELECT 1 FROM events WHERE event_uid = $1 AND session_uid = $2",
            &args![uid, &new.session_uid],
        )
        .await?
        .ok_or_else(|| unknown_start(uid))?;
    }
    let label = optional_text("label", new.label, 200)?;
    if new.value_num.is_none() && label.is_none() {
        return Err(bad_input("a score needs a value_num, a label, or both"));
    }
    if new.value_num.is_some_and(|v| !v.is_finite()) {
        return Err(bad_input("value_num must be a finite number"));
    }
    let score = ScoreRecord {
        score_uid: format!("scr_{}", new_ulid()),
        session_uid: new.session_uid,
        event_uid,
        name: line_of_text("name", &new.name, 120)?,
        value_num: new.value_num,
        label,
        source: new.source,
        comment: optional_text("comment", new.comment, MAX_COMMENT_CHARS)?,
        actor_handle: caller.actor_handle.clone(),
        created_at: Utc::now().to_rfc3339(),
    };
    no_secrets_in(
        [
            Some(&score.name),
            score.label.as_ref(),
            score.comment.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(String::as_str),
    )?;
    db.run(
        "INSERT INTO scores
         (score_uid, session_uid, event_uid, team_id, name, value_num, label, source, comment,
          actor_handle, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
        &args![
            &score.score_uid,
            &score.session_uid,
            &score.event_uid,
            &owner.team_id,
            &score.name,
            score.value_num,
            &score.label,
            score.source.as_str(),
            &score.comment,
            &score.actor_handle,
            &score.created_at,
        ],
    )
    .await?;
    audit(
        db,
        caller,
        "score.create",
        ("session", &score.session_uid),
        &json!({ "score_uid": score.score_uid, "name": score.name }),
    )
    .await?;
    let event = LiveEvent {
        owner,
        body: LiveBody::ScoreCreated(ScoreCreated {
            score_uid: score.score_uid.clone(),
            session_uid: score.session_uid.clone(),
            event_uid: score.event_uid.clone(),
            name: score.name.clone(),
            value_num: score.value_num,
            label: score.label.clone(),
        }),
    };
    Ok((score, event))
}

pub(crate) async fn of_session(
    db: &dyn Db,
    caller: &CallerContext,
    session_uid: &str,
) -> Result<(Vec<ScoreRecord>, SessionOwner), StoreError> {
    let owner = readable_session(db, caller, session_uid).await?;
    let sql = format!(
        "SELECT {COLUMNS} FROM scores c WHERE c.session_uid = $1
         ORDER BY c.score_uid DESC LIMIT $2"
    );
    let found = db
        .rows(&sql, &args![session_uid, MAX_SCORES_OF_A_SESSION])
        .await?;
    Ok((found.iter().map(from_row).collect(), owner))
}

pub(crate) async fn delete(
    db: &dyn Db,
    caller: &CallerContext,
    score_uid: &str,
) -> Result<(), StoreError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM scores c JOIN sessions s ON s.session_uid = c.session_uid
         WHERE c.score_uid = $5 AND {}",
        db.who().session("s")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(score_uid.into());
    let score = one_row(db, &sql, &args)
        .await?
        .map(|row| from_row(&row))
        .ok_or_else(|| StoreError::NotFound(format!("score '{score_uid}'")))?;
    if score.actor_handle != caller.actor_handle && !caller.role.can_manage_box() {
        return Err(StoreError::Forbidden(
            "only the person who gave this score, an owner or an admin can delete it".into(),
        ));
    }
    db.run("DELETE FROM scores WHERE score_uid = $1", &args![score_uid])
        .await?;
    audit(
        db,
        caller,
        "score.delete",
        ("session", &score.session_uid),
        &json!({ "score_uid": score.score_uid, "name": score.name, "by": score.actor_handle }),
    )
    .await
}
