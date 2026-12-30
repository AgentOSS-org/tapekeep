//! The browser sign-in of MCP clients (OAuth 2.1 with PKCE), against a running server.

#![allow(clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Database, TestArchive, empty_archive};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, hash_password_sync,
};
use tapekeep_schema::{DEFAULT_WORKSPACE_ID, Visibility};
use tapekeep_server::{AppState, build_router};
use tapekeep_store::{AuditEntry, CallerContext};
use tokio::net::TcpListener;
use url::{Url, form_urlencoded};

const PASSWORD: &str = "made-up-password-42";
const VERIFIER: &str = "made-up-verifier-made-up-verifier-made-up-verifier";
const REDIRECT: &str = "http://localhost:43210/callback";
const STATE: &str = "st&te \"<1>";

struct Server {
    archive: TestArchive,
    owner: CallerContext,
    url: String,
    http: Client,
}

struct Page {
    status: u16,
    html: String,
    cookies: Vec<String>,
}

impl Page {
    async fn of(answer: Response) -> Self {
        Self {
            status: answer.status().as_u16(),
            cookies: set_cookies(&answer),
            html: answer.text().await.unwrap(),
        }
    }

    fn hidden(&self) -> HashMap<String, String> {
        self.html
            .split(r#"<input type="hidden" name=""#)
            .skip(1)
            .map(|input| {
                let mut parts = input.split('"');
                let name = parts.next().unwrap();
                let value = parts.nth(1).unwrap();
                (name.to_string(), unescape(value))
            })
            .collect()
    }

    fn cookie(&self) -> String {
        self.cookies
            .iter()
            .map(|c| c.split(';').next().unwrap())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn set_cookies(answer: &Response) -> Vec<String> {
    answer
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

fn challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER))
}

fn form(fields: &HashMap<String, String>) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

fn with(mut fields: HashMap<String, String>, more: &[(&str, &str)]) -> HashMap<String, String> {
    for (name, value) in more {
        fields.insert((*name).to_string(), (*value).to_string());
    }
    fields
}

fn came_back_with(answer: &Response) -> HashMap<String, String> {
    assert_eq!(answer.status(), 302);
    let to = Url::parse(answer.headers()["location"].to_str().unwrap()).unwrap();
    assert!(to.as_str().starts_with(REDIRECT), "{to}");
    to.query_pairs().into_owned().collect()
}

impl Server {
    async fn start() -> Self {
        Self::start_with(None, Vec::new()).await
    }

