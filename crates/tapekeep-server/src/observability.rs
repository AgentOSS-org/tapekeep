use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use futures_util::stream::unfold;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tapekeep_auth::{TokenScope, hash_opaque_secret};
use tapekeep_schema::observability::{
    ApproveSignalProposal, BackfillRequest, DismissSignalProposal, NewDataset, NewDatasetItem,
    NewEvalRun, NewScore, NewSignalProposal, NewSignalRule, ProposalStatus, SignalPreviewRequest,
    SignalRulePatch, SqlQueryRequest,
};
use tapekeep_schema::{
    E_AUTH_REQUIRED, E_CONFLICT, E_FORBIDDEN, E_INTERNAL, E_INVALID_INPUT, E_NOT_FOUND,
};
use tapekeep_store::{CallerContext, LiveEvents, NewAuditEntry, SignalHitFilter, StoreError};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Interval, MissedTickBehavior, interval};

use crate::{
    AppState, MAX_BODY_OF_UNKNOWN_SENDER, PathPart, api_error, authenticate_any,
    authenticate_browser, authenticate_change, check_protocol_version, check_same_origin, discard,
    extract_bearer, parse_limit, unreadable_body, with_protocol_header,
};

const HEARTBEAT: Duration = Duration::from_secs(15);
const MAX_RUN_BYTES: usize = 16 * 1024 * 1024;
const MAX_BACKFILL_BYTES: usize = 4 * 1024;
const MAX_REVIEW_BYTES: usize = 128 * 1024;
const DEFAULT_HITS: u32 = 50;
const DEFAULT_PROPOSALS: u32 = 50;
const DEFAULT_ITEMS: u32 = 200;
const DEFAULT_RUNS: u32 = 50;

pub(crate) type Answer = Result<Response, Response>;
type Asked = Query<HashMap<String, String>>;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/stream", get(stream))
        .route("/v1/scores", post(create_score))
        .route("/v1/scores/{score_uid}", delete(delete_score))
        .route("/v1/sessions/{uid}/scores", get(session_scores))
        .route("/v1/signals", get(list_signals).post(create_signal))
        .route("/v1/signals/hits", get(list_signal_hits))
        .route("/v1/signals/backfill", post(backfill_signals))
        .route("/v1/signals/preview", post(preview_signal))
        .route(
            "/v1/signals/proposals",
            get(list_proposals).post(propose_signal),
        )
        .route("/v1/signals/proposals/{id}/approve", post(approve_proposal))
        .route("/v1/signals/proposals/{id}/dismiss", post(dismiss_proposal))
        .route(
            "/v1/signals/{id}",
            patch(update_signal).delete(delete_signal),
        )
        .route("/v1/signals/{id}/test", post(test_signal))
        .route("/v1/datasets", get(list_datasets).post(create_dataset))
        .route("/v1/datasets/{id}/items", get(list_items).post(add_item))
        .route("/v1/datasets/{id}/items/{item_uid}", delete(delete_item))
        .route(
            "/v1/evals/runs",
            get(list_runs)
                .post(create_run)
                .layer(DefaultBodyLimit::max(MAX_RUN_BYTES)),
        )
        .route("/v1/evals/runs/{run_uid}", get(get_run))
        .route("/v1/evals/compare", get(compare_runs))
        .route("/v1/sql", post(query_sql))
}

