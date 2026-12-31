mod collectors;
pub mod console;
pub mod mcp_oauth;
mod observability;
pub mod own_server;
pub mod tokens_css;

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::rejection::{FormRejection, JsonRejection};
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use futures_util::FutureExt;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::json;
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher,
    SESSION_COOKIE_NAME, TokenScope, build_clear_session_cookie_header,
    build_session_cookie_header, hash_opaque_secret, hash_password_sync, mint_scoped_token,
    mint_session_cookie_token,
};
use tapekeep_export::{ExportFormat, export_sessions};
use tapekeep_mcp::{McpAnswer, answer_mcp};
use tapekeep_schema::account::is_valid_handle;
use tapekeep_schema::{
    ApiErrorEnvelope, BatchEnvelope, DAMAGED_ENTRIES_HEADER, DEFAULT_WORKSPACE_ID, E_AUTH_REQUIRED,
    E_CONFLICT, E_FORBIDDEN, E_INTERNAL, E_INVALID_INPUT, E_NOT_FOUND, E_PROTOCOL_MISMATCH,
    EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, MAX_BATCH_BYTES, PROTOCOL_HEADER,
    PROTOCOL_VERSION, RedactionProof, SchemaError, SessionUpsert, ToolCallRecord, ToolStatus,
    UsageRecord, Visibility, WIRE_SCHEMA_VERSION, derive_error_fingerprint, derive_event_uid,
    derive_session_uid, zstd_decompress_bounded,
};
use tapekeep_store::{
    ArchiveStore, CallerContext, MAX_EVENTS_PER_PAGE, NewAuditEntry, PageStart, SessionDetail,
    SessionFilter, SessionKind, SessionSummary, StoreError, count_unreadable, load_family,
    load_session, load_session_list, with_families,
};

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<dyn ArchiveStore>,
    pub hasher: PasswordHasher,
    pub rate_limiter: AuthRateLimiter,
    pub mcp_signer: McpSessionSigner,
    pub backend_label: String,
    pub binary_sha256: String,
    pub secure_cookies: bool,
    pub tokens_css: String,
    pub trusted_proxies: Vec<String>,
    pub public_url: Option<String>,
    pub mcp_oauth: mcp_oauth::McpOauth,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("backend_label", &self.backend_label)
            .field("secure_cookies", &self.secure_cookies)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("public_url", &self.public_url)
            .finish_non_exhaustive()
    }
}

struct OptionalPeerIp(Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPeerIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        Ok(Self(ip))
    }
}

struct PathPart(String);

impl<S: Send + Sync> FromRequestParts<S> for PathPart {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        match Path::<String>::from_request_parts(parts, state).await {
            Ok(Path(part)) => Ok(Self(part)),
            Err(e) => Err(api_error(
                e.status(),
                E_INVALID_INPUT,
                e.body_text(),
                "Copy the id from `/v1/sessions` or `/settings/admin` again.",
            )),
        }
    }
}

async fn unknown_path() -> Response {
    api_error(
        StatusCode::NOT_FOUND,
        E_NOT_FOUND,
        "there is nothing at this address",
        "See /v1/openapi.json for the API, or open /sessions in a browser.",
    )
}

async fn wrong_method() -> Response {
    api_error(
        StatusCode::METHOD_NOT_ALLOWED,
        E_INVALID_INPUT,
        "this address does not take this HTTP method",
        "The Allow header names the methods it takes. See /v1/openapi.json.",
    )
}

pub fn build_router(state: AppState) -> Router {
    answer_panics(routes().with_state(state))
}

// why: a bug that one request runs into must not take the archive away from everyone else
fn answer_panics(router: Router) -> Router {
    router.layer(from_fn(|request: Request, next: Next| async move {
        AssertUnwindSafe(next.run(request))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    E_INTERNAL,
                    "the server ran into a bug while answering this request",
                    "Other requests are not affected. The server's log says where it happened.",
                )
            })
    }))
}

fn routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/assets/tokens.css", get(serve_tokens_css))
        .route("/assets/theme-init.js", get(serve_theme_init_js))
        .route("/assets/console.css", get(serve_console_css))
        .route("/assets/console.js", get(serve_console_js))
        .route("/assets/mark.svg", get(serve_console_mark_light))
        .route("/assets/mark-dark.svg", get(serve_console_mark_dark))
        .route(
            "/assets/hero-constellation.svg",
            get(serve_console_constellation),
        )
        .route(
            "/fonts/ibm-plex-sans-latin-400-normal.woff2",
            get(|| async { serve_console_font(console::CONSOLE_FONT_SANS_400) }),
        )
        .route(
            "/fonts/ibm-plex-sans-latin-500-normal.woff2",
            get(|| async { serve_console_font(console::CONSOLE_FONT_SANS_500) }),
        )
        .route(
            "/fonts/ibm-plex-mono-latin-400-normal.woff2",
            get(|| async { serve_console_font(console::CONSOLE_FONT_MONO_400) }),
        )
        .route(
            "/fonts/ibm-plex-mono-latin-500-normal.woff2",
            get(|| async { serve_console_font(console::CONSOLE_FONT_MONO_500) }),
        )
        .route("/favicon.svg", get(serve_console_favicon_svg))
        .route("/favicon.ico", get(serve_console_favicon_ico))
        .route("/", get(root_redirect))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout_submit))
        .route("/sessions", get(console_protected_spa))
        .route("/session/{uid}", get(console_protected_spa))
        .route("/failures", get(console_protected_spa))
        .route("/signals", get(console_protected_spa))
        .route("/evals", get(console_protected_spa))
        .route("/sql", get(console_protected_spa))
        .route("/settings/admin", get(console_admin_spa))
        .route("/v1/openapi.json", get(api_openapi))
        .route("/v1/me", get(api_me))
        .route("/v1/admin/overview", get(api_admin_overview))
        .route("/v1/admin/tokens", post(api_mint_token))
        .route("/v1/ingest/batches", post(api_ingest_batch))
        .route("/v1/collector/heartbeat", post(collectors::heartbeat))
        .route("/v1/collectors/status", get(collectors::status))
        .route("/v1/sessions", get(api_list_sessions))
        .route("/v1/sessions/{uid}", get(api_get_session))
        .route("/v1/failures", get(api_top_failures))
        .route("/v1/stats", get(api_stats))
        .route("/v1/session-counts", get(api_session_counts))
        .route("/v1/sessions/{uid}/family", get(api_session_family))
        .route("/v1/export", get(api_export))
        .route("/v1/admin/tokens/{id}/revoke", post(api_revoke_token))
        .route("/mcp", post(mcp_endpoint))
        .merge(observability::routes())
        .merge(mcp_oauth::routes())
        .fallback(unknown_path)
        .method_not_allowed_fallback(wrong_method)
}

fn with_protocol_header(mut resp: Response) -> Response {
    let name = HeaderName::from_static("x-tapekeep-protocol");
    if let Ok(val) = HeaderValue::from_str(&PROTOCOL_VERSION.to_string()) {
        resp.headers_mut().insert(name, val);
    }
    resp
}

fn api_error(status: StatusCode, code: &str, message: impl Into<String>, hint: &str) -> Response {
    with_protocol_header((status, Json(ApiErrorEnvelope::new(code, message, hint))).into_response())
}

fn unreadable_body(refused: &JsonRejection) -> Response {
    api_error(
        refused.status(),
        E_INVALID_INPUT,
        refused.body_text(),
        "Send a JSON body with the header Content-Type: application/json.",
    )
}

const MAX_BODY_OF_UNKNOWN_SENDER: usize = 2 * 1024 * 1024;
const DISCARD_FOR: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_IDEMPOTENCY_KEY_BYTES: usize = 200;

fn check_protocol_version(headers: &HeaderMap) -> Result<(), Response> {
    if let Some(raw) = headers
        .get(PROTOCOL_HEADER)
        .or_else(|| headers.get("x-tapekeep-protocol"))
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if trimmed != PROTOCOL_VERSION.to_string() {
            return Err(api_error(
                StatusCode::UPGRADE_REQUIRED,
                E_PROTOCOL_MISMATCH,
                format!(
                    "unsupported {PROTOCOL_HEADER} '{trimmed}' (server supports major version {PROTOCOL_VERSION})"
                ),
                "Upgrade tapekeep CLI or tapekeepd so both share major protocol version 1.",
            ));
        }
    }
    Ok(())
}

async fn readyz(State(state): State<AppState>) -> Response {
    match state.store.diagnostics().await {
        Ok(d) if d.integrity_ok => with_protocol_header(
            (
                StatusCode::OK,
                Json(json!({
                    "ready": true,
                    "service": "tapekeepd",
                    "protocol": PROTOCOL_VERSION,
                    "backend": d.backend,
                    "schema_version": d.schema_version,
                })),
            )
                .into_response(),
        ),
        Ok(d) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            E_INTERNAL,
            format!("storage integrity check failed ({})", d.backend),
            "Run `tapekeepd doctor --bundle` and restore a clean snapshot if needed.",
        ),
        Err(e) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            E_INTERNAL,
            e.to_string(),
            "Check database path permissions or PostgreSQL connectivity with `tapekeepd check`.",
        ),
    }
}