    async fn start_with(public_url: Option<String>, trusted_proxies: Vec<String>) -> Self {
        let archive = empty_archive().await;
        let store = Arc::clone(&archive.store);
        let team = store
            .ensure_team("core", "Core", Visibility::Team)
            .await
            .unwrap();
        let phc = hash_password_sync(PASSWORD.into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("zoe", &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        store
            .create_operator("max", &phc, OperatorRole::Member, &team.team_id)
            .await
            .unwrap();
        let state = AppState {
            store,
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::default_production(),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "test".into(),
            binary_sha256: String::new(),
            secure_cookies: false,
            tokens_css: String::new(),
            trusted_proxies,
            public_url,
            mcp_oauth: Default::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let owner = CallerContext {
            workspace_id: DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id,
            actor_handle: "zoe".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            archive,
            owner,
            url,
            http,
        }
    }

    async fn get_json(&self, path: &str) -> Value {
        let answer = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200, "{path}");
        answer.json().await.unwrap()
    }

    async fn register(&self, body: &Value) -> (u16, Value) {
        let answer = self
            .http
            .post(format!("{}/oauth/register", self.url))
            .json(body)
            .send()
            .await
            .unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    async fn new_client(&self, name: &str) -> String {
        let body = json!({ "client_name": name, "redirect_uris": [REDIRECT] });
        let (status, client) = self.register(&body).await;
        assert_eq!(status, 201, "{client}");
        client["client_id"].as_str().unwrap().to_string()
    }

    fn question(&self, client_id: &str) -> HashMap<String, String> {
        let fields = [
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", REDIRECT),
            ("state", STATE),
            ("code_challenge", &challenge()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp_read"),
            ("resource", &format!("{}/mcp", self.url)),
        ];
        with(HashMap::new(), &fields)
    }

    async fn open(&self, question: &HashMap<String, String>, cookie: &str) -> Page {
        let address = format!("{}/oauth/authorize?{}", self.url, form(question));
        let request = self.http.get(address).header("cookie", cookie);
        Page::of(request.send().await.unwrap()).await
    }

    fn submit(&self, fields: &HashMap<String, String>, cookie: &str) -> RequestBuilder {
        self.http
            .post(format!("{}/oauth/authorize", self.url))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", &self.url)
            .header("sec-fetch-site", "same-origin")
            .header("cookie", cookie)
            .body(form(fields))
    }

    async fn sign_in(&self, handle: &str) -> String {
        let answer = self
            .http
            .post(format!("{}/login", self.url))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("handle={handle}&password={PASSWORD}"))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 303);
        let cookie = set_cookies(&answer).remove(0);
        cookie.split(';').next().unwrap().to_string()
    }

    async fn new_code(&self, client_id: &str) -> String {
        let page = self.open(&self.question(client_id), "").await;
        let approve = [
            ("handle", "zoe"),
            ("password", PASSWORD),
            ("decision", "approve"),
        ];
        let answer = self
            .submit(&with(page.hidden(), &approve), &page.cookie())
            .send()
            .await
            .unwrap();
        came_back_with(&answer)["code"].clone()
    }

    async fn sign_in_on_page(&self, client_id: &str, address: &str, password: &str) -> Response {
        let page = self.open(&self.question(client_id), "").await;
        let approve = [
            ("handle", "zoe"),
            ("password", password),
            ("decision", "approve"),
        ];
        self.submit(&with(page.hidden(), &approve), &page.cookie())
            .header("x-forwarded-for", address)
            .send()
            .await
            .unwrap()
    }

    fn exchange(&self, client_id: &str, code: &str) -> HashMap<String, String> {
        let fields = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", VERIFIER),
            ("redirect_uri", REDIRECT),
            ("client_id", client_id),
        ];
        with(HashMap::new(), &fields)
    }

    async fn token(&self, fields: &HashMap<String, String>) -> (u16, Value) {
        let answer = self
            .http
            .post(format!("{}/oauth/token", self.url))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form(fields))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.headers()["cache-control"], "no-store");
        assert_eq!(answer.headers()["pragma"], "no-cache");
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    async fn mcp(&self, token: &str, method: &str, params: Value) -> Response {
        self.http
            .post(format!("{}/mcp", self.url))
            .bearer_auth(token)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .send()
            .await
            .unwrap()
    }

    async fn assert_token_works(&self, token: &str) {
        for (method, params) in [
            ("initialize", json!({ "protocolVersion": "2025-06-18" })),
            ("tools/list", json!({})),
            (
                "tools/call",
                json!({ "name": "trace_stats", "arguments": {} }),
            ),
        ] {
            let answer = self.mcp(token, method, params).await;
            assert_eq!(answer.status(), 200, "{method}");
            let body: Value = answer.json().await.unwrap();
            assert!(body["result"].is_object(), "{method}: {body}");
        }
    }

