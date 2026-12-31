use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Bytes, to_bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tapekeep_auth::{
    SESSION_COOKIE_NAME, TokenScope, hash_opaque_secret, mint_scoped_token,
    mint_session_cookie_token,
};
use tapekeep_store::{CallerContext, NewAuditEntry, NewTokenParams, StoreError};
use url::{Host, Url, form_urlencoded};

use crate::{
    AppState, LoginForm, OptionalPeerIp, authenticate_browser, console, extract_cookie,
    ip_matches_entry, login_submit,
};

const SCOPE: &str = "mcp_read";
const FALLBACK_ORIGIN: &str = "http://127.0.0.1:7620";
const MAX_BODY: usize = 64 * 1024;
const MAX_CLIENTS: usize = 512;
const CLIENT_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_CODES: usize = 1024;
const CODE_TTL: Duration = Duration::from_secs(60);
const MAX_USED_FORMS: usize = 4096;
const FORM_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_BYTES: usize = 2048;
const MAX_CLIENT_NAME_CHARS: usize = 120;
const MAX_LABEL_CHARS: usize = 80;

struct Expiring<K, V> {
    ttl: Duration,
    cap: usize,
    entries: HashMap<K, (Instant, V)>,
}

impl<K: Hash + Eq + Clone, V> Expiring<K, V> {
    fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            ttl,
            cap,
            entries: HashMap::new(),
        }
    }

    fn forget_old(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, (made, _)| now.saturating_duration_since(*made) <= ttl);
    }

    fn insert(&mut self, key: K, value: V, now: Instant) {
        self.forget_old(now);
        while self.entries.len() >= self.cap {
            let oldest = self.entries.iter().min_by_key(|(_, (made, _))| *made);
            let Some(oldest) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, (now, value));
    }

    fn get(&mut self, key: &K, now: Instant) -> Option<&V> {
        self.forget_old(now);
        self.entries.get(key).map(|(_, value)| value)
    }

    fn take(&mut self, key: &K, now: Instant) -> Option<V> {
        self.forget_old(now);
        self.entries.remove(key).map(|(_, value)| value)
    }
}

#[derive(Clone)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
}

struct IssuedCode {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    code_challenge: String,
    resource: Option<String>,
    operator: CallerContext,
    team_id: String,
}

struct Pending {
    clients: Expiring<String, Client>,
    codes: Expiring<Vec<u8>, IssuedCode>,
    used_forms: Expiring<String, ()>,
}

#[derive(Clone)]
pub struct McpOauth(Arc<Mutex<Pending>>);

impl McpOauth {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for McpOauth {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Pending {
            clients: Expiring::new(CLIENT_TTL, MAX_CLIENTS),
            codes: Expiring::new(CODE_TTL, MAX_CODES),
            used_forms: Expiring::new(FORM_TTL, MAX_USED_FORMS),
        })))
    }
}

impl std::fmt::Debug for McpOauth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOauth").finish_non_exhaustive()
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route("/oauth/register", post(register))
        .route(
            "/oauth/authorize",
            get(authorize_page).post(authorize_submit),
        )
        .route("/oauth/token", post(token))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

fn is_safe_host(raw: &str) -> bool {
    let (host, port) = match raw.strip_prefix('[') {
        Some(rest) => {
            let Some((ip, after)) = rest.split_once(']') else {
                return false;
            };
            if ip.parse::<std::net::Ipv6Addr>().is_err() {
                return false;
            }
            match after.strip_prefix(':') {
                Some(port) => ("ipv6", Some(port)),
                None if after.is_empty() => ("ipv6", None),
                None => return false,
            }
        }
        None => match raw.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (raw, None),
        },
    };
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && port.is_none_or(|p| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok())
}

fn host_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|host| is_safe_host(host))
}

fn origin_of(state: &AppState, headers: &HeaderMap, peer_ip: Option<IpAddr>) -> String {
    if let Some(url) = state.public_url.as_deref() {
        let url = url.trim().trim_end_matches('/');
        if !url.is_empty() {
            return url.to_string();
        }
    }
    let Some(host) = host_header(headers) else {
        return FALLBACK_ORIGIN.to_string();
    };
    let from_proxy = peer_ip.is_some_and(|ip| {
        let ip = ip.to_canonical();
        state
            .trusted_proxies
            .iter()
            .any(|e| ip_matches_entry(ip, e))
    });
    // why: a proxy adds what it saw at the end, and anything before that can be made up by the sender
    let is_https = from_proxy
        && headers
            .get_all("x-forwarded-proto")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"));
    let scheme = if is_https { "https" } else { "http" };
    format!("{scheme}://{host}")
}