pub(crate) fn describe() -> Value {
    json!({
        "/v1/stream": { "get": { "summary": "What happens right now, as server-sent events: trace_ingested, signal_hit and score_created. Only about sessions that you may read" } },
        "/v1/scores": { "post": { "summary": "Give a session, or one entry of it, a score with a number, a label or both" } },
        "/v1/scores/{score_uid}": { "delete": { "summary": "Delete a score. Needs whoever gave it, an owner or an admin" } },
        "/v1/sessions/{uid}/scores": { "get": { "summary": "The scores of one session, newest first" } },
        "/v1/signals": {
            "get": { "summary": "The signal rules, with how often each one matched in the last 24 hours and 7 days" },
            "post": { "summary": "Add a signal rule: retry_loop, cache_thrash, secret_in_prompt, scope_drift, latency_spike, event_match or trace_metric with limits of your own. Needs an owner or admin" }
        },
        "/v1/signals/hits": { "get": { "summary": "What the signal rules found, newest first. `signal` and `session` narrow it" } },
        "/v1/signals/backfill": { "post": { "summary": "Run the rules that are on over the newest sessions that you may read, and estimate missing costs from list prices. `rule_id` picks one rule, `limit` is 2000 and at most 5000, `include_costs` is true. Running it again adds nothing twice" } },
        "/v1/signals/preview": { "post": { "summary": "Try a rule that is not stored on the newest sessions that you may read. `rule_json` describes it, `limit` is 200 and at most 200. Stores no rule and no hit. A token that only uploads sees no sessions here" } },
        "/v1/signals/proposals": {
            "get": { "summary": "The signal rules that agents and people proposed, newest first. `status` is pending, approved, dismissed or all, `limit` is 50 and at most 200" },
            "post": { "summary": "Propose a signal rule with `name`, `rule_json` and `rationale`. It does nothing until an owner or admin approves it. At most 50 can wait at once. Any token may do this" }
        },
        "/v1/signals/proposals/{id}/approve": { "post": { "summary": "Make a rule from a pending proposal. The body may change its name, description, rule_json, severity, enabled or webhook_url and add a review_note. Needs an owner or admin" } },
        "/v1/signals/proposals/{id}/dismiss": { "post": { "summary": "Close a pending proposal without making a rule. The body may hold a review_note. Needs an owner or admin" } },
        "/v1/signals/{id}": {
            "patch": { "summary": "Turn a rule on or off, or change its text, severity, limits or webhook address. Takes the id or the name. Needs an owner or admin" },
            "delete": { "summary": "Delete a rule of your own and what it found. Built-in rules can only be turned off. Needs an owner or admin" }
        },
        "/v1/signals/{id}/test": { "post": { "summary": "Try a rule on up to 200 of the newest sessions that you may read. Stores nothing" } },
        "/v1/datasets": {
            "get": { "summary": "The datasets, with their number of items and eval runs" },
            "post": { "summary": "Make a dataset" }
        },
        "/v1/datasets/{id}/items": {
            "get": { "summary": "The items of a dataset, oldest first. `after` takes the last item_uid of the page before" },
            "post": { "summary": "Add an item, or make one from an archived session with source_session_uid and source_event_uid" }
        },
        "/v1/datasets/{id}/items/{item_uid}": { "delete": { "summary": "Delete an item. Needs whoever added it, an owner or an admin" } },
        "/v1/evals/runs": {
            "get": { "summary": "The eval runs, newest first. `dataset` narrows them" },
            "post": { "summary": "Store an eval run with the result of each item" }
        },
        "/v1/evals/runs/{run_uid}": { "get": { "summary": "One eval run with all of its results" } },
        "/v1/evals/compare": { "get": { "summary": "Compare the eval runs `baseline` and `candidate` item by item" } },
        "/v1/sql": { "post": { "summary": "Run one read-only SELECT over v_traces, v_spans, v_scores, v_signals, v_signal_hits, v_datasets and v_eval_runs. Holds only what you may read. Stops after 5 seconds and 1000 rows" } }
    })
}

fn sign_in_first() -> Response {
    api_error(
        StatusCode::UNAUTHORIZED,
        E_AUTH_REQUIRED,
        "authentication required",
        "Pass `Authorization: Bearer <token>` or sign in at `/login`.",
    )
}