async fn metrics(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    // why: a proxy that adds no forwarding header looks exactly like a request made on the server
    let behind_proxy =
        state.secure_cookies || state.public_url.is_some() || !state.trusted_proxies.is_empty();
    if behind_proxy || !is_direct_local_request(&headers, peer_ip) {
        let Some(caller) = authenticate_any(&state, &headers).await else {
            return api_error(
                StatusCode::UNAUTHORIZED,
                E_AUTH_REQUIRED,
                "metrics need an admin login",
                "Pass an admin bearer token. Only a server without --trusted-proxies, --public-url and --secure-cookies answers local requests without one.",
            );
        };
        if !caller.role.can_manage_box() {
            return api_error(
                StatusCode::FORBIDDEN,
                E_FORBIDDEN,
                "admin role required for remote /metrics access",
                "Mint an admin-scoped token for your monitoring.",
            );
        }
    }
    match state.store.diagnostics().await {
        Ok(d) => {
            let body = format!(
                "# HELP tapekeep_sessions_total Total archived coding-agent sessions.\n\
                 # TYPE tapekeep_sessions_total gauge\n\
                 tapekeep_sessions_total {}\n\
                 # HELP tapekeep_events_total Total archived events.\n\
                 # TYPE tapekeep_events_total gauge\n\
                 tapekeep_events_total {}\n\
                 # HELP tapekeep_storage_bytes Archive storage size in bytes.\n\
                 # TYPE tapekeep_storage_bytes gauge\n\
                 tapekeep_storage_bytes {}\n\
                 # HELP tapekeep_operators_total Total operator accounts.\n\
                 # TYPE tapekeep_operators_total gauge\n\
                 tapekeep_operators_total {}\n\
                 # HELP tapekeep_active_tokens_total Active non-revoked bearer tokens.\n\
                 # TYPE tapekeep_active_tokens_total gauge\n\
                 tapekeep_active_tokens_total {}\n\
                 # HELP tapekeep_workspace_sessions Archived sessions per workspace.\n\
                 # TYPE tapekeep_workspace_sessions gauge\n\
                 tapekeep_workspace_sessions{{workspace_id=\"{DEFAULT_WORKSPACE_ID}\"}} {}\n",
                d.sessions_count,
                d.events_count,
                d.storage_bytes,
                d.operators_count,
                d.active_tokens_count,
                d.sessions_count
            );
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    "text/plain; version=0.0.4; charset=utf-8",
                )],
                body,
            )
                .into_response()
        }
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect database health.",
        ),
    }
}

async fn api_openapi(State(state): State<AppState>) -> Response {
    let spec = api_description(state.public_url.as_deref());
    with_protocol_header((StatusCode::OK, Json(spec)).into_response())
}

fn api_description(public_url: Option<&str>) -> serde_json::Value {
    let servers = public_url
        .map(|u| json!([{ "url": u }]))
        .unwrap_or_else(|| json!([]));
    let mut spec = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Tapekeep Archive API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Self-hosted passive AI coding-harness trace archive API."
        },
        "servers": servers,
        "paths": {
            "/healthz": { "get": { "summary": "Liveness check" } },
            "/readyz": { "get": { "summary": "Storage readiness check" } },
            "/metrics": { "get": { "summary": "OpenMetrics usage and storage counters" } },
            "/v1/openapi.json": { "get": { "summary": "This list of paths, as OpenAPI 3.1" } },
            "/v1/me": { "get": { "summary": "Who the token or the signed-in browser belongs to, and what it may do" } },
            "/v1/ingest/batches": { "post": { "summary": "Idempotently ingest a zstd-compressed redacted batch" } },
            "/v1/collector/heartbeat": { "post": { "summary": "A collector says that it is active or stopped. Needs an ingest token, whose owner it counts for. An upload counts as one too" } },
            "/v1/collectors/status": { "get": { "summary": "Whether you and the developers of your team are recording, stopped, offline or never uploaded, with the last upload of each" } },
            "/v1/sessions": { "get": { "summary": "Search and list archived sessions, each with its signals, average score, duration and cost; `kind` keeps main sessions or sub-agents, `signal` keeps those that a rule matched, by its name or id, `family=true` adds how many sub-agents each has and the chats it belongs to" } },
            "/v1/sessions/{uid}": { "get": { "summary": "Inspect one archived session turn by turn" } },
            "/v1/failures": { "get": { "summary": "Aggregate top recurring tool errors" } },
            "/v1/stats": { "get": { "summary": "Aggregate archive session, token, and storage stats" } },
            "/v1/sessions/{uid}/family": { "get": { "summary": "The chats a sub-agent belongs to, and the sub-agents and forks of a session" } },
            "/v1/session-counts": { "get": { "summary": "Count main sessions and sub-agents by developer, harness and repository. Pass q to count what a search finds" } },
            "/v1/export": { "get": { "summary": "Export slices as jsonl, parquet, chat-openai, chat-anthropic, eval-cases, or raw-bundle" } },
            "/v1/admin/overview": { "get": { "summary": "People, tokens and the audit log. Needs an owner or admin" } },
            "/v1/admin/tokens": { "post": { "summary": "Make a token for `actor_handle` with one `scope`: ingest, read, mcp_read, export or admin. read, mcp_read and export allow the same reading. The answer shows it once" } },
            "/v1/admin/tokens/{id}/revoke": { "post": { "summary": "Atomically revoke a scoped bearer token" } },
            "/mcp": { "post": { "summary": "Streamable HTTP MCP endpoint. Its tools only read, except propose_signal, which files a signal rule for an owner or admin to review. A 401 names where to sign in, so MCP clients can open the browser" } },
            "/.well-known/oauth-protected-resource": { "get": { "summary": "Where MCP clients sign in for /mcp (RFC 9728)" } },
            "/.well-known/oauth-protected-resource/mcp": { "get": { "summary": "The same, at the address RFC 9728 gives for /mcp" } },
            "/.well-known/oauth-authorization-server": { "get": { "summary": "OAuth endpoints and what they support (RFC 8414)" } },
            "/oauth/register": { "post": { "summary": "Register an MCP client (RFC 7591). Kept in memory for 24 hours" } },
            "/oauth/authorize": {
                "get": { "summary": "Page where a person signs in and approves an MCP client. Needs PKCE S256" },
                "post": { "summary": "Approve or deny from that page" }
            },
            "/oauth/token": { "post": { "summary": "Exchange the one-time code for an `mcp_read` token" } }
        }
    });
    if let (Some(paths), serde_json::Value::Object(more)) =
        (spec["paths"].as_object_mut(), observability::describe())
    {
        paths.extend(more);
    }
    spec
}

async fn healthz(State(state): State<AppState>, proof: own_server::Proof) -> Response {
    let (status, mut body) = match state.store.health_check().await {
        Ok(()) => (
            StatusCode::OK,
            json!({
                "ok": true,
                "service": "tapekeepd",
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
                "backend": state.backend_label,
                "binary_sha256": state.binary_sha256,
            }),
        ),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    };
    if let Some(proof) = proof.0 {
        body["proof"] = proof.into();
    }
    (status, Json(body)).into_response()
}

async fn serve_tokens_css(State(state): State<AppState>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        state.tokens_css,
    )
        .into_response()
}

async fn serve_console_css() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        console::CONSOLE_CSS,
    )
        .into_response()
}

async fn serve_console_js() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        console::decode_console_js(),
    )
        .into_response()
}

async fn serve_theme_init_js() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        console::CONSOLE_THEME_INIT_JS,
    )
        .into_response()
}

async fn serve_console_mark_light() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        console::CONSOLE_MARK_LIGHT_SVG,
    )
        .into_response()
}

async fn serve_console_mark_dark() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        console::CONSOLE_MARK_DARK_SVG,
    )
        .into_response()
}

async fn serve_console_favicon_svg() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        console::CONSOLE_FAVICON_SVG,
    )
        .into_response()
}

async fn serve_console_favicon_ico() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        console::CONSOLE_FAVICON_ICO,
    )
        .into_response()
}

async fn serve_console_constellation() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        console::CONSOLE_CONSTELLATION_SVG,
    )
        .into_response()
}

fn serve_console_font(bytes: &'static [u8]) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

fn console_spa_response(status: StatusCode) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, console::CONSOLE_STRICT_CSP),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "strict-origin-when-cross-origin"),
        ],
        console::CONSOLE_INDEX_HTML,
    )
        .into_response()
}

fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("application/json"))
}

async fn root_redirect() -> Redirect {
    Redirect::temporary("/sessions")
}

async fn login_page() -> Response {
    console_spa_response(StatusCode::OK)
}

#[derive(Deserialize)]
struct LoginForm {
    handle: String,
    password: String,
}