pub(crate) fn ask_to_sign_in(
    mut refused: Response,
    state: &AppState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> Response {
    let origin = origin_of(state, headers, peer_ip);
    let challenge = format!(
        r#"Bearer resource_metadata="{origin}/.well-known/oauth-protected-resource", scope="{SCOPE}""#
    );
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        refused
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    refused
}

fn never_stored(status: StatusCode, body: Value) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(body),
    )
        .into_response()
}

fn oauth_error(status: StatusCode, error: &str, why: &str) -> Response {
    never_stored(status, json!({ "error": error, "error_description": why }))
}

fn bad_request(error: &str, why: &str) -> Response {
    oauth_error(StatusCode::BAD_REQUEST, error, why)
}

async fn protected_resource(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    let origin = origin_of(&state, &headers, peer_ip);
    never_stored(
        StatusCode::OK,
        json!({
            "resource": format!("{origin}/mcp"),
            "authorization_servers": [origin],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"],
        }),
    )
}

async fn authorization_server(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    let origin = origin_of(&state, &headers, peer_ip);
    never_stored(
        StatusCode::OK,
        json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/oauth/authorize"),
            "token_endpoint": format!("{origin}/oauth/token"),
            "registration_endpoint": format!("{origin}/oauth/register"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": [SCOPE],
        }),
    )
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    }
}

fn parse_redirect_uri(raw: &str) -> Option<Url> {
    // why: URL parsers drop tabs and line breaks and read a backslash as a slash, so the text and the target could differ
    let is_plain = raw
        .bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'"' | b'<' | b'>' | b'#'));
    if raw.len() > MAX_REDIRECT_URI_BYTES || !is_plain {
        return None;
    }
    let (_, after_scheme) = raw.split_once("://")?;
    let authority = after_scheme.split(['/', '?']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    // why: the host goes into the Content-Security-Policy header, where these characters would start a new rule
    let has_safe_host = match url.host()? {
        Host::Domain(name) => is_safe_host(name),
        Host::Ipv4(_) | Host::Ipv6(_) => true,
    };
    let is_allowed = match url.scheme() {
        "https" => true,
        "http" => is_loopback(&url),
        _ => false,
    };
    (has_safe_host && is_allowed).then_some(url)
}

fn is_registered(client: &Client, raw: &str, asked: &Url) -> bool {
    client.redirect_uris.iter().any(|known| {
        if known == raw {
            return true;
        }
        // why: a native app gets a new port from the system at each sign-in (RFC 8252, section 7.3)
        let Some(known) = parse_redirect_uri(known) else {
            return false;
        };
        known.scheme() == "http"
            && asked.scheme() == "http"
            && known.host() == asked.host()
            && known.path() == asked.path()
            && known.query() == asked.query()
    })
}

fn clean_name(raw: &str) -> String {
    // why: invisible characters that turn the writing direction can make one app look like another
    let shown: String = raw
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        })
        .collect();
    let shown: String = shown.trim().chars().take(MAX_CLIENT_NAME_CHARS).collect();
    if shown.is_empty() {
        "MCP client".to_string()
    } else {
        shown
    }
}

fn random_text() -> String {
    mint_session_cookie_token().0
}

async fn register(State(state): State<AppState>, body: Result<Bytes, BytesRejection>) -> Response {
    let refuse = |why: &str| bad_request("invalid_client_metadata", why);
    let body = match body {
        Ok(body) => body,
        Err(e) => return oauth_error(e.status(), "invalid_client_metadata", &e.body_text()),
    };
    // why: enforce the byte cap here as well, not only in the router layer
    if body.len() > MAX_BODY {
        return oauth_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_client_metadata",
            "the registration body is too large",
        );
    }
    let Ok(Json(Value::Object(asked))) = Json::<Value>::from_bytes(&body) else {
        return refuse("the body must be a JSON object");
    };
    let name = match asked.get("client_name") {
        None | Some(Value::Null) => clean_name(""),
        Some(Value::String(name)) => clean_name(name),
        Some(_) => return refuse("client_name must be a string"),
    };
    for (field, needed) in [
        ("grant_types", "authorization_code"),
        ("response_types", "code"),
    ] {
        let is_fine = match asked.get(field) {
            None | Some(Value::Null) => true,
            Some(Value::Array(given)) => given.iter().any(|v| v == needed),
            Some(_) => false,
        };
        if !is_fine {
            return refuse(&format!("{field} must include {needed}"));
        }
    }
    let uris = asked
        .get("redirect_uris")
        .and_then(Value::as_array)
        .filter(|uris| (1..=MAX_REDIRECT_URIS).contains(&uris.len()));
    let Some(uris) = uris else {
        return bad_request(
            "invalid_redirect_uri",
            "redirect_uris must be a list of 1 to 10 addresses",
        );
    };
    let redirect_uris: Option<Vec<String>> = uris
        .iter()
        .map(|uri| {
            let uri = uri.as_str()?;
            parse_redirect_uri(uri).map(|_| uri.to_string())
        })
        .collect();
    let Some(redirect_uris) = redirect_uris else {
        return bad_request(
            "invalid_redirect_uri",
            "each redirect URI must be https:// or http:// on 127.0.0.1, localhost or [::1], without a fragment or a user name",
        );
    };
    let client_id = format!("mcp_{}", random_text());
    let answer = json!({
        "client_id": client_id,
        "client_id_issued_at": Utc::now().timestamp(),
        "client_name": name,
        "redirect_uris": redirect_uris,
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code"],
        "response_types": ["code"],
    });
    let client = Client {
        name,
        redirect_uris,
    };
    state
        .mcp_oauth
        .lock()
        .clients
        .insert(client_id, client, Instant::now());
    never_stored(StatusCode::CREATED, answer)
}