pub(crate) fn refused(e: StoreError) -> Response {
    let (status, code, hint) = match &e {
        StoreError::InvalidInput(_) => (
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            "Nothing was stored. Correct the request and send it again.",
        ),
        StoreError::NotFound(_) => (
            StatusCode::NOT_FOUND,
            E_NOT_FOUND,
            "Check the id. Something that you may not read is not found either.",
        ),
        StoreError::Forbidden(_) => (
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "Ask an owner or an admin of your team.",
        ),
        StoreError::Conflict(_) => (StatusCode::CONFLICT, E_CONFLICT, "Nothing was changed."),
        StoreError::Unauthorized(_) => (
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "Sign in at `/login`, or use a token that still works.",
        ),
        StoreError::RedactionCanaryRejected(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            E_INVALID_INPUT,
            "Nothing was stored. Take the secret out and send it again.",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            "Run `tapekeepd doctor` on the archive host to inspect storage health.",
        ),
    };
    let message = match e {
        StoreError::InvalidInput(why)
        | StoreError::Forbidden(why)
        | StoreError::Conflict(why)
        | StoreError::Unauthorized(why) => why,
        e => e.to_string(),
    };
    api_error(status, code, message, hint)
}

pub(crate) fn answer(status: StatusCode, done: Result<impl Serialize, StoreError>) -> Answer {
    let done = done.map_err(refused)?;
    Ok(with_protocol_header((status, Json(done)).into_response()))
}

pub(crate) async fn reader(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<CallerContext, Response> {
    check_protocol_version(headers)?;
    authenticate_any(state, headers)
        .await
        .ok_or_else(sign_in_first)
}

// why: these only read, but a browser sends its cookie with a POST from any page, so they need the check of a change
async fn reader_who_posts(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<CallerContext, Response> {
    check_protocol_version(headers)?;
    authenticate_change(state, headers)
        .await?
        .ok_or_else(sign_in_first)
}

// why: the token that sends sessions may also score them, while a token for reading changes nothing
async fn writer(state: &AppState, headers: &HeaderMap) -> Result<CallerContext, Response> {
    check_protocol_version(headers)?;
    let Some(bearer) = extract_bearer(headers) else {
        let caller = authenticate_browser(state, headers)
            .await
            .ok_or_else(sign_in_first)?;
        check_same_origin(state, headers)?;
        return Ok(caller);
    };
    let caller = state
        .store
        .verify_bearer_token(&hash_opaque_secret(&bearer))
        .await
        .map_err(refused)?
        .ok_or_else(|| {
            api_error(
                StatusCode::UNAUTHORIZED,
                E_AUTH_REQUIRED,
                "this token is unknown, revoked or expired",
                "Make a new one with `tapekeepd token mint --handle <user> --scope ingest`.",
            )
        })?;
    match caller.token_scope {
        Some(TokenScope::Ingest | TokenScope::Admin) => Ok(caller),
        _ => Err(api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "this token can only read",
            "Use a token with `--scope ingest`, or sign in at `/login`.",
        )),
    }
}

// why: a body is read only once its sender is known, since one eval run may be large
async fn body_of<T: DeserializeOwned>(request: Request) -> Result<T, Response> {
    let body: Result<Json<T>, JsonRejection> = Json::from_request(request, &()).await;
    match body {
        Ok(Json(body)) => Ok(body),
        Err(e) => Err(unreadable_body(&e)),
    }
}

async fn body_or_nothing<T: DeserializeOwned + Default>(
    request: Request,
    most: usize,
    hint: &str,
) -> Result<T, Response> {
    let Ok(body) = to_bytes(request.into_body(), most).await else {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            E_INVALID_INPUT,
            format!("this request may have at most {most} bytes"),
            hint,
        ));
    };
    if body.trim_ascii().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&body).map_err(|e| {
        api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            format!("invalid JSON: {e}"),
            hint,
        )
    })
}