    async fn audit(&self, action: &str) -> Vec<AuditEntry> {
        let store = &self.archive.store;
        let log = store.list_audit(&self.owner, 500).await.unwrap();
        log.into_iter().filter(|e| e.action == action).collect()
    }
}

#[tokio::test]
async fn without_a_valid_token_mcp_says_where_to_sign_in() {
    let server = Server::start().await;
    let expected = format!(
        r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource", scope="mcp_read""#,
        server.url
    );
    for token in [None, Some("tk_mcp_made_up")] {
        let mut request = server
            .http
            .post(format!("{}/mcp", server.url))
            .json(&json!({}));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let answer = request.send().await.unwrap();
        assert_eq!(answer.status(), 401);
        assert_eq!(answer.headers()["www-authenticate"], expected.as_str());
    }
}

#[tokio::test]
async fn discovery_names_the_endpoints() {
    let server = Server::start().await;
    let url = &server.url;
    let resource = json!({
        "resource": format!("{url}/mcp"),
        "authorization_servers": [url],
        "scopes_supported": ["mcp_read"],
        "bearer_methods_supported": ["header"],
    });
    for path in ["", "/mcp"] {
        let path = format!("/.well-known/oauth-protected-resource{path}");
        assert_eq!(server.get_json(&path).await, resource);
    }
    assert_eq!(
        server
            .get_json("/.well-known/oauth-authorization-server")
            .await,
        json!({
            "issuer": url,
            "authorization_endpoint": format!("{url}/oauth/authorize"),
            "token_endpoint": format!("{url}/oauth/token"),
            "registration_endpoint": format!("{url}/oauth/register"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": ["mcp_read"],
        })
    );
}

#[tokio::test]
async fn the_address_comes_from_the_settings_or_a_checked_host() {
    let issuer = async |server: &Server, headers: &[(&str, &str)]| {
        let path = "/.well-known/oauth-authorization-server";
        let mut request = server.http.get(format!("{}{path}", server.url));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body: Value = request.send().await.unwrap().json().await.unwrap();
        body["issuer"].as_str().unwrap().to_string()
    };
    let https = ("x-forwarded-proto", "https");
    let host = ("host", "team.example");

    let open = Server::start().await;
    assert_eq!(issuer(&open, &[host, https]).await, "http://team.example");
    for bad in ["a\"b", "a b", "user@evil.example", "evil.example/x"] {
        let seen = issuer(&open, &[("host", bad)]).await;
        assert_eq!(seen, "http://127.0.0.1:7620", "{bad}");
    }

    let proxied = Server::start_with(None, vec!["127.0.0.1".into()]).await;
    assert_eq!(
        issuer(&proxied, &[host, https]).await,
        "https://team.example"
    );
    let forged = ("x-forwarded-proto", "https, http");
    assert_eq!(
        issuer(&proxied, &[host, forged]).await,
        "http://team.example"
    );

    let named = Server::start_with(Some("https://tapekeep.example/".into()), Vec::new()).await;
    assert_eq!(issuer(&named, &[host]).await, "https://tapekeep.example");
}

#[tokio::test]
async fn signing_in_on_the_page_gives_a_token_that_works_until_it_is_revoked() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let page = server.open(&server.question(&client_id), "").await;
    assert_eq!(page.status, 200);
    assert!(page.html.contains("Sign in and approve"));
    assert!(page.html.contains("Connect Claude Code to Tapekeep?"));
    assert!(page.html.contains(REDIRECT));
    assert_eq!(page.cookies.len(), 1);
    for part in ["HttpOnly", "SameSite=Lax"] {
        assert!(page.cookies[0].contains(part), "{}", page.cookies[0]);
    }
    assert!(!page.cookies[0].contains("Secure"));

    let approve = [
        ("handle", "zoe"),
        ("password", PASSWORD),
        ("decision", "approve"),
    ];
    let fields = with(page.hidden(), &approve);
    let answer = server.submit(&fields, &page.cookie()).send().await.unwrap();
    let is_signed_in = set_cookies(&answer)
        .iter()
        .any(|c| c.starts_with("tk_sess=") && c.contains("HttpOnly"));
    assert!(is_signed_in);
    let back = came_back_with(&answer);
    assert_eq!(back["state"], STATE);

    let (status, body) = server
        .token(&server.exchange(&client_id, &back["code"]))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["scope"], "mcp_read");
    let token = body["access_token"].as_str().unwrap();
    assert!(token.starts_with("tk_mcp_"));
    server.assert_token_works(token).await;

    let logged = server.audit("oauth.token_issued").await;
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].actor_handle, "zoe");
    let detail: Value = serde_json::from_str(&logged[0].detail_json).unwrap();
    assert_eq!(detail["label"], "mcp-oauth:Claude Code");
    assert!(!logged[0].detail_json.contains(token));
    assert_eq!(server.audit("auth.login").await.len(), 1);

    let token_id = logged[0].target_id.clone().unwrap();
    let revoked = server
        .http
        .post(format!("{}/v1/admin/tokens/{token_id}/revoke", server.url))
        .header("cookie", server.sign_in("zoe").await)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    let refused = server.mcp(token, "tools/list", json!({})).await;
    assert_eq!(refused.status(), 401);
    assert!(refused.headers().contains_key("www-authenticate"));
}