struct Fields(HashMap<String, String>);

impl Fields {
    fn from_form(raw: &[u8]) -> Result<Self, String> {
        let mut fields = HashMap::new();
        for (name, value) in form_urlencoded::parse(raw) {
            if fields.contains_key(name.as_ref()) {
                return Err(format!("{} is there twice", clean_name(&name)));
            }
            fields.insert(name.into_owned(), value.into_owned());
        }
        Ok(Self(fields))
    }

    fn from_json(raw: &[u8]) -> Result<Self, String> {
        // why: enforce the byte cap here as well, not only in the router layer
        if raw.len() > MAX_BODY {
            return Err("the request body is too large".to_string());
        }
        Json::<HashMap<String, String>>::from_bytes(raw)
            .map(|Json(fields)| Self(fields))
            .map_err(|_| "the body must be a JSON object with text values".to_string())
    }

    // why: OAuth treats an empty parameter like a missing one
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }
}

struct Ask {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    redirect: Url,
    state: Option<String>,
    code_challenge: String,
    resource: Option<String>,
}

fn same_resource(a: &str, b: &str) -> bool {
    let plain = |raw: &str| {
        Url::parse(raw)
            .ok()
            .map(|url| url.as_str().trim_end_matches('/').to_string())
    };
    plain(a).is_some_and(|a| plain(b) == Some(a))
}

fn is_our_resource(raw: &str, origin: &str) -> bool {
    same_resource(raw, origin) || same_resource(raw, &format!("{origin}/mcp"))
}

fn is_base64url(raw: &str) -> bool {
    raw.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// why: anyone can register an app, so an automatic redirect on a bad request would send people wherever a link says
fn read_ask(state: &AppState, fields: &Fields, origin: &str) -> Result<Ask, &'static str> {
    let client_id = fields
        .get("client_id")
        .ok_or("The link has no client_id.")?
        .to_string();
    let client = state
        .mcp_oauth
        .lock()
        .clients
        .get(&client_id, Instant::now())
        .cloned()
        .ok_or("This server does not know the app. Registrations end after 24 hours and when the server restarts. Clear the app's saved sign-in for this server and connect again. In Claude Code, `claude mcp logout <name>` clears it, with the name you gave this server.")?;
    let redirect_uri = fields
        .get("redirect_uri")
        .ok_or("The link has no redirect_uri.")?
        .to_string();
    let redirect = parse_redirect_uri(&redirect_uri)
        .filter(|url| is_registered(&client, &redirect_uri, url))
        .ok_or("The app did not register the address it wants to send you to.")?;
    if fields.get("response_type") != Some("code") {
        return Err("The app must ask for response_type=code.");
    }
    if fields.get("code_challenge_method") != Some("S256") {
        return Err("The app must use PKCE with code_challenge_method=S256.");
    }
    let code_challenge = fields
        .get("code_challenge")
        .filter(|c| (43..=128).contains(&c.len()) && is_base64url(c))
        .ok_or("The app sent no valid PKCE code_challenge.")?
        .to_string();
    let only_reads = fields
        .get("scope")
        .is_none_or(|scope| scope.split_whitespace().all(|one| one == SCOPE));
    if !only_reads {
        return Err(
            "The app asks for more than it can get here. Only the scope mcp_read is offered.",
        );
    }
    let resource = fields.get("resource").map(str::to_string);
    if resource
        .as_deref()
        .is_some_and(|resource| !is_our_resource(resource, origin))
    {
        return Err("The app asks for access to another server.");
    }
    Ok(Ask {
        client_id,
        client_name: client.name,
        redirect_uri,
        redirect,
        state: fields.get("state").map(str::to_string),
        code_challenge,
        resource,
    })
}