async fn login_submit(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    form: Result<Form<LoginForm>, FormRejection>,
) -> Response {
    if let Err(r) = check_same_origin(&state, &headers) {
        return r;
    }
    let form = match form {
        Ok(Form(form)) => form,
        Err(e) => {
            return api_error(
                e.status(),
                E_INVALID_INPUT,
                e.body_text(),
                "Send `handle` and `password` as a form (application/x-www-form-urlencoded), or sign in at /login.",
            );
        }
    };
    let handle_norm = form.handle.trim().to_ascii_lowercase();
    let ip = extract_client_ip(&headers, peer_ip, &state.trusted_proxies);
    let json_client = wants_json(&headers);

    // why: nobody can have a name that breaks the rules, so it is not looked up, kept or written down
    let handle = is_valid_handle(&handle_norm).then_some(handle_norm.as_str());
    let shown_handle = handle.unwrap_or("(not a valid username)");

    let mut attempt = state.rate_limiter.start_attempt(&ip, handle);
    // why: `tapekeepd reset-password` runs in another process, and only the stored password shows it here
    if attempt.is_err()
        && let Some(handle) = handle
        && let Ok(Some(op)) = state.store.find_operator_by_handle(handle).await
        && state
            .rate_limiter
            .forget_tries_at_old_password(&ip, handle, &op.password_hash)
    {
        attempt = state.rate_limiter.start_attempt(&ip, Some(handle));
    }
    if let Err(tapekeep_auth::AuthError::RateLimited {
        retry_after_secs,
        is_first_refusal,
    }) = attempt
    {
        if is_first_refusal {
            let _ = state
                .store
                .append_audit(NewAuditEntry {
                    actor_type: "operator".into(),
                    actor_id: "unknown".into(),
                    actor_handle: shown_handle.into(),
                    action: "auth.login".into(),
                    target_type: None,
                    target_id: None,
                    outcome: "deny_rate_limit".into(),
                    detail_json: format!(r#"{{"retry_after":{retry_after_secs}}}"#),
                })
                .await;
        }
        let mut resp = if json_client {
            api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "E_RATE_LIMITED",
                "Too many sign-in attempts. Please wait and try again.",
                "Wait for Retry-After seconds before attempting login again.",
            )
        } else {
            console_spa_response(StatusCode::TOO_MANY_REQUESTS)
        };
        if let Ok(v) = HeaderValue::from_str(&retry_after_secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let found = match handle {
        Some(handle) => state.store.find_operator_by_handle(handle).await,
        None => Ok(None),
    };
    let op = match found {
        Ok(Some(o)) => o,
        _ => {
            state.hasher.verify_for_nobody(form.password).await;
            let _ = state
                .store
                .append_audit(NewAuditEntry {
                    actor_type: "operator".into(),
                    actor_id: "unknown".into(),
                    actor_handle: shown_handle.into(),
                    action: "auth.login".into(),
                    target_type: None,
                    target_id: None,
                    outcome: "deny_auth".into(),
                    detail_json: r#"{"reason":"invalid_credentials"}"#.into(),
                })
                .await;
            return if json_client {
                api_error(
                    StatusCode::UNAUTHORIZED,
                    E_AUTH_REQUIRED,
                    "Invalid handle or password.",
                    "Verify credentials or reset over SSH with `tapekeepd reset-password`.",
                )
            } else {
                console_spa_response(StatusCode::UNAUTHORIZED)
            };
        }
    };

    state
        .rate_limiter
        .forget_tries_at_old_password(&ip, &op.handle, &op.password_hash);
    let verified = state
        .hasher
        .verify_password(form.password, op.password_hash.clone())
        .await
        .unwrap_or(false);
    let (raw_cookie, cookie_hash) = mint_session_cookie_token();
    let max_age_secs = 8 * 3600;
    let exp = Utc::now() + Duration::seconds(max_age_secs);
    let signed_in = if verified {
        state
            .store
            .create_operator_session(&op, &cookie_hash, exp, &ip)
            .await
    } else {
        Err(StoreError::Unauthorized("wrong password".into()))
    };
    if matches!(signed_in, Err(StoreError::Unauthorized(_))) {
        // why: only somebody who knows the password learns that this account exists and is disabled
        let disabled = verified && op.disabled_at.is_some();
        let (reason, message, hint) = if disabled {
            (
                "account_disabled",
                "This account is disabled.",
                "Ask your admin to enable it again.",
            )
        } else {
            (
                "bad_password",
                "Invalid handle or password.",
                "Verify credentials or reset over SSH with `tapekeepd reset-password`.",
            )
        };
        let _ = state
            .store
            .append_audit(NewAuditEntry {
                actor_type: "operator".into(),
                actor_id: op.operator_id,
                actor_handle: op.handle,
                action: "auth.login".into(),
                target_type: None,
                target_id: None,
                outcome: "deny_auth".into(),
                detail_json: format!(r#"{{"reason":"{reason}"}}"#),
            })
            .await;
        return if json_client {
            api_error(StatusCode::UNAUTHORIZED, E_AUTH_REQUIRED, message, hint)
        } else {
            console_spa_response(StatusCode::UNAUTHORIZED)
        };
    }

    // why: the password was right, so a full disk must not count as a wrong try
    state.rate_limiter.record_success(&ip, &handle_norm);
    if let Err(e) = signed_in {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect database health.",
        );
    }
    let _ = state
        .store
        .append_audit(NewAuditEntry {
            actor_type: "operator".into(),
            actor_id: op.operator_id,
            actor_handle: op.handle.clone(),
            action: "auth.login".into(),
            target_type: None,
            target_id: None,
            outcome: "allow".into(),
            detail_json: "{}".into(),
        })
        .await;

    let cookie = build_session_cookie_header(&raw_cookie, state.secure_cookies, max_age_secs);
    let mut resp = if json_client {
        (
            StatusCode::OK,
            Json(json!({ "ok": true, "handle": op.handle })),
        )
            .into_response()
    } else {
        Redirect::to("/sessions").into_response()
    };
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn logout_submit(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_same_origin(&state, &headers) {
        return r;
    }
    if let Some(raw) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        let hash = hash_opaque_secret(&raw);
        let _ = state.store.revoke_operator_session(&hash).await;
    }
    let clear = build_clear_session_cookie_header(state.secure_cookies);
    let mut resp = if wants_json(&headers) {
        (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
    } else {
        Redirect::to("/login").into_response()
    };
    if let Ok(v) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn console_protected_spa(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if authenticate_browser(&state, &headers).await.is_none() {
        return Redirect::to("/login").into_response();
    }
    console_spa_response(StatusCode::OK)
}

async fn console_admin_spa(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(caller) = authenticate_browser(&state, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if !caller.role.can_manage_box() {
        return (StatusCode::FORBIDDEN, "Admin role required").into_response();
    }
    console_spa_response(StatusCode::OK)
}

async fn api_me(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let caller = if let Some(bearer) = extract_bearer(&headers) {
        let hash = hash_opaque_secret(&bearer);
        state.store.verify_bearer_token(&hash).await.ok().flatten()
    } else {
        authenticate_browser(&state, &headers).await
    };
    let Some(caller) = caller else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "authentication required",
            "Sign in at /login or pass an Authorization: Bearer token.",
        );
    };
    with_protocol_header(
        (
            StatusCode::OK,
            Json(json!({
                "actor_handle": caller.actor_handle,
                "role": caller.role.as_str(),
                "token_scope": caller.token_scope.map(|s| s.as_str()),
                "backend": state.backend_label,
                "version": env!("CARGO_PKG_VERSION"),
                "can_manage": caller.role.can_manage_box() && caller.token_scope.is_none_or(|s| s == TokenScope::Admin),
            })),
        )
            .into_response(),
    )
}

async fn api_admin_overview(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "authentication required",
            "Sign in as an owner/admin operator.",
        );
    };
    if !caller.role.can_manage_box() {
        return api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "admin role required",
            "Only owner or admin operators may access token and audit management.",
        );
    }
    let operators = state
        .store
        .list_operators(Some(&caller))
        .await
        .unwrap_or_default();
    let tokens = state.store.list_tokens(&caller).await.unwrap_or_default();
    let audits = state
        .store
        .list_audit(&caller, 100)
        .await
        .unwrap_or_default();
    with_protocol_header(
        (
            StatusCode::OK,
            Json(json!({
                "operators": operators,
                "tokens": tokens,
                "audits": audits,
            })),
        )
            .into_response(),
    )
}

#[derive(Deserialize)]
struct MintTokenRequest {
    actor_handle: String,
    scope: String,
}

async fn api_mint_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Result<Json<MintTokenRequest>, JsonRejection>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let caller = match authenticate_change(&state, &headers).await {
        Ok(caller) => caller,
        Err(r) => return r,
    };
    let Some(caller) = caller else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "authentication required",
            "Sign in as an owner/admin operator.",
        );
    };
    if !caller.role.can_manage_box() {
        return api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "admin role required",
            "Only owner or admin operators may mint scoped tokens.",
        );
    }
    let req = match req {
        Ok(Json(req)) => req,
        Err(e) => return unreadable_body(&e),
    };
    let Some(scope) = TokenScope::parse_str(&req.scope) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            format!("invalid token scope '{}'", req.scope),
            "Use one of: ingest, read, mcp_read, export, admin.",
        );
    };
    let Some(team_id) = caller.team_ids.first().cloned() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            "operator is not assigned to a team",
            "Run `tapekeepd init` to bind the operator to a team.",
        );
    };
    let minted = mint_scoped_token(scope);
    match state
        .store
        .insert_token(
            tapekeep_store::NewTokenParams {
                token_id: &minted.token_id,
                token_hash: &minted.token_hash,
                token_prefix: &minted.prefix,
                owner_operator_id: &caller.actor_id,
                team_id: &team_id,
                actor_handle: req.actor_handle.trim(),
                scope,
                allowed_repos: caller.allowed_repos.as_deref(),
                expires_at: None,
            },
            &caller,
        )
        .await
    {
        Ok(_) => with_protocol_header(
            (
                StatusCode::CREATED,
                Json(json!({
                    "token_id": minted.token_id,
                    "scope": scope.as_str(),
                    "plaintext": minted.plaintext,
                })),
            )
                .into_response(),
        ),
        Err(StoreError::Forbidden(why)) => api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            why,
            "Ask an owner, or make an ingest token.",
        ),
        Err(StoreError::Conflict(why)) => api_error(
            StatusCode::CONFLICT,
            E_CONFLICT,
            why,
            "Make the token in the name of someone who still works here.",
        ),
        Err(StoreError::Unauthorized(why)) => api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            why,
            "Ask whoever runs the server to enable you again.",
        ),
        Err(e) => api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            e.to_string(),
            "Verify actor handle format and retry.",
        ),
    }
}

fn too_large() -> Response {
    api_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        E_INVALID_INPUT,
        format!("batch is larger than {} MiB", MAX_BATCH_BYTES >> 20),
        "Send it in smaller parts.",
    )
}

fn unreadable_batch(why: String) -> Response {
    api_error(
        StatusCode::UNPROCESSABLE_ENTITY,
        E_INVALID_INPUT,
        why,
        "Send one batch as JSON, as `tapekeep` does. With Content-Encoding: zstd it has to be compressed.",
    )
}