async fn let_in(
    caller: Result<CallerContext, Response>,
    request: Request,
) -> Result<(CallerContext, Request), Response> {
    match caller {
        Ok(caller) => Ok((caller, request)),
        Err(refused) => {
            // why: while the sender is still writing, closing would show it a broken connection and not this answer
            discard(request.into_body(), MAX_BODY_OF_UNKNOWN_SENDER).await;
            Err(refused)
        }
    }
}

async fn written<T: DeserializeOwned>(
    state: &AppState,
    request: Request,
) -> Result<(CallerContext, T), Response> {
    let caller = writer(state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    Ok((caller, body_of(request).await?))
}

fn limit_or(q: &HashMap<String, String>, usual: u32) -> Result<u32, Response> {
    Ok(parse_limit(q).map_err(|r| *r)?.unwrap_or(usual))
}

fn named<'a>(q: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    q.get(key).map(|v| v.trim()).filter(|v| !v.is_empty())
}

async fn create_score(State(state): State<AppState>, request: Request) -> Answer {
    let (caller, score) = written::<NewScore>(&state, request).await?;
    let made = state.store.create_score(&caller, score).await;
    answer(StatusCode::CREATED, made)
}

async fn session_scores(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(uid): PathPart,
) -> Answer {
    let caller = reader(&state, &headers).await?;
    let scores = state.store.session_scores(&caller, &uid).await;
    answer(StatusCode::OK, scores)
}

async fn delete_score(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(uid): PathPart,
) -> Answer {
    let caller = writer(&state, &headers).await?;
    let deleted = state.store.delete_score(&caller, &uid).await;
    let deleted = deleted.map(|()| json!({ "deleted": true, "score_uid": uid }));
    answer(StatusCode::OK, deleted)
}

async fn list_signals(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let caller = reader(&state, &headers).await?;
    answer(StatusCode::OK, state.store.list_signal_rules(&caller).await)
}

async fn create_signal(State(state): State<AppState>, request: Request) -> Answer {
    let (caller, rule) = written::<NewSignalRule>(&state, request).await?;
    let made = state.store.create_signal_rule(&caller, rule).await;
    answer(StatusCode::CREATED, made)
}

async fn update_signal(
    State(state): State<AppState>,
    PathPart(id): PathPart,
    request: Request,
) -> Answer {
    let (caller, patch) = written::<SignalRulePatch>(&state, request).await?;
    let changed = state.store.update_signal_rule(&caller, &id, patch).await;
    answer(StatusCode::OK, changed)
}

async fn delete_signal(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(id): PathPart,
) -> Answer {
    let caller = writer(&state, &headers).await?;
    let deleted = state.store.delete_signal_rule(&caller, &id).await;
    let deleted = deleted.map(|id| json!({ "deleted": true, "signal_id": id }));
    answer(StatusCode::OK, deleted)
}

async fn list_signal_hits(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Asked,
) -> Answer {
    let caller = reader(&state, &headers).await?;
    let filter = SignalHitFilter {
        signal: named(&q, "signal").map(str::to_string),
        session_uid: named(&q, "session").map(str::to_string),
        limit: limit_or(&q, DEFAULT_HITS)?,
    };
    let hits = state.store.list_signal_hits(&caller, filter).await;
    answer(StatusCode::OK, hits)
}

async fn test_signal(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(id): PathPart,
) -> Answer {
    let caller = reader_who_posts(&state, &headers).await?;
    let told = state.store.test_signal_rule(&caller, &id).await;
    answer(StatusCode::OK, told)
}

// why: a proposal changes nothing by itself, so any token may make one, and the archive shows an upload token no session
async fn proposer(state: &AppState, headers: &HeaderMap) -> Result<CallerContext, Response> {
    check_protocol_version(headers)?;
    if let Some(caller) = authenticate_change(state, headers).await? {
        return Ok(caller);
    }
    let bearer = extract_bearer(headers).ok_or_else(sign_in_first)?;
    state
        .store
        .verify_bearer_token(&hash_opaque_secret(&bearer))
        .await
        .map_err(refused)?
        .ok_or_else(sign_in_first)
}