fn escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn html_page(status: StatusCode, csp: &str, title: &str, intro: &str, panel: &str) -> Response {
    let title = escape(title);
    let page = format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>{title} - Tapekeep</title>
    <link rel="icon" type="image/svg+xml" href="/favicon.svg" />
    <link rel="stylesheet" href="/assets/tokens.css" />
    <link rel="stylesheet" href="/assets/console.css" />
    <script src="/assets/theme-init.js"></script>
  </head>
  <body>
    <div class="login-page">
      <header class="login-header">
        <div class="login-wrap login-header-inner">
          <div class="login-brand">
            <img src="/assets/mark.svg" alt="" width="26" height="26" class="brand-icon brand-icon-lg brand-icon-light" />
            <img src="/assets/mark-dark.svg" alt="" width="26" height="26" class="brand-icon brand-icon-lg brand-icon-dark" />
            <span class="login-brand-name">tapekeep</span>
          </div>
        </div>
      </header>
      <main class="login-main">
        <div class="login-wrap login-grid">
          <section class="login-showcase">
            <div class="login-showcase-top">
              <h1 class="login-title">{title}</h1>
              {intro}
            </div>
          </section>
          <section class="login-panel">
            <div class="login-panel-inner">
              {panel}
            </div>
          </section>
        </div>
      </main>
    </div>
  </body>
</html>
"#
    );
    let mut resp = (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        page,
    )
        .into_response();
    let csp = HeaderValue::from_str(csp)
        .unwrap_or_else(|_| HeaderValue::from_static(console::CONSOLE_STRICT_CSP));
    resp.headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, csp);
    resp
}

fn error_page(status: StatusCode, why: &str) -> Response {
    html_page(
        status,
        console::CONSOLE_STRICT_CSP,
        "This app could not be connected",
        r#"<p class="login-lead">Nothing was approved, and the app got no access.</p>"#,
        &format!(
            r#"<div class="alert alert-danger" role="alert">{}</div>
              <p class="login-form-sub">Close this page and start the connection in your app again.</p>"#,
            escape(why)
        ),
    )
}

// why: Chrome applies form-action to the redirect after the form too, so 'self' alone would stop the way back to the app
fn consent_csp(redirect: &Url) -> String {
    let target = match redirect.host() {
        // why: Content-Security-Policy has no way to write an IPv6 address
        Some(Host::Ipv6(_)) => format!("{}:", redirect.scheme()),
        _ => redirect.origin().ascii_serialization(),
    };
    console::CONSOLE_STRICT_CSP.replace(
        "form-action 'self'",
        &format!("form-action 'self' {target}"),
    )
}

// why: one cookie for each open form, or a second sign-in in another tab would break the first
fn form_cookie_name(form_token: &str) -> String {
    let start: String = form_token.chars().take(12).collect();
    format!("tk_oauth_{start}")
}

fn form_cookie(form_token: &str, value: &str, max_age: u64, is_secure: bool) -> String {
    let name = form_cookie_name(form_token);
    let secure = if is_secure { "; Secure" } else { "" };
    format!(
        "{name}={value}; HttpOnly; SameSite=Lax; Path=/oauth/authorize; Max-Age={max_age}{secure}"
    )
}

fn add_cookie(resp: &mut Response, cookie: &str) {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(header::SET_COOKIE, value);
    }
}

fn uses_secure_cookies(state: &AppState, origin: &str) -> bool {
    state.secure_cookies || crate::is_https(origin)
}