async fn discard(mut body: Body, max_bytes: usize) {
    let mut left = max_bytes;
    let read = async {
        while let Some(Ok(frame)) = body.frame().await {
            let size = frame.data_ref().map_or(0, Bytes::len);
            if size > left {
                break;
            }
            left -= size;
        }
    };
    let _ = tokio::time::timeout(DISCARD_FOR, read).await;
}

// why: anybody can send a made-up token, so nothing else from the request is written down, and not every time
async fn report_refused_token(
    state: &AppState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    token_hash: &[u8],
) {
    let address = extract_client_ip(headers, peer_ip, &state.trusted_proxies);
    if !state.rate_limiter.should_report_token(&address) {
        return;
    }
    let stopped = state.store.find_stopped_token(token_hash).await;
    let (actor_id, actor_handle, outcome, reason) = match stopped {
        Ok(Some(token)) => (
            token.token_id,
            token.actor_handle,
            "deny_revoked",
            "token_revoked_or_expired",
        ),
        _ => (
            "unknown".into(),
            "unknown".into(),
            "deny_auth",
            "unknown_token",
        ),
    };
    let _ = state
        .store
        .append_audit(NewAuditEntry {
            actor_type: "token".into(),
            actor_id,
            actor_handle,
            action: "ingest.batch".into(),
            target_type: None,
            target_id: None,
            outcome: outcome.into(),
            detail_json: json!({ "reason": reason, "address": address }).to_string(),
        })
        .await;
}