async fn preview_signal(State(state): State<AppState>, request: Request) -> Answer {
    let caller = proposer(&state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    let asked: SignalPreviewRequest = body_of(request).await?;
    let found = state.store.preview_signal(&caller, asked).await;
    answer(StatusCode::OK, found)
}

async fn propose_signal(State(state): State<AppState>, request: Request) -> Answer {
    let caller = proposer(&state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    let proposal: NewSignalProposal = body_of(request).await?;
    let made = state.store.propose_signal(&caller, proposal).await;
    answer(StatusCode::CREATED, made)
}

async fn list_proposals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Asked,
) -> Answer {
    let caller = reader(&state, &headers).await?;
    let asked = named(&q, "status");
    let status = ProposalStatus::parse_filter(asked).ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            format!("'{}' is not a status", asked.unwrap_or_default()),
            "Use `pending`, `approved`, `dismissed` or `all`.",
        )
    })?;
    let limit = limit_or(&q, DEFAULT_PROPOSALS)?;
    let found = state
        .store
        .list_signal_proposals(&caller, status, limit)
        .await;
    answer(
        StatusCode::OK,
        found.map(|proposals| json!({ "proposals": proposals })),
    )
}

async fn approve_proposal(
    State(state): State<AppState>,
    PathPart(id): PathPart,
    request: Request,
) -> Answer {
    let caller = writer(&state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    let hint = "Send a JSON object with what to change, like {\"severity\": \"high\"}, or nothing.";
    let edits: ApproveSignalProposal = body_or_nothing(request, MAX_REVIEW_BYTES, hint).await?;
    let done = state
        .store
        .approve_signal_proposal(&caller, &id, edits)
        .await;
    answer(StatusCode::OK, done)
}

async fn dismiss_proposal(
    State(state): State<AppState>,
    PathPart(id): PathPart,
    request: Request,
) -> Answer {
    let caller = writer(&state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    let hint = "Send a JSON object, like {\"review_note\": \"We have this one\"}, or nothing.";
    let why: DismissSignalProposal = body_or_nothing(request, MAX_REVIEW_BYTES, hint).await?;
    let done = state.store.dismiss_signal_proposal(&caller, &id, why).await;
    answer(
        StatusCode::OK,
        done.map(|proposal| json!({ "proposal": proposal })),
    )
}

// why: an upload token must not learn how many sessions there are, and it gets told why instead of being asked to sign in
async fn backfiller(state: &AppState, headers: &HeaderMap) -> Result<CallerContext, Response> {
    check_protocol_version(headers)?;
    if let Some(caller) = authenticate_change(state, headers).await? {
        return Ok(caller);
    }
    let Some(bearer) = extract_bearer(headers) else {
        return Err(sign_in_first());
    };
    let known = state
        .store
        .verify_bearer_token(&hash_opaque_secret(&bearer))
        .await
        .map_err(refused)?;
    Err(match known {
        Some(_) => api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "this token can only upload",
            "Use a token with `--scope read` or `--scope admin`, or sign in at `/login`.",
        ),
        None => sign_in_first(),
    })
}

async fn backfill_signals(State(state): State<AppState>, request: Request) -> Answer {
    let caller = backfiller(&state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    let hint = "Send a JSON object, like {\"limit\": 2000}, or nothing.";
    let asked: BackfillRequest = body_or_nothing(request, MAX_BACKFILL_BYTES, hint).await?;
    // why: a browser that closes meanwhile must not leave a half-finished run without its audit entry
    let run = tokio::spawn(async move { state.store.backfill_signals(&caller, asked).await });
    let done = run.await.map_err(|e| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run it again. What it has added already is kept.",
        )
    })?;
    answer(StatusCode::OK, done)
}