fn consent_page(
    status: StatusCode,
    ask: &Ask,
    signed_in_as: Option<&str>,
    problem: Option<&str>,
    is_secure: bool,
) -> Response {
    let form_token = random_text();
    let mut hidden = String::new();
    for (name, value) in [
        ("csrf_token", Some(form_token.as_str())),
        ("response_type", Some("code")),
        ("client_id", Some(ask.client_id.as_str())),
        ("redirect_uri", Some(ask.redirect_uri.as_str())),
        ("state", ask.state.as_deref()),
        ("code_challenge", Some(ask.code_challenge.as_str())),
        ("code_challenge_method", Some("S256")),
        ("scope", Some(SCOPE)),
        ("resource", ask.resource.as_deref()),
    ] {
        if let Some(value) = value {
            hidden.push_str(&format!(
                r#"<input type="hidden" name="{name}" value="{}" />"#,
                escape(value)
            ));
        }
    }
    let problem = problem
        .map(|why| {
            format!(
                r#"<div class="alert alert-danger" role="alert">{}</div>"#,
                escape(why)
            )
        })
        .unwrap_or_default();
    let (heading, sub, inputs, approve) = match signed_in_as {
        Some(handle) => (
            "Approve access",
            format!("Signed in as <strong>@{}</strong>.", escape(handle)),
            "",
            "Approve",
        ),
        None => (
            "Sign in to approve",
            "Use the username and password from your Tapekeep setup or your team.".to_string(),
            r#"<label class="field-label">
                  <span>Username</span>
                  <input class="input login-input" name="handle" autocomplete="username" autocapitalize="none" required autofocus />
                </label>
                <label class="field-label">
                  <span>Password</span>
                  <input class="input login-input" type="password" name="password" autocomplete="current-password" required />
                </label>"#,
            "Sign in and approve",
        ),
    };
    let panel = format!(
        r#"<div class="login-panel-head">
                <h2 class="login-form-title">{heading}</h2>
                <p class="login-form-sub">{sub}</p>
              </div>
              {problem}
              <form method="post" action="/oauth/authorize" class="login-form">
                {hidden}
                {inputs}
                <button type="submit" name="decision" value="approve" class="btn btn-primary login-submit">{approve}</button>
                <button type="submit" name="decision" value="deny" class="btn login-submit" formnovalidate>Deny</button>
              </form>"#
    );
    let intro = format!(
        r#"<p class="login-lead">The app gave this name itself. Approve only if you have just started this connection.</p>
              <p class="login-lead"><strong>What it can do:</strong> read every session you may see, with search, statistics and exports (<code>{SCOPE}</code>). It can also propose signal rules, which do nothing until an owner or admin approves them. It cannot send, change or delete anything else.</p>
              <p class="login-lead"><strong>How to end it:</strong> an owner or admin can revoke the token in the console under Admin.</p>
              <p class="login-lead"><strong>You will be sent to:</strong></p>
              <pre class="login-recovery-cmd"><code>{}</code></pre>"#,
        escape(&ask.redirect_uri)
    );
    let title = format!("Connect {} to Tapekeep?", ask.client_name);
    let mut resp = html_page(status, &consent_csp(&ask.redirect), &title, &intro, &panel);
    add_cookie(
        &mut resp,
        &form_cookie(&form_token, &form_token, FORM_TTL.as_secs(), is_secure),
    );
    resp
}

async fn authorize_page(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let origin = origin_of(&state, &headers, peer_ip);
    let fields = match Fields::from_form(query.unwrap_or_default().as_bytes()) {
        Ok(fields) => fields,
        Err(why) => return error_page(StatusCode::BAD_REQUEST, &why),
    };
    let ask = match read_ask(&state, &fields, &origin) {
        Ok(ask) => ask,
        Err(why) => return error_page(StatusCode::BAD_REQUEST, why),
    };
    let caller = authenticate_browser(&state, &headers).await;
    consent_page(
        StatusCode::OK,
        &ask,
        caller.as_ref().map(|c| c.actor_handle.as_str()),
        None,
        uses_secure_cookies(&state, &origin),
    )
}

fn is_from_our_page(headers: &HeaderMap, origin: &str) -> bool {
    let text = |name: &str| headers.get(name).map(|v| v.to_str().unwrap_or_default());
    let site = text("sec-fetch-site");
    if site.is_some_and(|site| site != "same-origin") {
        return false;
    }
    let Some(sent) = text("origin") else {
        return site.is_some();
    };
    let is_public_origin =
        Url::parse(origin).is_ok_and(|url| url.origin().ascii_serialization() == sent);
    let is_this_host = sent
        .split_once("://")
        .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
        .is_some_and(|(_, host)| {
            host_header(headers).is_some_and(|ours| ours.eq_ignore_ascii_case(host))
        });
    is_public_origin || is_this_host
}

fn take_form_token(state: &AppState, headers: &HeaderMap, fields: &Fields) -> Option<String> {
    let sent = fields
        .get("csrf_token")
        .filter(|t| t.len() == 43 && is_base64url(t))?;
    let kept = extract_cookie(headers, &form_cookie_name(sent))?;
    if !bool::from(kept.as_bytes().ct_eq(sent.as_bytes())) {
        return None;
    }
    let sent = sent.to_string();
    let now = Instant::now();
    let mut pending = state.mcp_oauth.lock();
    if pending.used_forms.get(&sent, now).is_some() {
        return None;
    }
    pending.used_forms.insert(sent.clone(), (), now);
    Some(sent)
}

struct NotSignedIn {
    status: StatusCode,
    why: String,
    retry_after: Option<HeaderValue>,
}

