use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::Utc;
use serde_json::{Value, json};
use tapekeep_schema::new_ulid;
use tapekeep_schema::observability::{
    DatasetItem, DatasetSummary, EvalCaseResult, EvalCaseStatus, EvalCompareCase,
    EvalCompareResponse, EvalRunDetail, EvalRunSummary, NewDataset, NewDatasetItem, NewEvalRun,
    span_cost, span_millis,
};

use crate::db::{Arg, Db, Row, args, caller_args, one_row};
use crate::observability::{
    MAX_ITEMS_PER_PAGE, MAX_LISTED, audit, bad_input, line_of_text, no_secrets_in, optional_text,
    readable_session, short, team_of,
};
use crate::{CallerContext, StoreError, TokenScope, unknown_start};

pub const MAX_CASES_OF_A_RUN: usize = 5000;
const MAX_JSON_BYTES: usize = 1024 * 1024;
const MAX_ANSWER_BYTES: i64 = 64 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 300;

// why: what a limited caller makes is only for people who may read all of the same repositories
fn repos_of_maker(caller: &CallerContext) -> Result<Option<String>, StoreError> {
    match &caller.allowed_repos {
        None => Ok(None),
        Some(repos) if repos.is_empty() => Err(StoreError::Forbidden(
            "this token may not write to any repository".into(),
        )),
        Some(repos) => Ok(Some(json!(repos).to_string())),
    }
}

fn is_write_only(caller: &CallerContext) -> bool {
    caller.token_scope == Some(TokenScope::Ingest)
}

fn json_text(what: &str, value: &Value) -> Result<String, StoreError> {
    let text = value.to_string();
    if text.len() > MAX_JSON_BYTES {
        return Err(bad_input(format!(
            "{what} is larger than {} KB",
            MAX_JSON_BYTES / 1024
        )));
    }
    no_secrets_in([text.as_str()])?;
    Ok(text)
}

fn stored_json(row: &Row, at: usize) -> Value {
    serde_json::from_str(&row.text(at)).unwrap_or(Value::Null)
}

pub(crate) async fn list(
    db: &dyn Db,
    caller: &CallerContext,
    only: Option<&str>,
) -> Result<Vec<DatasetSummary>, StoreError> {
    let who = db.who();
    let sql = format!(
        "SELECT d.dataset_id, d.name, d.description, d.created_at,
                (SELECT COUNT(*) FROM dataset_items i
                 WHERE i.dataset_id = d.dataset_id AND {item}),
                (SELECT COUNT(*) FROM eval_runs r WHERE r.dataset_id = d.dataset_id AND {run}),
                (SELECT CAST(r.passed_cases AS DOUBLE PRECISION) / r.total_cases FROM eval_runs r
                 WHERE r.dataset_id = d.dataset_id AND r.total_cases > 0 AND {run}
                 ORDER BY r.run_uid DESC LIMIT 1)
         FROM datasets d
         WHERE {dataset} AND (CAST($5 AS TEXT) IS NULL OR d.dataset_id = $5 OR d.name = $5)
         ORDER BY d.dataset_id DESC",
        item = who.item("i"),
        run = who.eval_run("r"),
        dataset = who.dataset("d"),
    );
    let mut args = caller_args(caller).to_vec();
    args.push(only.into());
    Ok(db
        .rows(&sql, &args)
        .await?
        .iter()
        .map(|row| DatasetSummary {
            dataset_id: row.text(0),
            name: row.text(1),
            description: row.text(2),
            created_at: row.text(3),
            item_count: row.int(4),
            run_count: row.int(5),
            latest_pass_rate: row.real(6).map(rounded_rate),
        })
        .collect())
}

fn rounded(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    let rounded = (value * scale).round() / scale;
    if rounded == 0.0 { 0.0 } else { rounded }
}

fn rounded_rate(rate: f64) -> f64 {
    rounded(rate, 4)
}