#[tokio::test]
async fn a_signed_in_browser_only_has_to_approve() {
    let server = Server::start().await;
    let session = server.sign_in("max").await;
    let client_id = server.new_client("Cursor").await;
    let page = server.open(&server.question(&client_id), &session).await;
    assert!(page.html.contains("@max"));
    assert!(!page.html.contains(r#"type="password""#));

    let fields = with(page.hidden(), &[("decision", "approve")]);
    let cookie = format!("{session}; {}", page.cookie());
    let answer = server.submit(&fields, &cookie).send().await.unwrap();
    let code = came_back_with(&answer)["code"].clone();
    let sent = with(
        server.exchange(&client_id, &code),
        &[("resource", &format!("{}/mcp", server.url))],
    );
    let answer = server
        .http
        .post(format!("{}/oauth/token", server.url))
        .json(&sent)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let body: Value = answer.json().await.unwrap();
    server
        .assert_token_works(body["access_token"].as_str().unwrap())
        .await;
    assert_eq!(
        server.audit("oauth.token_issued").await[0].actor_handle,
        "max"
    );

    let page = server.open(&server.question(&client_id), &session).await;
    let fields = with(page.hidden(), &[("decision", "approve")]);
    let answer = server.submit(&fields, &page.cookie()).send().await.unwrap();
    let page = Page::of(answer).await;
    assert_eq!(page.status, 401);
    assert!(page.html.contains("Your sign-in has expired"));
    assert!(page.html.contains(r#"type="password""#));
}

#[tokio::test]
async fn deny_tells_the_app_and_gives_nothing() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let session = server.sign_in("zoe").await;
    for session in ["", session.as_str()] {
        let page = server.open(&server.question(&client_id), session).await;
        let fields = with(page.hidden(), &[("decision", "deny")]);
        let cookie = format!("{session}; {}", page.cookie());
        let answer = server.submit(&fields, &cookie).send().await.unwrap();
        let back = came_back_with(&answer);
        assert_eq!(back["error"], "access_denied");
        assert_eq!(back["state"], STATE);
        assert!(!back.contains_key("code"));
    }
    assert!(server.audit("oauth.token_issued").await.is_empty());
}

#[tokio::test]
async fn a_code_works_once_and_only_for_the_app_that_asked() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let other = server.new_client("Other").await;
    let wrong_verifier = "x".repeat(50);
    let wrong = [
        ("code_verifier", wrong_verifier.as_str()),
        ("code_verifier", "short"),
        ("code_verifier", ""),
        ("client_id", other.as_str()),
        ("redirect_uri", "http://localhost:43211/callback"),
        ("grant_type", "refresh_token"),
        ("resource", "https://other.example/mcp"),
    ];
    let session = server.sign_in("zoe").await;
    for (name, value) in wrong {
        let page = server.open(&server.question(&client_id), &session).await;
        let fields = with(page.hidden(), &[("decision", "approve")]);
        let cookie = format!("{session}; {}", page.cookie());
        let answer = server.submit(&fields, &cookie).send().await.unwrap();
        let code = came_back_with(&answer)["code"].clone();

        let right = server.exchange(&client_id, &code);
        let (status, body) = server.token(&with(right.clone(), &[(name, value)])).await;
        assert_eq!(status, 400, "{name}={value}: {body}");
        let (status, body) = server.token(&right).await;
        assert_eq!(status, 400, "again after {name}={value}");
        assert_eq!(body["error"], "invalid_grant");
    }

    let right = server.exchange(&client_id, &server.new_code(&client_id).await);
    let answers = futures_util::future::join_all((0..8).map(|_| server.token(&right))).await;
    let given = answers.iter().filter(|(status, _)| *status == 200).count();
    assert_eq!(given, 1);
    assert_eq!(server.audit("oauth.token_issued").await.len(), 1);
}

#[tokio::test]
async fn a_disabled_person_gets_no_token_for_an_earlier_code() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let session = server.sign_in("max").await;
    let page = server.open(&server.question(&client_id), &session).await;
    let fields = with(page.hidden(), &[("decision", "approve")]);
    let cookie = format!("{session}; {}", page.cookie());
    let answer = server.submit(&fields, &cookie).send().await.unwrap();
    let code = came_back_with(&answer)["code"].clone();

    let store = &server.archive.store;
    store
        .disable_operator("max", None, false, &server.owner)
        .await
        .unwrap();
    let (status, body) = server.token(&server.exchange(&client_id, &code)).await;
    assert_eq!((status, &body["error"]), (400, &json!("invalid_grant")));
}

#[tokio::test]
async fn registration_takes_only_safe_addresses() {
    let server = Server::start().await;
    let long = format!("https://good.example/{}", "a".repeat(3000));
    for uris in [
        json!(["http://evil.example/cb"]),
        json!(["javascript:alert(1)"]),
        json!(["data:text/html,x"]),
        json!(["https://good.example/cb#part"]),
        json!(["https://user@good.example/cb"]),
        json!([REDIRECT, "http://evil.example/cb"]),
        json!([long]),
        json!([7]),
        json!([]),
        json!(vec![REDIRECT; 11]),
        json!(REDIRECT),
        Value::Null,
    ] {
        let (status, body) = server.register(&json!({ "redirect_uris": uris })).await;
        assert_eq!(status, 400, "{uris}");
        assert_eq!(body["error"], "invalid_redirect_uri", "{uris}");
    }
    let (status, client) = server
        .register(&json!({
            "client_name": "n".repeat(500),
            "redirect_uris": [REDIRECT, "https://good.example/cb", "http://[::1]/cb"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "client_secret_post",
        }))
        .await;
    assert_eq!(status, 201);
    assert_eq!(client["client_name"], "n".repeat(120));
    assert_eq!(client["token_endpoint_auth_method"], "none");
    assert_eq!(client["grant_types"], json!(["authorization_code"]));
    assert_eq!(client["response_types"], json!(["code"]));
    assert!(client.get("client_secret").is_none());
}

#[tokio::test]
async fn a_bad_question_gets_an_error_page_and_never_a_redirect() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let question = server.question(&client_id);
    for (name, value) in [
        ("client_id", "mcp_unknown"),
        ("client_id", ""),
        ("redirect_uri", "https://evil.example/cb"),
        ("redirect_uri", "http://localhost:43210/other"),
        ("redirect_uri", "javascript:alert(1)"),
        ("redirect_uri", ""),
        ("response_type", "token"),
        ("code_challenge_method", "plain"),
        ("code_challenge_method", ""),
        ("code_challenge", ""),
        ("code_challenge", "short"),
        ("scope", "admin"),
        ("scope", "ingest"),
        ("scope", "mcp_read admin"),
        ("resource", "https://other.example/mcp"),
    ] {
        let bad = with(question.clone(), &[(name, value)]);
        let page = server.open(&bad, "").await;
        assert_eq!(page.status, 400, "{name}={value}");
        assert!(page.html.contains("<!doctype html>"));
        assert!(!page.html.contains("<form"));
        if value == "mcp_unknown" {
            let way_out = "`claude mcp logout &lt;name&gt;`";
            assert!(page.html.contains(way_out), "{}", page.html);
        }

        let page = server.open(&question, "").await;
        let fields = with(page.hidden(), &[("decision", "deny"), (name, value)]);
        let answer = server.submit(&fields, &page.cookie()).send().await.unwrap();
        assert_eq!(answer.status(), 400, "posted {name}={value}");
        assert!(!answer.headers().contains_key("location"));
    }
    let twice = format!(
        "{}/oauth/authorize?{}&client_id=x",
        server.url,
        form(&question)
    );
    assert_eq!(server.http.get(twice).send().await.unwrap().status(), 400);

    let other_port = [("redirect_uri", "http://localhost:50000/callback")];
    let page = server.open(&with(question, &other_port), "").await;
    assert_eq!(page.status, 200);
}

#[tokio::test]
async fn the_page_escapes_what_an_app_sends_and_runs_nothing_inline() {
    let server = Server::start().await;
    let client_id = server
        .new_client("<script>alert(1)</script>\u{202e}\"'&")
        .await;
    let address = format!(
        "{}/oauth/authorize?{}",
        server.url,
        form(&server.question(&client_id))
    );
    let answer = server.http.get(address).send().await.unwrap();
    assert_eq!(answer.headers()["x-frame-options"], "DENY");
    assert_eq!(answer.headers()["cache-control"], "no-store");
    let csp = answer.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(csp.contains("form-action 'self' http://localhost:43210;"));
    assert!(!csp.contains("unsafe"));
    let page = Page::of(answer).await;
    assert!(!page.html.contains("<script>"));
    assert!(!page.html.contains("style="));
    assert!(!page.html.contains('\u{202e}'));
    assert!(
        page.html
            .contains("&lt;script&gt;alert(1)&lt;/script&gt;&quot;&#39;&amp;")
    );
    assert_eq!(page.hidden()["state"], STATE);
}

#[tokio::test]
async fn a_form_needs_its_own_unused_token_and_our_page() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let session = server.sign_in("zoe").await;
    let question = server.question(&client_id);
    let page = server.open(&question, &session).await;
    let other = server.open(&question, &session).await;
    let good = with(page.hidden(), &[("decision", "approve")]);
    let cookie = format!("{session}; {}", page.cookie());

    let made_up = "A".repeat(43);
    for (fields, cookie) in [
        (with(good.clone(), &[("csrf_token", "")]), &cookie),
        (with(good.clone(), &[("csrf_token", &made_up)]), &cookie),
        (
            with(
                good.clone(),
                &[("csrf_token", &other.hidden()["csrf_token"])],
            ),
            &cookie,
        ),
        (good.clone(), &session),
    ] {
        let answer = server.submit(&fields, cookie).send().await.unwrap();
        assert_eq!(answer.status(), 403);
    }

    for headers in [
        vec![("origin", "https://evil.example")],
        vec![("origin", "null")],
        vec![
            ("origin", server.url.as_str()),
            ("sec-fetch-site", "cross-site"),
        ],
        vec![("sec-fetch-site", "same-site")],
        vec![],
    ] {
        let mut request = server
            .http
            .post(format!("{}/oauth/authorize", server.url))
            .header("cookie", &cookie)
            .body(form(&good));
        for (name, value) in &headers {
            request = request.header(*name, *value);
        }
        let status = request.send().await.unwrap().status();
        assert_eq!(status, 403, "{headers:?}");
    }

    let first = server.submit(&good, &cookie).send().await.unwrap();
    assert!(came_back_with(&first).contains_key("code"));
    let again = server.submit(&good, &cookie).send().await.unwrap();
    assert_eq!(again.status(), 403);

    let fields = with(other.hidden(), &[("decision", "approve")]);
    let cookie = format!("{session}; {}", other.cookie());
    let answer = server.submit(&fields, &cookie).send().await.unwrap();
    assert!(came_back_with(&answer).contains_key("code"));
}