async fn api_ingest_batch(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(bearer) = extract_bearer(&headers) else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "missing Authorization: Bearer token",
            "Mint an ingest token with `tapekeepd token mint --handle <user> --scope ingest`.",
        );
    };
    let token_hash = hash_opaque_secret(&bearer);
    match state.store.verify_bearer_token(&token_hash).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            report_refused_token(&state, &headers, peer_ip, &token_hash).await;
            // why: while the sender is still writing, closing would show it a broken connection and not this answer
            discard(body, MAX_BODY_OF_UNKNOWN_SENDER).await;
            return api_error(
                StatusCode::UNAUTHORIZED,
                E_AUTH_REQUIRED,
                "this upload token is unknown, revoked or expired",
                "Run `tapekeep login --url <server> --token <new-token>` to supply an active ingest token.",
            );
        }
        // why: a 401 would make every computer pause its uploads because the database had a problem
        Err(e) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                E_INTERNAL,
                e.to_string(),
                "Run `tapekeepd doctor` on the archive host to inspect storage health.",
            );
        }
    }

    let idem_key = match headers.get("idempotency-key").map(HeaderValue::as_bytes) {
        Some(raw) if !raw.trim_ascii().is_empty() => raw.trim_ascii(),
        _ => {
            return api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                E_INVALID_INPUT,
                "missing Idempotency-Key header",
                "Include an Idempotency-Key header on every POST /v1/ingest/batches request.",
            );
        }
    };
    let idem_key = match std::str::from_utf8(idem_key) {
        Ok(key)
            if key.len() <= MAX_IDEMPOTENCY_KEY_BYTES
                && key.bytes().all(|b| matches!(b, b' '..=b'~')) =>
        {
            key
        }
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                E_INVALID_INPUT,
                format!(
                    "the Idempotency-Key header must be at most {MAX_IDEMPOTENCY_KEY_BYTES} printable ASCII characters"
                ),
                "Use a short unique id, such as a ULID or a hash.",
            );
        }
    };

    let Ok(body) = to_bytes(body, MAX_BATCH_BYTES).await else {
        return too_large();
    };

    let is_zstd = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("zstd"));

    let json_bytes = if is_zstd {
        match zstd_decompress_bounded(&body, MAX_BATCH_BYTES, usize::MAX) {
            Ok(b) => b,
            Err(SchemaError::PayloadTooLarge { .. }) => return too_large(),
            Err(e) => return unreadable_batch(e.to_string()),
        }
    } else {
        body.to_vec()
    };

    let batch: BatchEnvelope = match serde_json::from_slice(&json_bytes) {
        Ok(b) => b,
        Err(e) => return unreadable_batch(format!("invalid batch JSON: {e}")),
    };

    match state
        .store
        .ingest_batch(&token_hash, idem_key, &batch)
        .await
    {
        Ok(ack) => with_protocol_header((StatusCode::OK, Json(ack)).into_response()),
        Err(StoreError::Unauthorized(m)) => api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            m,
            "Run `tapekeep login --url <server> --token <new-token>` to supply an active ingest token.",
        ),
        Err(StoreError::Forbidden(m)) => api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            m,
            "Mint a token with `--scope ingest` allowed for this repository.",
        ),
        Err(StoreError::Conflict(m)) => api_error(
            StatusCode::CONFLICT,
            E_CONFLICT,
            m,
            "Nothing was stored. Send this batch with an Idempotency-Key of its own.",
        ),
        Err(StoreError::Schema(e)) => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            E_INVALID_INPUT,
            e.to_string(),
            "Verify client and server share schema v1 and batches pass client redaction.",
        ),
        Err(StoreError::RedactionCanaryRejected(kind)) => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            E_INVALID_INPUT,
            format!("unredacted secret canary detected: {kind}"),
            "Run `tapekeep preview` locally to verify client-side secret redaction rules.",
        ),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` on the archive host to inspect storage health.",
        ),
    }
}

const MAX_LISTED_SESSIONS: u32 = 5000;

async fn api_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_rd_...>` or sign in at `/login`.",
        );
    };
    let filter = match parse_filter(&q) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let limit = filter.limit;
    if limit > MAX_LISTED_SESSIONS {
        return *not_a_number(
            "limit",
            &limit.to_string(),
            &format!("from 1 to {MAX_LISTED_SESSIONS}"),
        );
    }
    let store = state.store.as_ref();
    let list = load_session_list(store, &caller, &filter, Some(limit)).await;
    let answer = match list {
        Ok(list) if with_family(&q) => with_families(store, &caller, list)
            .await
            .map(|list| Json(list).into_response()),
        list => list.map(|list| Json(list).into_response()),
    };
    match answer {
        Ok(list) => with_protocol_header(list),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

async fn api_get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(uid): PathPart,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_rd_...>` or sign in at `/login`.",
        );
    };
    let raw = q
        .get("raw")
        .or_else(|| q.get("include_raw"))
        .is_some_and(|v| v == "1" || v == "true");
    let (limit, offset) = match (parse_limit(&q), parse_offset(&q)) {
        (Ok(limit), Ok(offset)) => (limit.unwrap_or(2500).min(5000), offset),
        (Err(r), _) | (_, Err(r)) => return *r,
    };
    let start = q
        .get("after")
        .map_or(PageStart::Offset(offset), |uid| PageStart::After(uid));
    match load_session(state.store.as_ref(), &caller, &uid, raw, start, Some(limit)).await {
        Ok(detail) => with_protocol_header((StatusCode::OK, Json(detail)).into_response()),
        Err(StoreError::NotFound(m)) => api_error(
            StatusCode::NOT_FOUND,
            E_NOT_FOUND,
            m,
            "Run `tapekeep search --json` to list valid session UIDs.",
        ),
        Err(StoreError::Forbidden(m)) => api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            m,
            "This session is private or scoped to another team/repository.",
        ),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

async fn api_top_failures(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_rd_...>` or sign in at `/login`.",
        );
    };
    let limit = match parse_limit(&q) {
        Ok(limit) => limit.unwrap_or(20),
        Err(r) => return *r,
    };
    match state
        .store
        .top_failures(
            &caller,
            q.get("repo").map(String::as_str),
            q.get("harness").map(String::as_str),
            limit,
        )
        .await
    {
        Ok(rows) => with_protocol_header((StatusCode::OK, Json(rows)).into_response()),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

async fn api_stats(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_rd_...>` or sign in at `/login`.",
        );
    };
    match state.store.archive_stats(&caller).await {
        Ok(s) => with_protocol_header((StatusCode::OK, Json(s)).into_response()),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

fn with_family(q: &HashMap<String, String>) -> bool {
    q.get("family").is_some_and(|v| v == "1" || v == "true")
}

async fn api_session_family(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(uid): PathPart,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_rd_...>` or sign in at `/login`.",
        );
    };
    match load_family(state.store.as_ref(), &caller, &uid, 5000).await {
        Ok(family) => with_protocol_header(Json(family).into_response()),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

async fn api_session_counts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_rd_...>` or sign in at `/login`.",
        );
    };
    match state
        .store
        .session_counts(&caller, q.get("q").map(String::as_str))
        .await
    {
        Ok(counts) => with_protocol_header((StatusCode::OK, Json(counts)).into_response()),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

const MAX_BUFFERED_EXPORT_BYTES: usize = 512 * 1024 * 1024;

fn event_bytes(detail: &SessionDetail) -> usize {
    detail
        .events
        .iter()
        .map(|e| {
            size_of_val(e) + e.text_body.len() + e.raw_verbatim_json.as_ref().map_or(0, String::len)
        })
        .sum()
}

fn export_store_error(err: StoreError) -> Response {
    match err {
        StoreError::NotFound(m) => api_error(
            StatusCode::NOT_FOUND,
            E_NOT_FOUND,
            m,
            "Pass a valid session_uid from `/v1/sessions`.",
        ),
        StoreError::Forbidden(m) => api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            m,
            "This session is private or scoped to another team/repository.",
        ),
        e => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Nothing was exported. Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

async fn append_export_audit(
    state: &AppState,
    caller: &CallerContext,
    format: ExportFormat,
    sessions: usize,
) -> Result<i64, StoreError> {
    state
        .store
        .append_audit(NewAuditEntry {
            actor_type: caller.actor_type.clone(),
            actor_id: caller.actor_id.clone(),
            actor_handle: caller.actor_handle.clone(),
            action: "export.run".into(),
            target_type: Some("export".into()),
            target_id: Some(format.as_str().into()),
            outcome: "allow".into(),
            detail_json: json!({ "format": format.as_str(), "sessions": sessions }).to_string(),
        })
        .await
}

fn stream_export(
    store: Arc<dyn ArchiveStore>,
    caller: CallerContext,
    sessions: Vec<SessionSummary>,
    format: ExportFormat,
) -> Body {
    let damaged = Arc::new(AtomicUsize::new(0));
    let damaged_until_now = Arc::clone(&damaged);
    // why: an error here cuts the connection, so the client sees a failed download and not a short file
    let chunks = Body::from_stream(futures_util::stream::try_unfold(
        (sessions.into_iter(), None::<(String, Option<String>)>),
        move |(mut rest, open)| {
            let store = Arc::clone(&store);
            let caller = caller.clone();
            let damaged = Arc::clone(&damaged_until_now);
            async move {
                let Some((uid, last)) = open.or_else(|| rest.next().map(|s| (s.session_uid, None)))
                else {
                    return Ok::<_, anyhow::Error>(None);
                };
                let page_size = (format == ExportFormat::Jsonl).then_some(MAX_EVENTS_PER_PAGE);
                let start = last
                    .as_deref()
                    .map_or(PageStart::Offset(0), PageStart::After);
                let mut detail =
                    load_session(store.as_ref(), &caller, &uid, true, start, page_size)
                        .await
                        .inspect_err(|e| eprintln!("export stopped at session {uid}: {e}"))?;
                damaged.fetch_add(count_unreadable(&detail.events), Ordering::Relaxed);
                let got = u32::try_from(detail.events.len())?;
                let mut chunk = Vec::new();
                export_sessions(std::slice::from_ref(&detail), format, &mut chunk)?;
                let next = (page_size == Some(got))
                    .then(|| (uid, detail.events.pop().map(|e| e.event_uid)));
                Ok(Some((Bytes::from(chunk), (rest, next))))
            }
        },
    ));
    // why: how many entries are damaged is known only after the last one is read
    Body::new(chunks.with_trailers(async move {
        let count = HeaderValue::from(damaged.load(Ordering::Relaxed));
        let name = HeaderName::from_static(DAMAGED_ENTRIES_HEADER);
        Some(Ok(HeaderMap::from_iter([(name, count)])))
    }))
}

fn sanitize_filename_part(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(36)
        .collect();
    if cleaned.is_empty() {
        "session".into()
    } else {
        cleaned
    }
}

async fn api_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(caller) = authenticate_any(&state, &headers).await else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass `Authorization: Bearer <tk_exp_...>` or sign in at `/login`.",
        );
    };
    let fmt_str = q.get("format").map(String::as_str).unwrap_or("jsonl");
    let fmt = match ExportFormat::parse_str(fmt_str) {
        Ok(f) => f,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                E_INVALID_INPUT,
                e.to_string(),
                "Use one of: jsonl, parquet, chat-openai, chat-anthropic, eval-cases, raw-bundle.",
            );
        }
    };

    let single_session = q.get("session").filter(|s| !s.trim().is_empty());
    let sessions = if let Some(sid) = single_session {
        match state
            .store
            .get_session_detail(&caller, sid, false, 1, 0)
            .await
        {
            Ok(d) => vec![d.session],
            Err(e) => return export_store_error(e),
        }
    } else {
        let filter = match parse_filter(&q) {
            Ok(f) => f,
            Err(r) => return *r,
        };
        let limit = match parse_limit(&q) {
            Ok(limit) => limit,
            Err(r) => return *r,
        };
        match load_session_list(state.store.as_ref(), &caller, &filter, limit).await {
            Ok(list) => list,
            Err(e) => return export_store_error(e),
        }
    };
    let session_count = sessions.len();

    let mut damaged = None;
    let body = if fmt.is_line_based() {
        stream_export(Arc::clone(&state.store), caller.clone(), sessions, fmt)
    } else {
        let include_raw = fmt == ExportFormat::RawBundle;
        let mut details = Vec::with_capacity(session_count);
        let mut held_bytes = 0usize;
        for s in &sessions {
            match load_session(
                state.store.as_ref(),
                &caller,
                &s.session_uid,
                include_raw,
                PageStart::Offset(0),
                None,
            )
            .await
            {
                Ok(d) => {
                    held_bytes += event_bytes(&d);
                    details.push(d);
                }
                Err(e) => return export_store_error(e),
            }
            if held_bytes > MAX_BUFFERED_EXPORT_BYTES {
                return api_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    E_INVALID_INPUT,
                    format!(
                        "{session_count} sessions are too large for one {} file; nothing was exported",
                        fmt.as_str()
                    ),
                    "Narrow the export by repo or harness, or use `jsonl`, which has no size limit.",
                );
            }
        }
        damaged = Some(details.iter().map(|d| count_unreadable(&d.events)).sum());
        let mut out = Vec::new();
        if let Err(e) = export_sessions(&details, fmt, &mut out) {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                E_INTERNAL,
                e.to_string(),
                "Retry the export with a narrower repo or harness filter.",
            );
        }
        Body::from(out)
    };

    let _ = append_export_audit(&state, &caller, fmt, session_count).await;

    let filename = match single_session {
        Some(sid) => format!(
            "tapekeep-{}-{}.{}",
            sanitize_filename_part(sid),
            fmt.filename_stem(),
            fmt.extension()
        ),
        None => format!("tapekeep-{}.{}", fmt.filename_stem(), fmt.extension()),
    };
    let disp = format!("attachment; filename=\"{filename}\"");
    let count_header = HeaderName::from_static(DAMAGED_ENTRIES_HEADER);
    let announced = (header::TRAILER, DAMAGED_ENTRIES_HEADER.to_string());
    with_protocol_header(
        (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, fmt.content_type().to_string()),
                (header::CONTENT_DISPOSITION, disp),
                damaged.map_or(announced, |n: usize| (count_header, n.to_string())),
            ],
            body,
        )
            .into_response(),
    )
}

async fn api_revoke_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    PathPart(id): PathPart,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let caller = match authenticate_change(&state, &headers).await {
        Ok(caller) => caller,
        Err(r) => return r,
    };
    let Some(caller) = caller else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "unauthorized",
            "Pass an admin bearer token or sign in at `/login`.",
        );
    };
    if !caller.role.can_manage_box() {
        return api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "admin role required",
            "Use an Owner or Admin account to revoke tokens.",
        );
    }
    match state.store.revoke_token(&id, &caller).await {
        Ok(()) => {
            with_protocol_header((StatusCode::OK, Json(json!({ "revoked": id }))).into_response())
        }
        Err(StoreError::NotFound(m)) => api_error(
            StatusCode::NOT_FOUND,
            E_NOT_FOUND,
            m,
            "Check active token IDs in `/settings/admin`.",
        ),
        Err(StoreError::Forbidden(why)) => api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            why,
            "Sign in as an owner or admin, or use an admin token without a repository limit.",
        ),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            E_INTERNAL,
            e.to_string(),
            "Run `tapekeepd doctor` to inspect archive storage.",
        ),
    }
}

async fn mcp_endpoint(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    req: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if let Err(r) = check_protocol_version(&headers) {
        return r;
    }
    let Some(bearer) = extract_bearer(&headers) else {
        let refused = api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "missing Authorization: Bearer token",
            "Mint a token with `tapekeepd token mint --handle <user> --scope mcp_read`.",
        );
        return mcp_oauth::ask_to_sign_in(refused, &state, &headers, peer_ip);
    };
    let hash = hash_opaque_secret(&bearer);
    let Some(caller) = state.store.verify_bearer_token(&hash).await.ok().flatten() else {
        let refused = api_error(
            StatusCode::UNAUTHORIZED,
            E_AUTH_REQUIRED,
            "invalid or revoked MCP token",
            "Mint a fresh `mcp_read` token via `tapekeepd token mint`.",
        );
        return mcp_oauth::ask_to_sign_in(refused, &state, &headers, peer_ip);
    };
    if !caller.token_scope.is_some_and(|s| s.allows_read()) {
        return api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "a token with the scope `ingest` can only send sessions, not read them",
            "Mint a token with `--scope read`. `mcp_read` and `export` allow the same.",
        );
    }
    let req = match req {
        Ok(Json(req)) => req,
        Err(e) => return unreadable_body(&e),
    };
    let token_id = caller.token_id.as_deref().unwrap_or("");

    let mut issued_session_id = None;
    if req["method"] == "initialize" {
        issued_session_id = Some(state.mcp_signer.mint_for_token(token_id));
    } else if let Some(sid_hdr) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok())
        && state
            .mcp_signer
            .verify_for_token(sid_hdr, token_id)
            .is_err()
    {
        return api_error(
            StatusCode::FORBIDDEN,
            E_FORBIDDEN,
            "invalid or cross-token Mcp-Session-Id",
            "Re-initialize the MCP session with the matching bearer token.",
        );
    }

    let answer = match answer_mcp(Arc::clone(&state.store), &caller, &req).await {
        McpAnswer::Nothing => return with_protocol_header(StatusCode::ACCEPTED.into_response()),
        McpAnswer::Refused(why) => {
            return with_protocol_header((StatusCode::BAD_REQUEST, Json(why)).into_response());
        }
        McpAnswer::One(answer) => Json(answer).into_response(),
        McpAnswer::Batch(answers) => Json(answers).into_response(),
    };
    let mut resp = with_protocol_header(answer);
    if let Some(sid) = issued_session_id
        && let Ok(hv) = HeaderValue::from_str(&sid)
    {
        resp.headers_mut().insert("mcp-session-id", hv);
    }
    resp
}

async fn authenticate_browser(state: &AppState, headers: &HeaderMap) -> Option<CallerContext> {
    let raw = extract_cookie(headers, SESSION_COOKIE_NAME)?;
    let hash = hash_opaque_secret(&raw);
    state
        .store
        .verify_operator_session(&hash)
        .await
        .ok()
        .flatten()
}

async fn authenticate_reader_token(state: &AppState, headers: &HeaderMap) -> Option<CallerContext> {
    let hash = hash_opaque_secret(&extract_bearer(headers)?);
    let caller = state
        .store
        .verify_bearer_token(&hash)
        .await
        .ok()
        .flatten()?;
    caller
        .token_scope
        .is_some_and(|s| s.allows_read())
        .then_some(caller)
}

async fn authenticate_any(state: &AppState, headers: &HeaderMap) -> Option<CallerContext> {
    if let Some(caller) = authenticate_reader_token(state, headers).await {
        return Some(caller);
    }
    authenticate_browser(state, headers).await
}

// why: a browser adds the cookie by itself, also to a request another page makes, but never a token
async fn authenticate_change(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<CallerContext>, Response> {
    if let Some(caller) = authenticate_reader_token(state, headers).await {
        return Ok(Some(caller));
    }
    if extract_cookie(headers, SESSION_COOKIE_NAME).is_some() {
        check_same_origin(state, headers)?;
    }
    Ok(authenticate_browser(state, headers).await)
}

fn check_same_origin(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if is_same_origin(headers, state.public_url.as_deref()) {
        return Ok(());
    }
    Err(api_error(
        StatusCode::FORBIDDEN,
        E_FORBIDDEN,
        "this request comes from another website",
        "Open Tapekeep at its own address and try again. Behind a reverse proxy, start `tapekeepd serve` with --public-url and the address people open.",
    ))
}

fn is_same_origin(headers: &HeaderMap, public_url: Option<&str>) -> bool {
    match headers.get("sec-fetch-site").map(HeaderValue::as_bytes) {
        // why: only the browser itself can set this, and a proxy that changes Host does not disturb it
        Some(b"same-origin" | b"none") => return true,
        // why: `same-site` includes other ports of the same computer
        Some(_) => return false,
        None => {}
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    headers.get_all(header::ORIGIN).iter().all(|origin| {
        let Some((scheme, address)) = origin.to_str().ok().and_then(origin_of) else {
            return false;
        };
        host.and_then(|host| address_of(&scheme, host)) == Some(address.clone())
            || public_url.and_then(origin_of) == Some((scheme, address))
    })
}

fn origin_of(url: &str) -> Option<(String, (String, u16))> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let address = address_of(&scheme, rest.split('/').next()?)?;
    Some((scheme, address))
}

fn address_of(scheme: &str, host: &str) -> Option<(String, u16)> {
    let usual_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let host = host.parse::<axum::http::uri::Authority>().ok()?;
    let port = host.port_u16().unwrap_or(usual_port);
    Some((host.host().to_ascii_lowercase(), port))
}

fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.trim().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim().to_string())
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for pair in raw.split(';') {
        if let Some((k, v)) = pair.trim().split_once('=')
            && k.trim() == name
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn parse_proxy(entry: &str) -> Option<(IpAddr, u32)> {
    let entry = entry.trim();
    let bits = |ip: IpAddr| if ip.is_ipv4() { 32 } else { 128 };
    let Some((net, prefix)) = entry.split_once('/') else {
        let ip = entry.parse::<IpAddr>().ok()?.to_canonical();
        return Some((ip, bits(ip)));
    };
    let net = net.trim().parse().ok()?;
    let prefix = prefix.trim().parse().ok()?;
    (prefix <= bits(net)).then_some((net, prefix))
}

pub fn check_trusted_proxies(entries: &[String]) -> Result<(), String> {
    match entries.iter().find(|e| parse_proxy(e).is_none()) {
        None => Ok(()),
        Some(bad) => Err(format!(
            "--trusted-proxies has '{bad}', which is no IP address and no range such as 10.0.0.0/8. Host names do not work there. The server did not start."
        )),
    }
}

pub fn is_https(url: &str) -> bool {
    url.trim()
        .get(..8)
        .is_some_and(|start| start.eq_ignore_ascii_case("https://"))
}

fn ip_matches_entry(ip: IpAddr, entry: &str) -> bool {
    match (ip, parse_proxy(entry)) {
        (IpAddr::V4(a), Some((IpAddr::V4(b), prefix))) => {
            let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), Some((IpAddr::V6(b), prefix))) => {
            let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

fn parse_forwarded_ip(raw: &str) -> Option<IpAddr> {
    let raw = raw.trim();
    raw.parse::<IpAddr>()
        .or_else(|_| raw.parse::<SocketAddr>().map(|a| a.ip()))
        .ok()
        .or_else(|| raw.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
        .map(|ip| ip.to_canonical())
}

pub fn extract_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trusted_proxies: &[String],
) -> String {
    let Some(peer) = peer_ip.map(|ip| ip.to_canonical()) else {
        return "unknown".to_string();
    };
    let trusted = |ip: IpAddr| trusted_proxies.iter().any(|e| ip_matches_entry(ip, e));
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|v| v.to_str().unwrap_or_default().split(','))
        .collect();
    let mut client = peer;
    // why: each proxy appends the address it saw, so only entries right of the first untrusted one are proven
    for hop in hops.into_iter().rev() {
        if !trusted(client) {
            break;
        }
        let Some(ip) = parse_forwarded_ip(hop) else {
            break;
        };
        client = ip;
    }
    client.to_string()
}

fn is_direct_local_request(headers: &HeaderMap, peer_ip: Option<IpAddr>) -> bool {
    let forwarded = headers.keys().any(|name| {
        let name = name.as_str();
        name.starts_with("x-forwarded")
            || matches!(name, "forwarded" | "via" | "x-real-ip" | "cf-connecting-ip")
    });
    // why: some proxies add no forwarding header but keep the public host name
    let local_host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.parse::<axum::http::uri::Authority>().ok())
        .is_some_and(|a| {
            let host = a.host().trim_start_matches('[').trim_end_matches(']');
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        });
    peer_ip.is_some_and(|ip| ip.to_canonical().is_loopback()) && !forwarded && local_host
}

fn parse_time(
    q: &HashMap<String, String>,
    key: &str,
    time_of_day: NaiveTime,
) -> Result<Option<DateTime<Utc>>, Box<Response>> {
    let Some(raw) = q.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if let Ok(day) = raw.parse::<NaiveDate>() {
        return Ok(Some(day.and_time(time_of_day).and_utc()));
    }
    match DateTime::parse_from_rfc3339(raw) {
        Ok(t) => Ok(Some(t.with_timezone(&Utc))),
        Err(_) => Err(Box::new(api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            format!("'{raw}' is not a time that `{key}` understands"),
            "Use a UTC day like 2026-12-22 or a full time like 2026-12-22T09:30:00Z.",
        ))),
    }
}

fn not_a_number(key: &str, raw: &str, range: &str) -> Box<Response> {
    Box::new(api_error(
        StatusCode::BAD_REQUEST,
        E_INVALID_INPUT,
        format!("'{raw}' is not a number that `{key}` takes"),
        &format!("Use a whole number {range}, or leave `{key}` out."),
    ))
}

fn parse_number(
    q: &HashMap<String, String>,
    key: &str,
    least: u32,
) -> Result<Option<u32>, Box<Response>> {
    let Some(raw) = q.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let number = raw.parse().ok().filter(|n| *n >= least);
    let range = format!("from {least} to {}", u32::MAX);
    number
        .map(Some)
        .ok_or_else(|| not_a_number(key, raw, &range))
}

fn parse_limit(q: &HashMap<String, String>) -> Result<Option<u32>, Box<Response>> {
    parse_number(q, "limit", 1)
}

fn parse_offset(q: &HashMap<String, String>) -> Result<u32, Box<Response>> {
    Ok(parse_number(q, "offset", 0)?.unwrap_or(0))
}

fn parse_has_error(q: &HashMap<String, String>) -> Result<Option<bool>, Box<Response>> {
    match q.get("has_error").map_or("", |v| v.trim()) {
        "" => Ok(None),
        "true" | "1" | "on" => Ok(Some(true)),
        "false" | "0" | "off" => Ok(Some(false)),
        raw => Err(Box::new(api_error(
            StatusCode::BAD_REQUEST,
            E_INVALID_INPUT,
            format!("'{raw}' is not a value that `has_error` takes"),
            "Use `true` for sessions with errors, `false` for sessions without, or leave it out.",
        ))),
    }
}

fn parse_filter(q: &HashMap<String, String>) -> Result<SessionFilter, Box<Response>> {
    let end_of_day = NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).unwrap_or_default();
    let kind = match q.get("kind").map(|k| k.trim()).filter(|k| !k.is_empty()) {
        None => SessionKind::Any,
        Some(raw) => SessionKind::parse_str(raw).ok_or_else(|| {
            Box::new(api_error(
                StatusCode::BAD_REQUEST,
                E_INVALID_INPUT,
                format!("'{raw}' is not a kind of session"),
                "Use `main`, `subagents` or `any`.",
            ))
        })?,
    };
    Ok(SessionFilter {
        kind,
        under: None,
        forks_of: None,
        query: q
            .get("q")
            .or_else(|| q.get("query"))
            .filter(|s| !s.trim().is_empty())
            .cloned(),
        harness: q.get("harness").filter(|s| !s.trim().is_empty()).cloned(),
        repo_slug: q.get("repo").filter(|s| !s.trim().is_empty()).cloned(),
        actor_handle: q.get("actor").filter(|s| !s.trim().is_empty()).cloned(),
        model: q.get("model").filter(|s| !s.trim().is_empty()).cloned(),
        has_error: parse_has_error(q)?,
        chat_fails_with_sub_agent: with_family(q),
        signal: q
            .get("signal")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        since: parse_time(q, "since", NaiveTime::MIN)?,
        until: parse_time(q, "until", end_of_day)?,
        limit: parse_limit(q)?.unwrap_or(50),
        offset: parse_offset(q)?,
    })
}

pub fn current_binary_sha256() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "unknown".into();
    };
    let Ok(bytes) = std::fs::read(exe) else {
        return "unknown".into();
    };
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(&bytes))
}

pub async fn seed_demo_archive(
    store: &Arc<dyn ArchiveStore>,
    handle: &str,
    password: &str,
) -> anyhow::Result<String> {
    let team = store.ensure_team("demo", "Demo", Visibility::Team).await?;
    let phc = hash_password_sync(password.to_string(), HashParams::fast_for_tests())?;
    let op = store
        .create_operator(handle, &phc, OperatorRole::Owner, &team.team_id)
        .await?;
    let actor = CallerContext {
        workspace_id: DEFAULT_WORKSPACE_ID.into(),
        actor_type: "system".into(),
        actor_id: "demo-seed".into(),
        actor_handle: handle.into(),
        role: OperatorRole::Owner,
        team_ids: vec![team.team_id.clone()],
        token_id: None,
        token_scope: None,
        allowed_repos: None,
    };
    let kwalsh_tok = mint_scoped_token(TokenScope::Ingest);
    let jpb_tok = mint_scoped_token(TokenScope::Ingest);
    let tnovak_tok = mint_scoped_token(TokenScope::Ingest);
    for (dev_handle, tok) in [
        ("kwalsh", &kwalsh_tok),
        ("jpb", &jpb_tok),
        ("tnovak", &tnovak_tok),
    ] {
        store
            .insert_token(
                tapekeep_store::NewTokenParams {
                    token_id: &tok.token_id,
                    token_hash: &tok.token_hash,
                    token_prefix: &tok.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: dev_handle,
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &actor,
            )
            .await?;
    }
    let read_tok = mint_scoped_token(TokenScope::Admin);
    store
        .insert_token(
            tapekeep_store::NewTokenParams {
                token_id: &read_tok.token_id,
                token_hash: &read_tok.token_hash,
                token_prefix: &read_tok.prefix,
                owner_operator_id: &op.operator_id,
                team_id: &team.team_id,
                actor_handle: handle,
                scope: TokenScope::Admin,
                allowed_repos: None,
                expires_at: None,
            },
            &actor,
        )
        .await?;

    let now = Utc::now();
    let s1 = derive_session_uid("demo", HarnessKind::ClaudeCode, "demo-wal-busy");
    let s2 = derive_session_uid("demo", HarnessKind::Cursor, "demo-tsvector-index");
    let s3 = derive_session_uid("demo", HarnessKind::Codex, "demo-spool-backpressure");

    let mut kwalsh_counts = BTreeMap::new();
    kwalsh_counts.insert("url_credentials".into(), 1);
    kwalsh_counts.insert("anthropic_key".into(), 1);
    let t0 = now - Duration::minutes(42);
    let kwalsh_batch = BatchEnvelope {
        schema_version: WIRE_SCHEMA_VERSION,
        client_id: "cli_kwalsh_mbp".into(),
        host_label: "kwalsh-mbp".into(),
        redaction_proof: RedactionProof {
            checked: true,
            redactor_version: "0.1.0".into(),
            ruleset_sha256: "a".repeat(64),
            counts: kwalsh_counts,
        },
        sessions: vec![SessionUpsert {
            session_uid: s1.clone(),
            harness: HarnessKind::ClaudeCode,
            external_session_id: "demo-wal-busy".into(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some("Fix SQLite WAL busy retry loop on Cursor state.vscdb".into()),
            repo_slug: Some("github.com/acme/payments-api".into()),
            git_branch: Some("fix/wal-busy".into()),
            cwd_hash: Some("c0ffee01".into()),
            primary_model: Some("claude-opus-4-6".into()),
            visibility: Some(Visibility::Team),
            title_from_tool: false,
            started_at: t0,
        }],
        events: vec![
            EventRecord {
                event_uid: derive_event_uid(&s1, "1"),
                session_uid: s1.clone(),
                seq_num: 1,
                parent_event_uid: None,
                event_kind: EventKind::UserMsg,
                role: Some("user".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0,
                text_body: "Reproduce WAL contention against [REDACTED:url_credentials:4c18a90e] and ensure Cursor reads stay under 15 ms.".into(),
                tool_call: None,
                usage: None,
                files_touched: vec![FileTouchRecord {
                    path_rel: "crates/tapekeep-harnesses/src/cursor.rs".into(),
                    op: FileOp::Read,
                }],
                redaction_count: 1,
                raw_verbatim_json: r#"{"role":"user","duration_ms":220,"text":"Reproduce WAL contention against [REDACTED:url_credentials:4c18a90e] and ensure Cursor reads stay under 15 ms."}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "2"),
                session_uid: s1.clone(),
                seq_num: 2,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(1800),
                text_body: "Read crates/tapekeep-harnesses/src/cursor.rs lines 1-140 (4.2 KB)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_read_1".into()),
                    tool_name: "read".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(14),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"read","path":"crates/tapekeep-harnesses/src/cursor.rs","duration_ms":14,"bytes":4210}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "3"),
                session_uid: s1.clone(),
                seq_num: 3,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(3100),
                text_body: "PRAGMA busy_timeout across crates/ (3 matches)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_grep_1".into()),
                    tool_name: "grep".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(9),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"grep","pattern":"PRAGMA busy_timeout","duration_ms":9,"matches":3}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "4"),
                session_uid: s1.clone(),
                seq_num: 4,
                parent_event_uid: None,
                event_kind: EventKind::Thinking,
                role: Some("assistant".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(6400),
                text_body: "Found unbounded full-table scan on cursorDiskKV without rowid keyset pagination; running contention stress test first.".into(),
                tool_call: None,
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"type":"thinking","duration_ms":3300,"tokens":412}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "5"),
                session_uid: s1.clone(),
                seq_num: 5,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(9200),
                text_body: "$ cargo test -p tapekeep-harnesses cursor_wal_contention\nSQLITE_BUSY: database is locked under concurrent writer (lock held 62ms > 15ms budget)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_1".into()),
                    tool_name: "bash".into(),
                    status: ToolStatus::Error,
                    exit_code: Some(101),
                    duration_ms: Some(2810),
                    error_fingerprint: Some(derive_error_fingerprint(
                        "bash",
                        "SQLITE_BUSY: database is locked",
                    )),
                    error_summary: Some("SQLITE_BUSY: database is locked under concurrent writer".into()),
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"bash","cmd":"cargo test -p tapekeep-harnesses cursor_wal_contention","exit_code":101,"duration_ms":2810,"stderr":"SQLITE_BUSY: database is locked under concurrent writer"}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "6"),
                session_uid: s1.clone(),
                seq_num: 6,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(14500),
                text_body: "Read crates/tapekeep-spool/src/lib.rs lines 88-172 (checkpoint commit)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_read_2".into()),
                    tool_name: "read".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(11),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![FileTouchRecord {
                    path_rel: "crates/tapekeep-spool/src/lib.rs".into(),
                    op: FileOp::Read,
                }],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"read","path":"crates/tapekeep-spool/src/lib.rs","duration_ms":11}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "7"),
                session_uid: s1.clone(),
                seq_num: 7,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(19000),
                text_body: "Edit crates/tapekeep-harnesses/src/cursor.rs: switch to 128-row keyset micro-batches with query_only=ON (+34 -18)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_edit_1".into()),
                    tool_name: "edit".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(4500),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![FileTouchRecord {
                    path_rel: "crates/tapekeep-harnesses/src/cursor.rs".into(),
                    op: FileOp::Edit,
                }],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"edit","path":"crates/tapekeep-harnesses/src/cursor.rs","duration_ms":4500,"added":34,"removed":18}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "8"),
                session_uid: s1.clone(),
                seq_num: 8,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(22700),
                text_body: "$ ANTHROPIC_API_KEY=[REDACTED:anthropic_key:4f9a10c2] cargo test cursor_wal".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_bash_2".into()),
                    tool_name: "bash".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(1920),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 1,
                raw_verbatim_json: r#"{"tool":"bash","cmd":"ANTHROPIC_API_KEY=[REDACTED:anthropic_key:4f9a10c2] cargo test cursor_wal","exit_code":0,"duration_ms":1920}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "9"),
                session_uid: s1.clone(),
                seq_num: 9,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(24600),
                text_body: "thread 'cursor_vacuum_recovery' panicked: rowid cursor did not reset after VACUUM shrink".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_bash_3".into()),
                    tool_name: "bash".into(),
                    status: ToolStatus::Error,
                    exit_code: Some(101),
                    duration_ms: Some(1430),
                    error_fingerprint: Some(derive_error_fingerprint(
                        "bash",
                        "cursor_vacuum_recovery panicked",
                    )),
                    error_summary: Some("cursor_vacuum_recovery panicked: rowid cursor did not reset after VACUUM".into()),
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"bash","cmd":"cargo test cursor_vacuum_recovery","exit_code":101,"duration_ms":1430}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "10"),
                session_uid: s1.clone(),
                seq_num: 10,
                parent_event_uid: None,
                event_kind: EventKind::Thinking,
                role: Some("assistant".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(29100),
                text_body: "Detect max(rowid) regression after VACUUM and reset keyset anchor cleanly while keeping dedup hashes.".into(),
                tool_call: None,
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"type":"thinking","duration_ms":4100,"tokens":318}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "11"),
                session_uid: s1.clone(),
                seq_num: 11,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(33400),
                text_body: "Edit crates/tapekeep-harnesses/src/cursor.rs: add max_rowid shrink guard + jittered retry (+21 -4)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_edit_2".into()),
                    tool_name: "edit".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(3200),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"edit","path":"crates/tapekeep-harnesses/src/cursor.rs","duration_ms":3200,"added":21,"removed":4}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "12"),
                session_uid: s1.clone(),
                seq_num: 12,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(36200),
                text_body: "Edit crates/tapekeep-harnesses/tests/recovery_test.rs: add concurrent WAL + VACUUM regression test (+58 -0)".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_edit_3".into()),
                    tool_name: "edit".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(2800),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![FileTouchRecord {
                    path_rel: "crates/tapekeep-harnesses/tests/recovery_test.rs".into(),
                    op: FileOp::Edit,
                }],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"edit","path":"crates/tapekeep-harnesses/tests/recovery_test.rs","duration_ms":2800,"added":58}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "13"),
                session_uid: s1.clone(),
                seq_num: 13,
                parent_event_uid: None,
                event_kind: EventKind::ToolResult,
                role: Some("tool".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(39800),
                text_body: "$ cargo test -p tapekeep-harnesses\ntest result: ok. 18 passed; 0 failed; max lock hold 7.4ms".into(),
                tool_call: Some(ToolCallRecord {
                    started_session_uid: None,
                    call_id: Some("tc_demo_bash_4".into()),
                    tool_name: "bash".into(),
                    status: ToolStatus::Ok,
                    exit_code: Some(0),
                    duration_ms: Some(3120),
                    error_fingerprint: None,
                    error_summary: None,
                }),
                usage: None,
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"tool":"bash","cmd":"cargo test -p tapekeep-harnesses","exit_code":0,"duration_ms":3120,"passed":18}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
            EventRecord {
                event_uid: derive_event_uid(&s1, "14"),
                session_uid: s1.clone(),
                seq_num: 14,
                parent_event_uid: None,
                event_kind: EventKind::AssistantMsg,
                role: Some("assistant".into()),
                model: Some("claude-opus-4-6".into()),
                occurred_at: t0 + Duration::milliseconds(44000),
                text_body: "Keyset micro-batches of 128 rows keep SQLITE_OPEN_READONLY locks under 8 ms and recover cleanly after VACUUM. All 18 harness tests pass.".into(),
                tool_call: None,
                usage: Some(UsageRecord {
                    dedup_key: "demo:s1:m1".into(),
                    input_tokens: 18400,
                    output_tokens: 2100,
                    cache_read_tokens: 74200,
                    cache_write_tokens: 1800,
                    reasoning_tokens: 900,
                }),
                files_touched: vec![],
                redaction_count: 0,
                raw_verbatim_json: r#"{"role":"assistant","duration_ms":4200,"status":"ok"}"#.into(),
                duration_ms: None,
                ttft_ms: None,
                cost_usd: None,
                cost_estimated: None,
                span_kind: None,
            },
        ],
    };

    let mut jpb_counts = BTreeMap::new();
    jpb_counts.insert("anthropic_key".into(), 1);
    let jpb_batch = BatchEnvelope {
        schema_version: WIRE_SCHEMA_VERSION,
        client_id: "cli_jpb_devbox".into(),
        host_label: "jpb-devbox".into(),
        redaction_proof: RedactionProof {
            checked: true,
            redactor_version: "0.1.0".into(),
            ruleset_sha256: "a".repeat(64),
            counts: jpb_counts,
        },
        sessions: vec![SessionUpsert {
            session_uid: s2.clone(),
            harness: HarnessKind::Cursor,
            external_session_id: "demo-tsvector-index".into(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some("Add PostgreSQL TSVECTOR GIN index for trace search".into()),
            repo_slug: Some("github.com/acme/payments-api".into()),
            git_branch: Some("feat/fts-gin".into()),
            cwd_hash: Some("c0ffee02".into()),
            primary_model: Some("claude-sonnet-4-5".into()),
            visibility: Some(Visibility::Team),
            title_from_tool: false,
            started_at: now - Duration::minutes(24),
        }],
        events: vec![EventRecord {
            event_uid: derive_event_uid(&s2, "1"),
            session_uid: s2.clone(),
            seq_num: 1,
            parent_event_uid: None,
            event_kind: EventKind::UserMsg,
            role: Some("user".into()),
            model: Some("claude-sonnet-4-5".into()),
            occurred_at: now - Duration::minutes(24),
            text_body:
                "Benchmarked TSVECTOR search after scrubbing [REDACTED:anthropic_key:9f12a40b]."
                    .into(),
            tool_call: None,
            usage: Some(UsageRecord {
                dedup_key: "demo:s2:m1".into(),
                input_tokens: 9200,
                output_tokens: 1450,
                cache_read_tokens: 31000,
                cache_write_tokens: 800,
                reasoning_tokens: 0,
            }),
            files_touched: vec![FileTouchRecord {
                path_rel: "crates/tapekeep-store/src/postgres.rs".into(),
                op: FileOp::Edit,
            }],
            redaction_count: 1,
            raw_verbatim_json: r#"{"role":"user","text":"[REDACTED:anthropic_key:9f12a40b]"}"#
                .into(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        }],
    };

    let tnovak_batch = BatchEnvelope {
        schema_version: WIRE_SCHEMA_VERSION,
        client_id: "cli_tnovak_mbp".into(),
        host_label: "tnovak-mbp".into(),
        redaction_proof: RedactionProof {
            checked: true,
            redactor_version: "0.1.0".into(),
            ruleset_sha256: "a".repeat(64),
            counts: BTreeMap::new(),
        },
        sessions: vec![SessionUpsert {
            session_uid: s3.clone(),
            harness: HarnessKind::Codex,
            external_session_id: "demo-spool-backpressure".into(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some("Verify offline 512 MiB spool backpressure recovery".into()),
            repo_slug: Some("github.com/acme/infra-cli".into()),
            git_branch: Some("main".into()),
            cwd_hash: Some("c0ffee03".into()),
            primary_model: Some("gpt-5-codex".into()),
            visibility: Some(Visibility::Team),
            title_from_tool: false,
            started_at: now - Duration::minutes(11),
        }],
        events: vec![EventRecord {
            event_uid: derive_event_uid(&s3, "1"),
            session_uid: s3.clone(),
            seq_num: 1,
            parent_event_uid: None,
            event_kind: EventKind::AssistantMsg,
            role: Some("assistant".into()),
            model: Some("gpt-5-codex".into()),
            occurred_at: now - Duration::minutes(11),
            text_body: "Verified atomic spool enqueue and checkpoint advancement across crash-recovery replays.".into(),
            tool_call: None,
            usage: Some(UsageRecord {
                dedup_key: "demo:s3:m1".into(),
                input_tokens: 6800,
                output_tokens: 980,
                cache_read_tokens: 22400,
                cache_write_tokens: 0,
                reasoning_tokens: 420,
            }),
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: r#"{"role":"assistant"}"#.into(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        }],
    };

    store
        .ingest_batch(&kwalsh_tok.token_hash, "demo-seed-kwalsh-1", &kwalsh_batch)
        .await?;
    store
        .ingest_batch(&jpb_tok.token_hash, "demo-seed-jpb-1", &jpb_batch)
        .await?;
    store
        .ingest_batch(&tnovak_tok.token_hash, "demo-seed-tnovak-1", &tnovak_batch)
        .await?;
    Ok(read_tok.plaintext)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;
    use tapekeep_store::SqliteStore;

    async fn boom() -> StatusCode {
        panic!("made-up bug")
    }

    // why: three routes were missing for weeks, and nothing compared the two lists
    #[test]
    fn the_api_description_names_every_route() {
        let described = api_description(None);
        let mut seen = 0;
        for source in [include_str!("lib.rs"), include_str!("observability.rs")] {
            let start = source.find("fn routes()").unwrap();
            let end = start + source[start..].find("\n}\n").unwrap();
            for route in source[start..end].split(".route(").skip(1) {
                let path = route.split('"').nth(1).unwrap();
                if !path.starts_with("/v1/") && path != "/mcp" {
                    continue;
                }
                seen += 1;
                for method in ["get", "post", "patch", "delete"] {
                    let is_there = route.contains(&format!("{method}("));
                    let is_named = described["paths"][path][method]["summary"].is_string();
                    assert_eq!(is_there, is_named, "{method} {path}");
                }
            }
        }
        let paths = described["paths"].as_object().unwrap().keys();
        let named = paths.filter(|p| p.starts_with("/v1/") || *p == "/mcp");
        assert_eq!(named.count(), seen, "a path is described that is not there");
        assert!(seen > 25, "only {seen} routes found");
    }

    #[tokio::test]
    async fn a_panic_costs_one_request_and_not_the_server() {
        let window = std::time::Duration::from_secs(60);
        let state = AppState {
            store: Arc::new(SqliteStore::open_in_memory().unwrap()),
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
        let app = answer_panics(routes().route("/boom", get(boom)).with_state(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = reqwest::Client::new();
        for _ in 0..3 {
            let failed = http.get(format!("{base}/boom")).send().await.unwrap();
            assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body: serde_json::Value = failed.json().await.unwrap();
            assert_eq!(body["error"]["code"], E_INTERNAL);
            assert!(!body.to_string().contains("made-up bug"));

            let fine = http.get(format!("{base}/readyz")).send().await.unwrap();
            assert_eq!(fine.status(), StatusCode::OK);
        }
    }

    #[test]
    fn release_builds_can_survive_a_panic() {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
        let manifest = std::fs::read_to_string(manifest).unwrap();
        assert!(!manifest.contains("panic = \"abort\""));
    }
}