async fn list_datasets(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let caller = reader(&state, &headers).await?;
    answer(StatusCode::OK, state.store.list_datasets(&caller).await)
}

async fn create_dataset(State(state): State<AppState>, request: Request) -> Answer {
    let (caller, dataset) = written::<NewDataset>(&state, request).await?;
    let made = state.store.create_dataset(&caller, dataset).await;
    answer(StatusCode::CREATED, made)
}

async fn list_items(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(dataset): PathPart,
    Query(q): Asked,
) -> Answer {
    let caller = reader(&state, &headers).await?;
    let limit = limit_or(&q, DEFAULT_ITEMS)?;
    let items = state
        .store
        .list_dataset_items(&caller, &dataset, limit, named(&q, "after"))
        .await;
    answer(StatusCode::OK, items)
}

async fn add_item(
    State(state): State<AppState>,
    PathPart(dataset): PathPart,
    request: Request,
) -> Answer {
    let (caller, item) = written::<NewDatasetItem>(&state, request).await?;
    let made = state.store.add_dataset_item(&caller, &dataset, item).await;
    answer(StatusCode::CREATED, made)
}

async fn delete_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Answer {
    let caller = writer(&state, &headers).await?;
    let Path((dataset, uid)) = path.map_err(|e| {
        api_error(
            e.status(),
            E_INVALID_INPUT,
            e.body_text(),
            "Copy the id from `/v1/datasets/{id}/items` again.",
        )
    })?;
    let deleted = state
        .store
        .delete_dataset_item(&caller, &dataset, &uid)
        .await;
    let deleted = deleted.map(|()| json!({ "deleted": true, "item_uid": uid }));
    answer(StatusCode::OK, deleted)
}

async fn list_runs(State(state): State<AppState>, headers: HeaderMap, Query(q): Asked) -> Answer {
    let caller = reader(&state, &headers).await?;
    let limit = limit_or(&q, DEFAULT_RUNS)?;
    let runs = state
        .store
        .list_eval_runs(&caller, named(&q, "dataset"), limit)
        .await;
    answer(StatusCode::OK, runs)
}

async fn create_run(State(state): State<AppState>, request: Request) -> Answer {
    let (caller, run) = written::<NewEvalRun>(&state, request).await?;
    let made = state.store.create_eval_run(&caller, run).await;
    answer(StatusCode::CREATED, made)
}

async fn get_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(uid): PathPart,
) -> Answer {
    let caller = reader(&state, &headers).await?;
    answer(StatusCode::OK, state.store.eval_run(&caller, &uid).await)
}

async fn compare_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Asked,
) -> Answer {
    let caller = reader(&state, &headers).await?;
    let (Some(baseline), Some(candidate)) = (named(&q, "baseline"), named(&q, "candidate")) else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            "a comparison needs two eval runs",
            "Name them like /v1/evals/compare?baseline=<run_uid>&candidate=<run_uid>.",
        ));
    };
    let compared = state
        .store
        .compare_eval_runs(&caller, baseline, candidate)
        .await;
    answer(StatusCode::OK, compared)
}

async fn query_sql(State(state): State<AppState>, request: Request) -> Answer {
    let caller = reader_who_posts(&state, request.headers()).await;
    let (caller, request) = let_in(caller, request).await?;
    let asked: SqlQueryRequest = body_of(request).await?;
    let found = state
        .store
        .query_sql(&caller, &asked.sql, asked.row_limit())
        .await;
    answer(StatusCode::OK, found)
}

struct Tail {
    state: AppState,
    headers: HeaderMap,
    caller: CallerContext,
    live: LiveEvents,
    heartbeat: Interval,
}