#[tokio::test]
async fn wrong_passwords_on_the_page_are_limited_like_at_login() {
    let server = Server::start().await;
    let client_id = server.new_client("Claude Code").await;
    let mut page = server.open(&server.question(&client_id), "").await;
    let mut statuses = Vec::new();
    for _ in 0..6 {
        let wrong = [
            ("handle", "zoe"),
            ("password", "wrong-password"),
            ("decision", "approve"),
        ];
        let fields = with(page.hidden(), &wrong);
        let answer = server.submit(&fields, &page.cookie()).send().await.unwrap();
        let has_wait = answer.headers().contains_key("retry-after");
        assert_eq!(has_wait, answer.status() == 429);
        page = Page::of(answer).await;
        page.cookies.retain(|c| !c.contains("Max-Age=0"));
        assert!(page.html.contains(r#"role="alert""#));
        assert!(!page.html.contains("wrong-password"));
        statuses.push(page.status);
    }
    assert_eq!(statuses, [401, 401, 401, 401, 401, 429]);
    let outcomes: Vec<_> = server
        .audit("auth.login")
        .await
        .into_iter()
        .map(|e| e.outcome)
        .collect();
    assert_eq!(
        outcomes.iter().filter(|o| *o == "deny_auth").count(),
        5,
        "{outcomes:?}"
    );

    let login = server
        .http
        .post(format!("{}/login", server.url))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("handle=zoe&password={PASSWORD}"))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 429);
}