// why: going through /login itself keeps one sign-in with one rate limit, password check and audit trail
async fn sign_in(
    state: &AppState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    fields: &Fields,
) -> Result<(CallerContext, HeaderValue), NotSignedIn> {
    let mut headers = headers.clone();
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let form = LoginForm {
        handle: fields.get("handle").unwrap_or_default().to_string(),
        password: fields.get("password").unwrap_or_default().to_string(),
    };
    let answer = Box::pin(login_submit(
        State(state.clone()),
        OptionalPeerIp(peer_ip),
        headers,
        Ok(Form(form)),
    ))
    .await;
    let status = answer.status();
    if status == StatusCode::OK
        && let Some(cookie) = answer.headers().get(header::SET_COOKIE)
        && let Some(raw) = cookie
            .to_str()
            .ok()
            .and_then(|c| c.split(';').next()?.split_once('='))
            .filter(|(name, _)| *name == SESSION_COOKIE_NAME)
            .map(|(_, raw)| raw)
        && let Ok(Some(caller)) = state
            .store
            .verify_operator_session(&hash_opaque_secret(raw))
            .await
    {
        return Ok((caller, cookie.clone()));
    }
    let retry_after = answer.headers().get(header::RETRY_AFTER).cloned();
    let body = to_bytes(answer.into_body(), MAX_BODY)
        .await
        .unwrap_or_default();
    let why = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| Some(body["error"]["message"].as_str()?.to_string()))
        .filter(|_| status.is_client_error())
        .unwrap_or_else(|| "The server could not sign you in. Its log says why.".to_string());
    Err(NotSignedIn {
        status: if status.is_client_error() {
            status
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        },
        why,
        retry_after,
    })
}

fn send_back(ask: &Ask, name: &str, value: &str) -> Response {
    let mut target = ask.redirect.clone();
    {
        let mut query = target.query_pairs_mut();
        query.append_pair(name, value);
        if let Some(state) = &ask.state {
            query.append_pair("state", state);
        }
    }
    let Ok(location) = HeaderValue::from_str(target.as_str()) else {
        return error_page(
            StatusCode::BAD_REQUEST,
            "The address of the app cannot be used.",
        );
    };
    let mut resp = (
        StatusCode::FOUND,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response();
    resp.headers_mut().insert(header::LOCATION, location);
    resp
}

async fn authorize_submit(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(e) => return error_page(e.status(), "The form could not be read."),
    };
    let origin = origin_of(&state, &headers, peer_ip);
    let is_secure = uses_secure_cookies(&state, &origin);
    if !is_from_our_page(&headers, &origin) {
        return error_page(
            StatusCode::FORBIDDEN,
            "The form was sent from another website, so it was not accepted.",
        );
    }
    let fields = match Fields::from_form(&body) {
        Ok(fields) => fields,
        Err(why) => return error_page(StatusCode::BAD_REQUEST, &why),
    };
    let Some(form_token) = take_form_token(&state, &headers, &fields) else {
        return error_page(
            StatusCode::FORBIDDEN,
            "This form was already used, is older than 10 minutes, or the browser blocks cookies.",
        );
    };
    let mut resp = Box::pin(decide(
        &state, &headers, peer_ip, &fields, &origin, is_secure,
    ))
    .await;
    add_cookie(&mut resp, &form_cookie(&form_token, "", 0, is_secure));
    resp
}