async fn find(
    db: &dyn Db,
    caller: &CallerContext,
    id_or_name: &str,
) -> Result<(String, String), StoreError> {
    let sql = format!(
        "SELECT d.dataset_id, d.name FROM datasets d
         WHERE {} AND (d.dataset_id = $5 OR d.name = $5)",
        db.who().dataset("d")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(id_or_name.into());
    one_row(db, &sql, &args)
        .await?
        .map(|row| (row.text(0), row.text(1)))
        .ok_or_else(|| StoreError::NotFound(format!("dataset '{id_or_name}'")))
}

pub(crate) async fn create(
    db: &dyn Db,
    caller: &CallerContext,
    new: NewDataset,
) -> Result<DatasetSummary, StoreError> {
    let team = team_of(caller)?;
    let repos = repos_of_maker(caller)?;
    let name = line_of_text("name", &new.name, 120)?;
    if name.contains(['/', '\\']) || name.starts_with("ds_") {
        return Err(bad_input(
            "name must not hold a slash and must not start with ds_",
        ));
    }
    let made = DatasetSummary {
        dataset_id: format!("ds_{}", new_ulid()),
        name,
        description: optional_text("description", new.description, 2000)?.unwrap_or_default(),
        item_count: 0,
        run_count: 0,
        latest_pass_rate: None,
        created_at: Utc::now().to_rfc3339(),
    };
    no_secrets_in([made.name.as_str(), made.description.as_str()])?;
    let written = db
        .run(
            "INSERT INTO datasets
             (dataset_id, team_id, name, description, repos_json, actor_handle, created_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
            &args![
                &made.dataset_id,
                team,
                &made.name,
                &made.description,
                repos,
                &caller.actor_handle,
                &made.created_at,
            ],
        )
        .await?;
    if written == 0 {
        return Err(StoreError::Conflict(format!(
            "a dataset named '{}' already exists",
            made.name
        )));
    }
    audit(
        db,
        caller,
        "dataset.create",
        ("dataset", &made.dataset_id),
        &json!({ "name": made.name }),
    )
    .await?;
    Ok(made)
}

const ITEM_COLUMNS: &str = "i.item_uid, i.dataset_id, i.source_session_uid, i.source_event_uid,
    i.title, i.input_json, i.expected_json, i.metadata_json, i.created_at";
const ITEM_BYTES: &str = "LENGTH(i.input_json) + LENGTH(i.expected_json) + LENGTH(i.metadata_json)";

fn item_from_row(row: &Row) -> DatasetItem {
    DatasetItem {
        item_uid: row.text(0),
        dataset_id: row.text(1),
        source_session_uid: row.opt_text(2),
        source_event_uid: row.opt_text(3),
        title: row.text(4),
        input_json: stored_json(row, 5),
        expected_json: stored_json(row, 6),
        metadata_json: stored_json(row, 7),
        created_at: row.text(8),
    }
}

pub(crate) async fn items(
    db: &dyn Db,
    caller: &CallerContext,
    dataset: &str,
    limit: u32,
    after: Option<String>,
) -> Result<Vec<DatasetItem>, StoreError> {
    let (dataset_id, _) = find(db, caller, dataset).await?;
    let page = format!(
        "FROM dataset_items i WHERE i.dataset_id = $5 AND {}
           AND (CAST($6 AS TEXT) IS NULL OR i.item_uid > $6)
         ORDER BY i.item_uid LIMIT $7",
        db.who().item("i")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(dataset_id.into());
    args.push(after.into());
    args.push(i64::from(limit.clamp(1, MAX_ITEMS_PER_PAGE)).into());
    let size = format!(
        "SELECT CAST(COALESCE(SUM(bytes), 0) AS BIGINT) FROM (SELECT {ITEM_BYTES} AS bytes {page}) p"
    );
    check_size(db, &size, &args, "ask for fewer items with limit").await?;
    let rows = db
        .rows(&format!("SELECT {ITEM_COLUMNS} {page}"), &args)
        .await?;
    Ok(rows.iter().map(item_from_row).collect())
}

// why: an answer that was cut short would look like the whole dataset
async fn check_size(db: &dyn Db, sql: &str, args: &[Arg], hint: &str) -> Result<(), StoreError> {
    let bytes = one_row(db, sql, args).await?.map_or(0, |row| row.int(0));
    if bytes <= MAX_ANSWER_BYTES {
        return Ok(());
    }
    Err(bad_input(format!(
        "these items have {} MB in all, and one answer holds {} MB: {hint}",
        bytes / (1024 * 1024),
        MAX_ANSWER_BYTES / (1024 * 1024)
    )))
}

struct Filled {
    title: String,
    input: Value,
    expected: Value,
    metadata: Value,
}

async fn text_near(
    db: &dyn Db,
    session_uid: &str,
    kind: &str,
    from: (i64, &str),
    is_before: bool,
) -> Result<Option<Value>, StoreError> {
    let (sign, order) = if is_before {
        ("<", "DESC")
    } else {
        (">", "ASC")
    };
    let sql = format!(
        "SELECT event_uid, text_body FROM events
         WHERE session_uid = $1 AND event_kind = $2 AND text_body <> ''
           AND (seq_num, event_uid) {sign} ($3, $4)
         ORDER BY seq_num {order}, event_uid {order} LIMIT 1"
    );
    let found = one_row(db, &sql, &args![session_uid, kind, from.0, from.1]).await?;
    Ok(found.map(|row| text_of_event(&row.text(0), &row.text(1))))
}

fn text_of_event(event_uid: &str, text: &str) -> Value {
    json!({ "text": text, "event_uid": event_uid })
}

// why: the archive only holds what the uploader already redacted, so a promoted case holds no more than the trace did
async fn fill_from_trace(
    db: &dyn Db,
    session_uid: &str,
    event_uid: Option<&str>,
) -> Result<Filled, StoreError> {
    let about = one_row(
        db,
        "SELECT title, harness, primary_model, repo_slug FROM sessions WHERE session_uid = $1",
        &args![session_uid],
    )
    .await?
    .ok_or_else(|| crate::no_such_session(session_uid))?;
    let mut metadata = json!({
        "harness": about.text(1),
        "model": about.opt_text(2),
        "repo_slug": about.opt_text(3),
    });
    let (first, last) = ((i64::MIN, ""), (i64::MAX, ""));
    let Some(event_uid) = event_uid else {
        return Ok(Filled {
            title: about.text(0),
            input: text_near(db, session_uid, "user_msg", first, false)
                .await?
                .unwrap_or(Value::Null),
            expected: text_near(db, session_uid, "assistant_msg", last, true)
                .await?
                .unwrap_or(Value::Null),
            metadata,
        });
    };
    let event = one_row(
        db,
        "SELECT e.event_kind, e.text_body, e.seq_num, tc.tool_name, tc.status, tc.error_summary
         FROM events e LEFT JOIN tool_calls tc ON tc.event_uid = e.event_uid
         WHERE e.event_uid = $1 AND e.session_uid = $2",
        &args![event_uid, session_uid],
    )
    .await?
    .ok_or_else(|| unknown_start(event_uid))?;
    let (kind, at) = (event.text(0), (event.int(2), event_uid));
    let own = text_of_event(event_uid, &event.text(1));
    metadata["event_kind"] = kind.as_str().into();
    if let Some(tool) = event.opt_text(3) {
        metadata["tool_name"] = tool.into();
        metadata["tool_status"] = event.text(4).into();
        metadata["error_summary"] = event.opt_text(5).into();
    }
    let (input, expected) = if kind == "user_msg" {
        let answer = text_near(db, session_uid, "assistant_msg", at, false).await?;
        (own, answer.unwrap_or(Value::Null))
    } else {
        let question = text_near(db, session_uid, "user_msg", at, true).await?;
        (question.unwrap_or(Value::Null), own)
    };
    Ok(Filled {
        title: about.text(0),
        input,
        expected,
        metadata,
    })
}

pub(crate) async fn add_item(
    db: &dyn Db,
    caller: &CallerContext,
    dataset: &str,
    new: NewDatasetItem,
) -> Result<DatasetItem, StoreError> {
    let (dataset_id, _) = find(db, caller, dataset).await?;
    let session_uid = new.source_session_uid.filter(|uid| !uid.is_empty());
    let event_uid = new.source_event_uid.filter(|uid| !uid.is_empty());
    let (team, repos) = match &session_uid {
        Some(uid) => {
            let owner = readable_session(db, caller, uid).await?;
            (owner.team_id, None)
        }
        None if event_uid.is_some() => {
            return Err(bad_input("source_event_uid needs a source_session_uid"));
        }
        None => (team_of(caller)?.to_string(), repos_of_maker(caller)?),
    };
    let was_filled = new.input_json.is_none();
    let filled = match &session_uid {
        Some(uid) => fill_from_trace(db, uid, event_uid.as_deref()).await?,
        None if was_filled => {
            return Err(bad_input(
                "an item needs an input_json, or a source_session_uid to take it from",
            ));
        }
        None => Filled {
            title: String::new(),
            input: Value::Null,
            expected: Value::Null,
            metadata: json!({}),
        },
    };
    let title = optional_text("title", new.title, MAX_TITLE_CHARS)?
        .or_else(|| Some(short(&filled.title, MAX_TITLE_CHARS - 1)).filter(|t| !t.is_empty()))
        .unwrap_or_else(|| "Untitled case".into());
    let item = DatasetItem {
        item_uid: format!("dsi_{}", new_ulid()),
        dataset_id,
        source_session_uid: session_uid,
        source_event_uid: event_uid,
        title,
        input_json: new.input_json.unwrap_or(filled.input),
        expected_json: new.expected_json.unwrap_or(if was_filled {
            filled.expected
        } else {
            Value::Null
        }),
        metadata_json: new.metadata_json.unwrap_or(filled.metadata),
        created_at: Utc::now().to_rfc3339(),
    };
    if was_filled && item.input_json.is_null() {
        return Err(bad_input(
            "this trace has no user message to take an input from: send an input_json",
        ));
    }
    no_secrets_in([item.title.as_str()])?;
    db.run(
        "INSERT INTO dataset_items
         (item_uid, dataset_id, team_id, source_session_uid, source_event_uid, repos_json, title,
          input_json, expected_json, metadata_json, actor_handle, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
        &args![
            &item.item_uid,
            &item.dataset_id,
            &team,
            &item.source_session_uid,
            &item.source_event_uid,
            repos,
            &item.title,
            json_text("input_json", &item.input_json)?,
            json_text("expected_json", &item.expected_json)?,
            json_text("metadata_json", &item.metadata_json)?,
            &caller.actor_handle,
            &item.created_at,
        ],
    )
    .await?;
    audit(
        db,
        caller,
        "dataset.item_add",
        ("dataset", &item.dataset_id),
        &json!({
            "item_uid": item.item_uid,
            "source_session_uid": item.source_session_uid,
            "source_event_uid": item.source_event_uid,
        }),
    )
    .await?;
    // why: an ingest token cannot read sessions, and this answer would show it the text of one
    if is_write_only(caller) && item.source_session_uid.is_some() {
        return Ok(DatasetItem {
            title: String::new(),
            input_json: Value::Null,
            expected_json: Value::Null,
            metadata_json: Value::Null,
            ..item
        });
    }
    Ok(item)
}

pub(crate) async fn delete_item(
    db: &dyn Db,
    caller: &CallerContext,
    dataset: &str,
    item_uid: &str,
) -> Result<(), StoreError> {
    let (dataset_id, _) = find(db, caller, dataset).await?;
    let sql = format!(
        "SELECT i.actor_handle FROM dataset_items i
         WHERE i.dataset_id = $5 AND i.item_uid = $6 AND {}",
        db.who().item("i")
    );
    let mut args = caller_args(caller).to_vec();
    args.push((&dataset_id).into());
    args.push(item_uid.into());
    let maker = one_row(db, &sql, &args)
        .await?
        .map(|row| row.text(0))
        .ok_or_else(|| StoreError::NotFound(format!("item '{item_uid}' in this dataset")))?;
    if maker != caller.actor_handle && !caller.role.can_manage_box() {
        return Err(StoreError::Forbidden(
            "only the person who added this item, an owner or an admin can delete it".into(),
        ));
    }
    // why: earlier eval runs still count the case, so its row stays without what it held
    db.run(
        "UPDATE dataset_items SET deleted_at = $2, title = 'Deleted case', input_json = 'null',
                expected_json = 'null', metadata_json = 'null'
         WHERE item_uid = $1",
        &args![item_uid, Utc::now().to_rfc3339()],
    )
    .await?;
    audit(
        db,
        caller,
        "dataset.item_delete",
        ("dataset", &dataset_id),
        &json!({ "item_uid": item_uid, "added_by": maker }),
    )
    .await
}

const RUN_COLUMNS: &str = "r.run_uid, r.dataset_id, d.name, r.name, r.git_sha, r.model,
    r.baseline_run_uid, r.total_cases, r.passed_cases, r.p95_ms, r.total_cost_usd, r.created_at";

fn run_from_row(row: &Row) -> EvalRunSummary {
    let (total, passed) = (row.int(7), row.int(8));
    EvalRunSummary {
        run_uid: row.text(0),
        dataset_id: row.text(1),
        dataset_name: row.text(2),
        name: row.text(3),
        git_sha: row.opt_text(4),
        model: row.opt_text(5),
        baseline_run_uid: row.opt_text(6),
        total_cases: total,
        passed_cases: passed,
        pass_rate: rounded_rate(rate(passed, total)),
        p95_ms: row.opt_int(9),
        total_cost_usd: row.real(10),
        created_at: row.text(11),
    }
}

#[allow(clippy::cast_precision_loss)]
fn rate(passed: i64, total: i64) -> f64 {
    if total == 0 {
        0.0
    } else {
        passed as f64 / total as f64
    }
}

pub(crate) async fn runs(
    db: &dyn Db,
    caller: &CallerContext,
    dataset: Option<&str>,
    limit: u32,
) -> Result<Vec<EvalRunSummary>, StoreError> {
    let dataset_id = match dataset {
        Some(name) => Some(find(db, caller, name).await?.0),
        None => None,
    };
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM eval_runs r JOIN datasets d ON d.dataset_id = r.dataset_id
         WHERE {} AND (CAST($5 AS TEXT) IS NULL OR r.dataset_id = $5)
         ORDER BY r.run_uid DESC LIMIT $6",
        db.who().eval_run("r")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(dataset_id.into());
    args.push(i64::from(limit.clamp(1, MAX_LISTED)).into());
    let rows = db.rows(&sql, &args).await?;
    Ok(rows.iter().map(run_from_row).collect())
}

async fn one_run(
    db: &dyn Db,
    caller: &CallerContext,
    run_uid: &str,
) -> Result<EvalRunSummary, StoreError> {
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM eval_runs r JOIN datasets d ON d.dataset_id = r.dataset_id
         WHERE r.run_uid = $5 AND {}",
        db.who().eval_run("r")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(run_uid.into());
    one_row(db, &sql, &args)
        .await?
        .map(|row| run_from_row(&row))
        .ok_or_else(|| StoreError::NotFound(format!("eval run '{run_uid}'")))
}

// why: the output of a case can repeat what a session said, so it is shown only to people who may read that session
async fn results(
    db: &dyn Db,
    caller: &CallerContext,
    run_uid: &str,
) -> Result<Vec<EvalCaseResult>, StoreError> {
    let sql = format!(
        "SELECT e.item_uid, e.output_json, e.passed, e.score_num, e.latency_ms, e.cost_usd,
                e.error_text
         FROM eval_results e JOIN dataset_items i ON i.item_uid = e.item_uid
         WHERE e.run_uid = $5 AND {}
         ORDER BY e.item_uid",
        db.who().item_or_deleted("i")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(run_uid.into());
    let rows = db.rows(&sql, &args).await?;
    Ok(rows
        .iter()
        .map(|row| EvalCaseResult {
            item_uid: row.text(0),
            output_json: stored_json(row, 1),
            passed: row.flag(2),
            score_num: row.real(3),
            latency_ms: row.opt_int(4),
            cost_usd: row.real(5),
            error_text: row.opt_text(6),
        })
        .collect())
}

pub(crate) async fn run_detail(
    db: &dyn Db,
    caller: &CallerContext,
    run_uid: &str,
) -> Result<EvalRunDetail, StoreError> {
    let run = one_run(db, caller, run_uid).await?;
    let results = results(db, caller, run_uid).await?;
    Ok(EvalRunDetail { run, results })
}

// why: the smallest latency that at least 95 of 100 cases stayed within
fn p95(mut latencies: Vec<i64>) -> Option<i64> {
    latencies.sort_unstable();
    let rank = (latencies.len() * 95).div_ceil(100);
    latencies.get(rank.checked_sub(1)?).copied()
}

fn checked_results(results: Vec<EvalCaseResult>) -> Result<Vec<EvalCaseResult>, StoreError> {
    if results.is_empty() || results.len() > MAX_CASES_OF_A_RUN {
        return Err(bad_input(format!(
            "an eval run needs 1 to {MAX_CASES_OF_A_RUN} results"
        )));
    }
    let mut seen = BTreeSet::new();
    results
        .into_iter()
        .map(|mut result| {
            if !seen.insert(result.item_uid.clone()) {
                return Err(bad_input(format!(
                    "item '{}' has more than one result",
                    result.item_uid
                )));
            }
            if result.score_num.is_some_and(|s| !s.is_finite()) {
                return Err(bad_input("score_num must be a finite number"));
            }
            result.latency_ms = span_millis(result.latency_ms);
            result.cost_usd = span_cost(result.cost_usd);
            result.error_text = result
                .error_text
                .map(|text| short(&text.replace('\0', " "), 10_000))
                .filter(|text| !text.is_empty());
            no_secrets_in(result.error_text.as_deref())?;
            Ok(result)
        })
        .collect()
}

// why: a run shows how all of its cases went, so it is for people who may read the repositories of all of them
async fn repos_of_cases(
    db: &dyn Db,
    caller: &CallerContext,
    dataset_id: &str,
    results: &[EvalCaseResult],
) -> Result<Option<String>, StoreError> {
    let sql = format!(
        "SELECT i.item_uid, i.source_session_uid, i.repos_json, s.repo_slug
         FROM dataset_items i LEFT JOIN sessions s ON s.session_uid = i.source_session_uid
         WHERE i.dataset_id = $5 AND {}",
        db.who().item("i")
    );
    let mut args = caller_args(caller).to_vec();
    args.push(dataset_id.into());
    let known: HashMap<String, Row> = db
        .rows(&sql, &args)
        .await?
        .into_iter()
        .map(|row| (row.text(0), row))
        .collect();
    let mut repos = Some(BTreeSet::new());
    for result in results {
        let row = known.get(&result.item_uid).ok_or_else(|| {
            StoreError::NotFound(format!("item '{}' in this dataset", result.item_uid))
        })?;
        let of_item: Option<Vec<String>> = if row.opt_text(1).is_some() {
            row.opt_text(3).map(|repo| vec![repo])
        } else {
            crate::repo_limit(row.opt_text(2))
        };
        repos = repos.zip(of_item).map(|(mut all, new)| {
            all.extend(new);
            all
        });
    }
    Ok(repos.map(|all| json!(all).to_string()))
}

pub(crate) async fn create_run(
    db: &dyn Db,
    caller: &CallerContext,
    new: NewEvalRun,
) -> Result<EvalRunDetail, StoreError> {
    let (dataset_id, dataset_name) = find(db, caller, &new.dataset).await?;
    let results = checked_results(new.results)?;
    let repos = repos_of_cases(db, caller, &dataset_id, &results).await?;
    let baseline = new.baseline_run_uid.filter(|uid| !uid.is_empty());
    if let Some(uid) = &baseline
        && one_run(db, caller, uid).await?.dataset_id != dataset_id
    {
        return Err(bad_input(format!(
            "the baseline run '{uid}' belongs to another dataset"
        )));
    }
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let (total, passed) = (
        count(results.len()),
        count(results.iter().filter(|r| r.passed).count()),
    );
    let costs: Vec<f64> = results.iter().filter_map(|r| r.cost_usd).collect();
    let run_uid = format!("evr_{}", new_ulid());
    let name = match optional_text("name", new.name, 200)? {
        Some(name) => name,
        None => format!("{dataset_name} {}", Utc::now().format("%Y-%m-%d %H:%M")),
    };
    let run = EvalRunSummary {
        run_uid,
        dataset_id,
        dataset_name,
        name,
        git_sha: optional_text("git_sha", new.git_sha, 100)?,
        model: optional_text("model", new.model, 200)?,
        baseline_run_uid: baseline,
        total_cases: total,
        passed_cases: passed,
        pass_rate: rounded_rate(rate(passed, total)),
        p95_ms: p95(results.iter().filter_map(|r| r.latency_ms).collect()),
        total_cost_usd: (!costs.is_empty()).then(|| rounded(costs.iter().sum(), 6)),
        created_at: Utc::now().to_rfc3339(),
    };
    let texts = [Some(&run.name), run.git_sha.as_ref(), run.model.as_ref()];
    no_secrets_in(texts.into_iter().flatten().map(String::as_str))?;
    db.run(
        "INSERT INTO eval_runs
         (run_uid, dataset_id, team_id, name, git_sha, model, baseline_run_uid, repos_json,
          total_cases, passed_cases, p95_ms, total_cost_usd, actor_handle, created_at)
         VALUES ($1,$2,(SELECT team_id FROM datasets WHERE dataset_id = $2),$3,$4,$5,$6,$7,$8,$9,
                 $10,$11,$12,$13)",
        &args![
            &run.run_uid,
            &run.dataset_id,
            &run.name,
            &run.git_sha,
            &run.model,
            &run.baseline_run_uid,
            repos,
            run.total_cases,
            run.passed_cases,
            run.p95_ms,
            run.total_cost_usd,
            &caller.actor_handle,
            &run.created_at,
        ],
    )
    .await?;
    for result in &results {
        db.run(
            "INSERT INTO eval_results
             (run_uid, item_uid, output_json, passed, score_num, latency_ms, cost_usd, error_text)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
            &args![
                &run.run_uid,
                &result.item_uid,
                json_text("output_json", &result.output_json)?,
                result.passed,
                result.score_num,
                result.latency_ms,
                result.cost_usd,
                &result.error_text,
            ],
        )
        .await?;
    }
    audit(
        db,
        caller,
        "eval.run_create",
        ("eval_run", &run.run_uid),
        &json!({ "dataset_id": run.dataset_id, "cases": total, "passed": passed }),
    )
    .await?;
    Ok(EvalRunDetail { run, results })
}

pub(crate) async fn compare(
    db: &dyn Db,
    caller: &CallerContext,
    baseline: &str,
    candidate: &str,
) -> Result<EvalCompareResponse, StoreError> {
    let baseline = run_detail(db, caller, baseline).await?;
    let candidate = run_detail(db, caller, candidate).await?;
    if baseline.run.dataset_id != candidate.run.dataset_id {
        return Err(bad_input(format!(
            "these runs belong to two datasets, '{}' and '{}', and share no cases",
            baseline.run.dataset_name, candidate.run.dataset_name
        )));
    }
    let of_both = format!(
        "FROM dataset_items i
         WHERE i.item_uid IN (SELECT item_uid FROM eval_results WHERE run_uid IN ($5, $6)) AND {}",
        db.who().item_or_deleted("i")
    );
    let mut args = caller_args(caller).to_vec();
    args.push((&baseline.run.run_uid).into());
    args.push((&candidate.run.run_uid).into());
    let size = format!("SELECT CAST(COALESCE(SUM({ITEM_BYTES}), 0) AS BIGINT) {of_both}");
    check_size(db, &size, &args, "read the runs one at a time instead").await?;
    let items = db
        .rows(&format!("SELECT {ITEM_COLUMNS} {of_both}"), &args)
        .await?;
    let by_item = |results: Vec<EvalCaseResult>| -> BTreeMap<String, EvalCaseResult> {
        results
            .into_iter()
            .map(|r| (r.item_uid.clone(), r))
            .collect()
    };
    let (mut before, mut after) = (by_item(baseline.results), by_item(candidate.results));
    let mut cases: Vec<EvalCompareCase> = items
        .iter()
        .map(item_from_row)
        .map(|item| {
            let (baseline, candidate) =
                (before.remove(&item.item_uid), after.remove(&item.item_uid));
            let passed = |r: &Option<EvalCaseResult>| r.as_ref().map(|r| r.passed);
            EvalCompareCase {
                status: EvalCaseStatus::of(passed(&baseline), passed(&candidate)),
                item_uid: item.item_uid,
                title: item.title,
                source_session_uid: item.source_session_uid,
                input_json: item.input_json,
                expected_json: item.expected_json,
                baseline,
                candidate,
            }
        })
        .collect();
    cases.sort_by(|a, b| a.item_uid.cmp(&b.item_uid));
    let (b, c) = (baseline.run, candidate.run);
    let exact = |r: &EvalRunSummary| rate(r.passed_cases, r.total_cases);
    Ok(EvalCompareResponse {
        pass_rate_delta: rounded_rate(exact(&c) - exact(&b)),
        p95_ms_delta: c.p95_ms.zip(b.p95_ms).map(|(c, b)| c - b),
        cost_usd_delta: c
            .total_cost_usd
            .zip(b.total_cost_usd)
            .map(|(c, b)| rounded(c - b, 6)),
        baseline: b,
        candidate: c,
        cases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_p95_is_a_latency_that_was_measured() {
        assert_eq!(p95(vec![]), None);
        assert_eq!(p95(vec![7]), Some(7));
        assert_eq!(p95((1..=20).rev().collect()), Some(19));
        assert_eq!(p95((1..=100).collect()), Some(95));
        assert_eq!(p95(vec![10, 900]), Some(900));
    }

    #[test]
    fn a_difference_of_nothing_is_plain_zero() {
        assert_eq!(rounded(0.1 + 0.2 - 0.3, 4).to_string(), "0");
        assert_eq!(rounded(-0.000_01, 4).to_string(), "0");
        assert_eq!(rounded(44.0 / 48.0, 4), 0.9167);
    }
}