#[tokio::test]
async fn behind_https_the_cookies_are_secure() {
    let public = "https://tapekeep.example";
    let server = Server::start_with(Some(public.into()), Vec::new()).await;
    let client_id = server.new_client("Claude Code").await;
    let resource = format!("{public}/mcp");
    let question = with(server.question(&client_id), &[("resource", &resource)]);
    let page = server.open(&question, "").await;
    assert_eq!(page.status, 200);
    assert!(page.cookies[0].contains("; Secure"));

    let fields = with(page.hidden(), &[("decision", "deny")]);
    let answer = server
        .http
        .post(format!("{}/oauth/authorize", server.url))
        .header("origin", public)
        .header("cookie", page.cookie())
        .body(form(&fields))
        .send()
        .await
        .unwrap();
    assert_eq!(came_back_with(&answer)["error"], "access_denied");
}

#[tokio::test]
async fn strangers_cannot_lock_the_page_where_someone_signed_in_and_a_reset_ends_a_lock() {
    let server = Server::start_with(None, vec!["127.0.0.1".into()]).await;
    let client_id = server.new_client("Claude Code").await;
    let home = "198.51.100.7";
    let elsewhere = "203.0.113.9";
    let answer = server.sign_in_on_page(&client_id, home, PASSWORD).await;
    assert!(came_back_with(&answer).contains_key("code"));
    for n in 1..=5 {
        let address = format!("192.0.2.{n}");
        let answer = server
            .sign_in_on_page(&client_id, &address, "wrong-password")
            .await;
        assert_eq!(answer.status(), 401);
    }
    let answer = server
        .sign_in_on_page(&client_id, elsewhere, PASSWORD)
        .await;
    assert_eq!(answer.status(), 429);
    let answer = server.sign_in_on_page(&client_id, home, PASSWORD).await;
    assert!(came_back_with(&answer).contains_key("code"));

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_tapekeepd"));
    match &server.archive.database {
        Database::Sqlite(path) => command.arg("--db").arg(path),
        Database::Postgres(url) => command.arg("--postgres-url").arg(url),
    };
    let new = "another-made-up-password-43";
    let done = command
        .args(["reset-password", "--handle", "zoe", "--password", new])
        .env_clear()
        .env("HOME", server.archive.dir.path())
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    let answer = server
        .sign_in_on_page(&client_id, elsewhere, PASSWORD)
        .await;
    assert_eq!(answer.status(), 401);
    let answer = server.sign_in_on_page(&client_id, elsewhere, new).await;
    assert!(came_back_with(&answer).contains_key("code"));
}