async fn decide(
    state: &AppState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    fields: &Fields,
    origin: &str,
    is_secure: bool,
) -> Response {
    let ask = match read_ask(state, fields, origin) {
        Ok(ask) => ask,
        Err(why) => return error_page(StatusCode::BAD_REQUEST, why),
    };
    match fields.get("decision") {
        Some("approve") => {}
        Some("deny") => return send_back(&ask, "error", "access_denied"),
        _ => return error_page(StatusCode::BAD_REQUEST, "Choose Approve or Deny."),
    }
    let (operator, session_cookie) = if fields.0.contains_key("handle") {
        match sign_in(state, headers, peer_ip, fields).await {
            Ok((operator, cookie)) => (operator, Some(cookie)),
            Err(refused) => {
                let mut resp =
                    consent_page(refused.status, &ask, None, Some(&refused.why), is_secure);
                if let Some(wait) = refused.retry_after {
                    resp.headers_mut().insert(header::RETRY_AFTER, wait);
                }
                return resp;
            }
        }
    } else if let Some(operator) = authenticate_browser(state, headers).await {
        (operator, None)
    } else {
        return consent_page(
            StatusCode::UNAUTHORIZED,
            &ask,
            None,
            Some("Your sign-in has expired. Sign in again to approve."),
            is_secure,
        );
    };
    let mut resp = match operator.team_ids.first().cloned() {
        Some(team_id) => {
            let code = random_text();
            let issued = IssuedCode {
                client_id: ask.client_id.clone(),
                client_name: ask.client_name.clone(),
                redirect_uri: ask.redirect_uri.clone(),
                code_challenge: ask.code_challenge.clone(),
                resource: ask.resource.clone(),
                operator,
                team_id,
            };
            state
                .mcp_oauth
                .lock()
                .codes
                .insert(hash_opaque_secret(&code), issued, Instant::now());
            send_back(&ask, "code", &code)
        }
        None => error_page(
            StatusCode::FORBIDDEN,
            "Your account is in no team. Ask an owner to add you to one.",
        ),
    };
    if let Some(cookie) = session_cookie {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

fn is_right_verifier(verifier: &str, challenge: &str) -> bool {
    let is_well_formed = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    let hashed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    is_well_formed && bool::from(hashed.as_bytes().ct_eq(challenge.as_bytes()))
}

async fn token(
    State(state): State<AppState>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(e) => return oauth_error(e.status(), "invalid_request", &e.body_text()),
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase());
    let fields = match content_type.as_deref() {
        Some("application/x-www-form-urlencoded") => Fields::from_form(&body),
        Some("application/json") => Fields::from_json(&body),
        _ => Err("send a form (application/x-www-form-urlencoded) or JSON".to_string()),
    };
    let fields = match fields {
        Ok(fields) => fields,
        Err(why) => return bad_request("invalid_request", &why),
    };
    // why: a code that was seen once is spent, also after a wrong try, so nobody can guess the verifier
    let issued = fields.get("code").and_then(|code| {
        let key = hash_opaque_secret(code);
        state.mcp_oauth.lock().codes.take(&key, Instant::now())
    });
    match fields.get("grant_type") {
        Some("authorization_code") => {}
        Some(_) => {
            return bad_request(
                "unsupported_grant_type",
                "only authorization_code is offered",
            );
        }
        None => return bad_request("invalid_request", "grant_type is missing"),
    }
    for name in ["code", "code_verifier", "redirect_uri", "client_id"] {
        if fields.get(name).is_none() {
            return bad_request("invalid_request", &format!("{name} is missing"));
        }
    }
    let refuse = || {
        bad_request(
            "invalid_grant",
            "the code is unknown, used or older than 60 seconds, or client_id, redirect_uri or code_verifier do not belong to it",
        )
    };
    let Some(issued) = issued else {
        return refuse();
    };
    if fields.get("client_id") != Some(issued.client_id.as_str())
        || fields.get("redirect_uri") != Some(issued.redirect_uri.as_str())
        || !is_right_verifier(
            fields.get("code_verifier").unwrap_or_default(),
            &issued.code_challenge,
        )
    {
        return refuse();
    }
    if let Some(asked) = fields.get("resource") {
        let origin = origin_of(&state, &headers, peer_ip);
        let is_approved = issued
            .resource
            .as_deref()
            .is_none_or(|approved| same_resource(asked, approved));
        if !is_approved || !is_our_resource(asked, &origin) {
            return bad_request("invalid_target", "the code is for another resource");
        }
    }
    issue_token(&state, issued).await
}

async fn issue_token(state: &AppState, issued: IssuedCode) -> Response {
    let operator = issued.operator;
    let minted = mint_scoped_token(TokenScope::McpRead);
    let made = state
        .store
        .insert_token(
            NewTokenParams {
                token_id: &minted.token_id,
                token_hash: &minted.token_hash,
                token_prefix: &minted.prefix,
                owner_operator_id: &operator.actor_id,
                team_id: &issued.team_id,
                actor_handle: &operator.actor_handle,
                scope: TokenScope::McpRead,
                allowed_repos: operator.allowed_repos.as_deref(),
                expires_at: None,
            },
            &operator,
        )
        .await;
    match made {
        Ok(_) => {}
        Err(StoreError::Unauthorized(_) | StoreError::Forbidden(_) | StoreError::Conflict(_)) => {
            return bad_request("invalid_grant", "this account can no longer approve apps");
        }
        Err(_) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "the token could not be saved. Run `tapekeepd doctor` on the server",
            );
        }
    }
    let label: String = format!("mcp-oauth:{}", issued.client_name)
        .chars()
        .take(MAX_LABEL_CHARS)
        .collect();
    let _ = state
        .store
        .append_audit(NewAuditEntry {
            actor_type: operator.actor_type,
            actor_id: operator.actor_id,
            actor_handle: operator.actor_handle,
            action: "oauth.token_issued".into(),
            target_type: Some("token".into()),
            target_id: Some(minted.token_id),
            outcome: "allow".into(),
            detail_json: json!({
                "label": label.trim_end(),
                "scope": SCOPE,
                "client_id": issued.client_id,
                "redirect_uri": issued.redirect_uri,
            })
            .to_string(),
        })
        .await;
    never_stored(
        StatusCode::OK,
        json!({
            "access_token": minted.plaintext,
            "token_type": "Bearer",
            "scope": SCOPE,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_end_with_their_time_and_the_oldest_make_room() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut codes = Expiring::new(CODE_TTL, 2);
        codes.insert("a", 1, at(0));
        assert_eq!(codes.get(&"a", at(60)), Some(&1));
        assert_eq!(codes.take(&"a", at(61)), None);

        codes.insert("b", 2, at(100));
        codes.insert("c", 3, at(101));
        codes.insert("d", 4, at(102));
        assert_eq!(codes.entries.len(), 2);
        assert_eq!(codes.take(&"b", at(102)), None);
        assert_eq!(codes.take(&"c", at(102)), Some(3));
        assert_eq!(codes.take(&"c", at(102)), None);
    }

    #[test]
    fn only_https_and_this_computer_are_redirect_targets() {
        for good in [
            "http://127.0.0.1:1234/callback",
            "http://localhost/callback",
            "http://[::1]:1234/cb?x=1",
            "https://claude.ai/api/mcp/auth_callback",
        ] {
            assert!(parse_redirect_uri(good).is_some(), "{good}");
        }
        for bad in [
            "",
            "/callback",
            "http://evil.example/cb",
            "http://127.0.0.2/cb",
            "http://localhost.evil.example/cb",
            "http://127.0.0.1@evil.example/cb",
            "http://@localhost/cb",
            "http://localhost\\@evil.example/cb",
            "https://user:pw@good.example/cb",
            "https://good.example/cb#",
            "https://good.example/cb#part",
            "https://good.example/\r\nx: y",
            "https:good.example/cb",
            "https:///good.example/cb",
            "https://a;script-src/cb",
            "https://a,b/cb",
            "javascript:alert(1)",
            "javascript://localhost/%0aalert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "myapp://callback",
        ] {
            assert!(parse_redirect_uri(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn only_the_port_of_a_local_app_may_change() {
        let client = Client {
            name: String::new(),
            redirect_uris: vec![
                "http://localhost:1111/callback".into(),
                "https://good.example/cb".into(),
            ],
        };
        for (asked, expected) in [
            ("http://localhost:1111/callback", true),
            ("http://localhost:2222/callback", true),
            ("http://localhost/callback", true),
            ("http://127.0.0.1:1111/callback", false),
            ("http://localhost:1111/other", false),
            ("http://localhost:1111/callback?x=1", false),
            ("https://localhost:1111/callback", false),
            ("https://good.example/cb", true),
            ("https://good.example:443/cb", false),
            ("https://good.example:8443/cb", false),
            ("https://good.example/cb/", false),
        ] {
            let url = parse_redirect_uri(asked).unwrap();
            assert_eq!(is_registered(&client, asked, &url), expected, "{asked}");
        }
    }

    #[test]
    fn hosts_that_could_break_a_header_or_a_link_are_refused() {
        for good in [
            "localhost",
            "127.0.0.1:7620",
            "[::1]:7620",
            "[::1]",
            "a-b.example",
        ] {
            assert!(is_safe_host(good), "{good}");
        }
        for bad in [
            "", ":80", "a b", "a\"b", "a/b", "a@b", "a:b", "a:99999", "a:+80", "[::1", "[x]",
            "[::1]x",
        ] {
            assert!(!is_safe_host(bad), "{bad}");
        }
    }

    #[test]
    fn the_verifier_example_of_rfc_7636_is_accepted() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(is_right_verifier(verifier, challenge));
        assert!(!is_right_verifier(&verifier.replace('d', "e"), challenge));
        assert!(!is_right_verifier("short", challenge));
    }

    #[test]
    fn the_way_back_to_the_app_is_the_only_addition_to_the_page_policy() {
        let csp = |uri| consent_csp(&parse_redirect_uri(uri).unwrap());
        assert!(
            csp("http://localhost:1234/cb").contains("form-action 'self' http://localhost:1234;")
        );
        assert!(
            csp("https://good.example/cb").contains("form-action 'self' https://good.example;")
        );
        assert!(csp("http://[::1]:1234/cb").contains("form-action 'self' http:;"));
        assert_eq!(
            csp("https://good.example/cb").replace(" https://good.example", ""),
            console::CONSOLE_STRICT_CSP
        );
    }

    #[test]
    fn json_fields_refuse_bodies_above_the_byte_cap() {
        let huge = format!("{{\"code\":\"{}\"}}", "a".repeat(MAX_BODY));
        assert!(Fields::from_json(huge.as_bytes()).is_err());
        let ok = Fields::from_json(br#"{"grant_type":"authorization_code"}"#).unwrap();
        assert_eq!(ok.get("grant_type"), Some("authorization_code"));
    }
}
