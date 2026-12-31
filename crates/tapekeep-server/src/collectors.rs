use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{SecondsFormat, Utc};
use tapekeep_auth::{TokenScope, hash_opaque_secret};
use tapekeep_schema::collectors::{
    CollectorStatus, HeartbeatAck, HeartbeatRequest, MAX_HEARTBEAT_BYTES,
};
use tapekeep_schema::{E_AUTH_REQUIRED, E_FORBIDDEN, E_INVALID_INPUT};
use tapekeep_store::{CallerContext, NewHeartbeat};

use crate::observability::{Answer, answer, reader, refused};
use crate::{
    AppState, OptionalPeerIp, api_error, check_protocol_version, discard, extract_bearer,
    report_refused_token, with_protocol_header,
};

const HINT: &str = "Send a small JSON object, like {\"status\": \"active\"}.";

fn bad_request(why: impl Into<String>) -> Response {
    api_error(StatusCode::BAD_REQUEST, E_INVALID_INPUT, why, HINT)
}

async fn uploader(
    state: &AppState,
    peer: OptionalPeerIp,
    headers: &HeaderMap,
) -> Result<CallerContext, Response> {
    check_protocol_version(headers)?;
    let Some(bearer) = extract_bearer(headers) else {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "missing Authorization: Bearer token",
            "Mint an ingest token with `tapekeepd token mint --handle <user> --scope ingest`.",
        ));
    };
    let hash = hash_opaque_secret(&bearer);
    let Some(caller) = state
        .store
        .verify_bearer_token(&hash)
        .await
        .map_err(refused)?
    else {
        report_refused_token(state, headers, peer.0, &hash).await;
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "this upload token is unknown, revoked or expired",
            "Run `tapekeep login --url <server> --token <new-token>` to supply an active ingest token.",
        ));
    };
    match caller.token_scope {
        Some(TokenScope::Ingest | TokenScope::Admin) => Ok(caller),
        _ => Err(api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "token lacks ingest scope",
            "Use a token with `--scope ingest`.",
        )),
    }
}

async fn told(body: Body) -> Result<NewHeartbeat, Response> {
    let Ok(body) = to_bytes(body, MAX_HEARTBEAT_BYTES).await else {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            E_INVALID_INPUT,
            format!("a heartbeat may have at most {MAX_HEARTBEAT_BYTES} bytes"),
            HINT,
        ));
    };
    let told: HeartbeatRequest = if body.trim_ascii().is_empty() {
        HeartbeatRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("invalid JSON: {e}")))?
    };
    let status = match told.status.as_deref() {
        None => CollectorStatus::default(),
        Some(status) => CollectorStatus::parse_str(status)
            .ok_or_else(|| bad_request("status must be active or stopped"))?,
    };
    Ok(NewHeartbeat {
        client_id: told.client_id,
        status,
        collector_version: told.collector_version,
    })
}

pub(crate) async fn heartbeat(
    State(state): State<AppState>,
    peer: OptionalPeerIp,
    headers: HeaderMap,
    body: Body,
) -> Answer {
    let caller = match uploader(&state, peer, &headers).await {
        Ok(caller) => caller,
        Err(refused) => {
            discard(body, MAX_HEARTBEAT_BYTES).await;
            return Err(refused);
        }
    };
    let beat = told(body).await?;
    state
        .store
        .note_heartbeat(&caller, beat)
        .await
        .map_err(refused)?;
    let ack = HeartbeatAck {
        ok: true,
        server_time: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    };
    Ok(with_protocol_header(Json(ack).into_response()))
}

pub(crate) async fn status(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let caller = reader(&state, &headers).await?;
    answer(StatusCode::OK, state.store.collectors_status(&caller).await)
}