impl Tail {
    async fn next(mut self) -> Option<(Result<Event, Infallible>, Self)> {
        loop {
            tokio::select! {
                // why: whoever lost access since the last heartbeat must not hear more, however much is going on
                biased;
                _ = self.heartbeat.tick() => {
                    self.caller = authenticate_any(&self.state, &self.headers).await?;
                    return Some((Ok(Event::default().comment("still here")), self));
                }
                heard = self.live.recv() => match heard {
                    Ok(event) if event.is_visible_to(&self.caller) => {
                        let Ok(told) = Event::default().event(event.name()).json_data(&event.body)
                        else {
                            continue;
                        };
                        return Some((Ok(told), self));
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return None,
                },
            }
        }
    }
}

async fn stream(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let caller = reader(&state, &headers).await?;
    let Some(live) = state.store.live_events() else {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            E_INTERNAL,
            "too many live streams are open, or the server is stopping",
            "Close a stream you no longer need and try again in a minute.",
        ));
    };
    if caller.role.can_audit_private() {
        state
            .store
            .append_audit(NewAuditEntry {
                actor_type: caller.actor_type.clone(),
                actor_id: caller.actor_id.clone(),
                actor_handle: caller.actor_handle.clone(),
                action: "stream.open".into(),
                target_type: None,
                target_id: None,
                outcome: "allow".into(),
                detail_json: json!({ "includes_private": true }).to_string(),
            })
            .await
            .map_err(refused)?;
    }
    let mut heartbeat = interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let tail = Tail {
        state: state.clone(),
        headers,
        caller,
        live,
        heartbeat,
    };
    let mut answer = with_protocol_header(Sse::new(unfold(tail, Tail::next)).into_response());
    // why: nginx holds an answer back until it is complete, unless this tells it not to
    let unbuffered = HeaderName::from_static("x-accel-buffering");
    answer
        .headers_mut()
        .insert(unbuffered, HeaderValue::from_static("no"));
    Ok(answer)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;

    use tapekeep_auth::{
        AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher,
        mint_scoped_token,
    };
    use tapekeep_schema::Visibility;
    use tapekeep_store::{ArchiveStore, NewTokenParams, SqliteStore};

    use super::*;

    #[tokio::test]
    async fn a_live_stream_ends_once_its_token_is_revoked() {
        let store: Arc<dyn ArchiveStore> = Arc::new(SqliteStore::open_in_memory().unwrap());
        let team = store.ensure_team("t", "T", Visibility::Team).await.unwrap();
        let owner = OperatorRole::Owner;
        let made = store
            .create_operator("owner", "phc", owner, &team.team_id)
            .await;
        let owner = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: made.unwrap().operator_id,
            actor_handle: "owner".into(),
            role: owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let token = mint_scoped_token(TokenScope::Read);
        let new = NewTokenParams {
            token_id: &token.token_id,
            token_hash: &token.token_hash,
            token_prefix: &token.prefix,
            owner_operator_id: &owner.actor_id,
            team_id: &team.team_id,
            actor_handle: "ann",
            scope: TokenScope::Read,
            allowed_repos: None,
            expires_at: None,
        };
        store.insert_token(new, &owner).await.unwrap();
        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", token.plaintext);
        headers.insert("authorization", bearer.parse().unwrap());
        let window = Duration::from_secs(60);
        let state = AppState {
            store: Arc::clone(&store),
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 1),
            rate_limiter: AuthRateLimiter::new(window, 5, window),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "sqlite".into(),
            binary_sha256: String::new(),
            secure_cookies: false,
            tokens_css: String::new(),
            trusted_proxies: Vec::new(),
            public_url: None,
            mcp_oauth: Default::default(),
        };
        let mut tail = Tail {
            caller: authenticate_any(&state, &headers).await.unwrap(),
            live: store.live_events().unwrap(),
            heartbeat: interval(Duration::from_millis(5)),
            state,
            headers,
        };
        for _ in 0..3 {
            (_, tail) = tail.next().await.unwrap();
        }
        store.revoke_token(&token.token_id, &owner).await.unwrap();
        assert!(tail.next().await.is_none());
    }
}