#[tokio::test]
async fn a_password_on_the_page_counts_only_from_the_servers_own_address() {
    let public = "https://tapekeep.example";
    let server = Server::start_with(Some(public.into()), Vec::new()).await;
    let client_id = server.new_client("Claude Code").await;
    let resource = format!("{public}/mcp");
    let question = with(server.question(&client_id), &[("resource", &resource)]);
    let own = server.url.as_str();
    let table: [(&[(&str, &str)], bool); 8] = [
        (&[("origin", public)], true),
        (&[("origin", own)], true),
        (
            &[("origin", public), ("sec-fetch-site", "same-origin")],
            true,
        ),
        (&[("origin", "https://evil.example")], false),
        (&[("origin", "http://127.0.0.1:3000")], false),
        (&[("origin", "null")], false),
        (
            &[("origin", public), ("sec-fetch-site", "same-site")],
            false,
        ),
        (&[], false),
    ];
    for (headers, is_ours) in table {
        let page = server.open(&question, "").await;
        let approve = [
            ("handle", "zoe"),
            ("password", PASSWORD),
            ("decision", "approve"),
        ];
        let mut request = server
            .http
            .post(format!("{}/oauth/authorize", server.url))
            .header("cookie", page.cookie())
            .body(form(&with(page.hidden(), &approve)));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = request.send().await.unwrap();
        if is_ours {
            assert!(came_back_with(&answer).contains_key("code"), "{headers:?}");
        } else {
            assert_eq!(answer.status(), 403, "{headers:?}");
            assert!(set_cookies(&answer).is_empty(), "{headers:?}");
        }
    }
    assert_eq!(server.audit("auth.login").await.len(), 3);
}
