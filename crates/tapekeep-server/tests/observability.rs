#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{Value, json};
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, TokenScope,
    hash_password_sync, mint_scoped_token,
};
use tapekeep_schema::prices::PRICES_AS_OF;
use tapekeep_schema::{
    BatchEnvelope, DEFAULT_WORKSPACE_ID, EventKind, EventRecord, HarnessKind, RedactionProof,
    SessionUpsert, ToolCallRecord, ToolStatus, UsageRecord, Visibility, WIRE_SCHEMA_VERSION,
    new_ulid,
};
use tapekeep_server::{AppState, build_router};
use tapekeep_store::{CallerContext, NewTokenParams};
use tokio::net::TcpListener;

use common::{TestArchive, empty_archive};

const API: &str = "github.com/acme/api";
const WEB: &str = "github.com/acme/web";

struct Server {
    url: String,
    http: Client,
    owner: CallerContext,
    team_id: String,
    password: String,
    archive: TestArchive,
}

#[derive(Clone)]
enum As<'a> {
    Nobody,
    Token(&'a str),
    Browser(&'a str),
    OtherSite(&'a str),
}

impl Server {
    async fn start() -> Self {
        let archive = empty_archive().await;
        let store = Arc::clone(&archive.store);
        let team = store.ensure_team("t", "T", Visibility::Team).await.unwrap();
        let password = format!("pw-{}", new_ulid());
        let phc = hash_password_sync(password.clone(), HashParams::fast_for_tests()).unwrap();
        for (handle, role) in [
            ("owner", OperatorRole::Owner),
            ("adam", OperatorRole::Admin),
            ("ann", OperatorRole::Member),
            ("audra", OperatorRole::Auditor),
        ] {
            let made = store
                .create_operator(handle, &phc, role, &team.team_id)
                .await;
            made.unwrap();
        }
        let operators = store.list_operators(None).await.unwrap();
        let owner = operators.iter().find(|o| o.handle == "owner").unwrap();
        let owner = CallerContext {
            workspace_id: DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: owner.operator_id.clone(),
            actor_handle: "owner".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let state = AppState {
            store,
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::default_production(),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "test".into(),
            binary_sha256: "test".into(),
            secure_cookies: false,
            tokens_css: String::new(),
            trusted_proxies: Vec::new(),
            public_url: None,
            mcp_oauth: Default::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url,
            http: Client::new(),
            owner,
            team_id: team.team_id,
            password,
            archive,
        }
    }

    async fn token(&self, handle: &str, scope: TokenScope, repos: Option<&[&str]>) -> String {
        let repos: Option<Vec<String>> =
            repos.map(|r| r.iter().map(|r| (*r).to_string()).collect());
        let made = mint_scoped_token(scope);
        let token = NewTokenParams {
            token_id: &made.token_id,
            token_hash: &made.token_hash,
            token_prefix: &made.prefix,
            owner_operator_id: &self.owner.actor_id,
            team_id: &self.team_id,
            actor_handle: handle,
            scope,
            allowed_repos: repos.as_deref(),
            expires_at: None,
        };
        let stored = self.archive.store.insert_token(token, &self.owner).await;
        stored.unwrap();
        made.plaintext
    }

    async fn cookie(&self, handle: &str) -> String {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let login = http
            .post(format!("{}/login", self.url))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("handle={handle}&password={}", self.password))
            .send()
            .await
            .unwrap();
        let cookie = login.headers()["set-cookie"].to_str().unwrap();
        cookie.split(';').next().unwrap().to_string()
    }

    fn request(&self, method: Method, path: &str, by: &As<'_>) -> RequestBuilder {
        let ask = self.http.request(method, format!("{}{path}", self.url));
        match by {
            As::Nobody => ask,
            As::Token(token) => ask.bearer_auth(token),
            As::Browser(cookie) => ask
                .header("cookie", *cookie)
                .header("sec-fetch-site", "same-origin"),
            As::OtherSite(cookie) => ask
                .header("cookie", *cookie)
                .header("origin", "https://evil.example.com"),
        }
    }

    async fn get(&self, by: &As<'_>, path: &str) -> (u16, Value) {
        ask(self.request(Method::GET, path, by)).await
    }

    async fn send(&self, by: &As<'_>, method: Method, path: &str, body: Value) -> (u16, Value) {
        ask(self.request(method, path, by).json(&body)).await
    }

    async fn post(&self, by: &As<'_>, path: &str, body: Value) -> (u16, Value) {
        self.send(by, Method::POST, path, body).await
    }

    async fn sql(&self, by: &As<'_>, sql: &str) -> Value {
        let (status, body) = self.post(by, "/v1/sql", json!({ "sql": sql })).await;
        assert_eq!(status, 200, "{sql}: {body}");
        body["rows"].clone()
    }

    async fn upload(&self, token: &str, batch: &BatchEnvelope) {
        let (status, body) = ask(self
            .request(Method::POST, "/v1/ingest/batches", &As::Token(token))
            .header("idempotency-key", new_ulid())
            .json(batch))
        .await;
        assert_eq!(status, 200, "{body}");
    }

    async fn listen(&self, by: &As<'_>) -> Response {
        let answer = self.request(Method::GET, "/v1/stream", by).send().await;
        let answer = answer.unwrap();
        assert_eq!(answer.status(), 200);
        answer
    }
}

async fn ask(request: RequestBuilder) -> (u16, Value) {
    let answer = request.send().await.unwrap();
    let status = answer.status().as_u16();
    assert_eq!(
        answer.headers()["x-tapekeep-protocol"],
        "1",
        "{}",
        answer.url()
    );
    let text = answer.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

fn failing_session(uid: &str, repo: &str, visibility: Visibility) -> BatchEnvelope {
    let now = Utc::now();
    let event = |n: i64| EventRecord {
        event_uid: format!("{uid}-e{n}"),
        session_uid: uid.into(),
        seq_num: n,
        parent_event_uid: None,
        event_kind: EventKind::ToolResult,
        role: Some("tool".into()),
        model: None,
        occurred_at: now,
        text_body: format!("entry {n} of {uid}"),
        tool_call: Some(ToolCallRecord {
            started_session_uid: None,
            call_id: Some(format!("c{n}")),
            tool_name: "Bash".into(),
            status: ToolStatus::Error,
            exit_code: Some(1),
            duration_ms: Some(20),
            error_fingerprint: Some("fp".into()),
            error_summary: Some("no such file".into()),
        }),
        usage: (n == 1).then(|| UsageRecord {
            dedup_key: format!("{uid}-u"),
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: 300,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        }),
        files_touched: Vec::new(),
        redaction_count: 0,
        raw_verbatim_json: "{}".into(),
        duration_ms: Some(20),
        ttft_ms: None,
        cost_usd: Some(0.5),
        cost_estimated: None,
        span_kind: None,
    };
    let asked = EventRecord {
        event_kind: EventKind::UserMsg,
        role: Some("user".into()),
        tool_call: None,
        cost_usd: None,
        duration_ms: None,
        ..event(0)
    };
    BatchEnvelope {
        schema_version: WIRE_SCHEMA_VERSION,
        client_id: "cli_test".into(),
        host_label: "laptop".into(),
        redaction_proof: RedactionProof {
            checked: true,
            redactor_version: "test".into(),
            ruleset_sha256: "a".repeat(64),
            counts: BTreeMap::new(),
        },
        sessions: vec![SessionUpsert {
            session_uid: uid.into(),
            harness: HarnessKind::ClaudeCode,
            external_session_id: uid.into(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some(format!("title of {uid}")),
            repo_slug: Some(repo.into()),
            git_branch: None,
            cwd_hash: None,
            primary_model: Some("model-1".into()),
            visibility: Some(visibility),
            title_from_tool: false,
            started_at: now,
        }],
        events: std::iter::once(asked).chain((1..=3).map(event)).collect(),
    }
}

// why: two people with one private session each, in two repositories
async fn filled() -> Server {
    let s = Server::start().await;
    for (handle, uid, repo, visibility) in [
        ("ann", "ann-team", API, Visibility::Team),
        ("ann", "ann-private", API, Visibility::Private),
        ("bob", "bob-team", WEB, Visibility::Team),
        ("bob", "bob-private", WEB, Visibility::Private),
    ] {
        let token = s.token(handle, TokenScope::Ingest, None).await;
        s.upload(&token, &failing_session(uid, repo, visibility))
            .await;
        let score = json!({ "session_uid": uid, "name": "tone", "value_num": 0.5 });
        let (status, body) = s.post(&As::Token(&token), "/v1/scores", score).await;
        assert_eq!(status, 201, "{body}");
    }
    s
}

fn column(rows: &Value, at: usize) -> Vec<String> {
    let mut found: Vec<String> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[at].as_str().unwrap().to_string())
        .collect();
    found.sort();
    found
}

fn field(list: &Value, key: &str) -> Vec<String> {
    let mut found: Vec<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[key].as_str().unwrap().to_string())
        .collect();
    found.sort();
    found
}

fn keys(object: &Value) -> Vec<&str> {
    let mut found: Vec<&str> = object
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    found.sort_unstable();
    found
}

fn sorted(names: &str) -> Vec<&str> {
    let mut names: Vec<&str> = names.split_whitespace().collect();
    names.sort_unstable();
    names
}

const READS: [&str; 11] = [
    "/v1/stream",
    "/v1/sessions/ann-team/scores",
    "/v1/signals",
    "/v1/signals/hits",
    "/v1/signals/proposals",
    "/v1/datasets",
    "/v1/datasets/x/items",
    "/v1/evals/runs",
    "/v1/evals/runs/x",
    "/v1/evals/compare?baseline=x&candidate=y",
    "/v1/evals/compare",
];

const POSTS_THAT_READ: [&str; 2] = ["/v1/sql", "/v1/signals/retry-loop/test"];

fn writes() -> [(Method, &'static str); 11] {
    [
        (Method::POST, "/v1/scores"),
        (Method::DELETE, "/v1/scores/x"),
        (Method::POST, "/v1/signals"),
        (Method::PATCH, "/v1/signals/retry-loop"),
        (Method::DELETE, "/v1/signals/x"),
        (Method::POST, "/v1/signals/proposals/x/approve"),
        (Method::POST, "/v1/signals/proposals/x/dismiss"),
        (Method::POST, "/v1/datasets"),
        (Method::POST, "/v1/datasets/x/items"),
        (Method::DELETE, "/v1/datasets/x/items/y"),
        (Method::POST, "/v1/evals/runs"),
    ]
}

#[tokio::test]
async fn nobody_gets_in_without_the_right_token_or_from_another_website() {
    let s = filled().await;
    let owner = s.cookie("owner").await;
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let mcp = s.token("ann", TokenScope::McpRead, None).await;
    let export = s.token("ann", TokenScope::Export, None).await;
    for by in [As::Nobody, As::Token("tk_rd_nonsense"), As::Token(&ingest)] {
        for path in READS {
            assert_eq!(s.get(&by, path).await.0, 401, "{path}");
        }
        for path in POSTS_THAT_READ {
            let (status, body) = s.post(&by, path, json!({ "sql": "SELECT 1" })).await;
            assert_eq!(
                (status, &body["error"]["code"]),
                (401, &json!("E_AUTH_REQUIRED")),
                "{path}"
            );
        }
    }
    for path in POSTS_THAT_READ {
        let ask = json!({ "sql": "SELECT 1" });
        assert_eq!(
            s.post(&As::OtherSite(&owner), path, ask.clone()).await.0,
            403,
            "{path}"
        );
        assert_eq!(
            s.post(&As::Browser(&owner), path, ask.clone()).await.0,
            200,
            "{path}"
        );
        assert_eq!(s.post(&As::Token(&mcp), path, ask).await.0, 200, "{path}");
    }
    for (method, path) in writes() {
        let send = async |by: As<'_>| s.send(&by, method.clone(), path, json!({})).await;
        for by in [As::Nobody, As::Token("tk_in_nonsense")] {
            assert_eq!(send(by).await.0, 401, "{method} {path}");
        }
        for by in [
            As::Token(&read),
            As::Token(&mcp),
            As::Token(&export),
            As::OtherSite(&owner),
        ] {
            let (status, body) = send(by).await;
            assert_eq!(
                (status, &body["error"]["code"]),
                (403, &json!("E_FORBIDDEN")),
                "{method} {path}"
            );
        }
        let (status, body) = send(As::Browser(&owner)).await;
        assert!(
            [200, 201, 400, 404, 422].contains(&status),
            "{method} {path}: {status} {body}"
        );
    }
    for path in ["/v1/signals", "/v1/sql"] {
        let method = if path == "/v1/sql" {
            Method::POST
        } else {
            Method::GET
        };
        let old = s
            .request(method, path, &As::Token(&read))
            .header("x-tapekeep-protocol", "9");
        assert_eq!(
            ask(old.json(&json!({ "sql": "SELECT 1" }))).await.0,
            426,
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_backfill_needs_more_than_an_upload_token() {
    let s = filled().await;
    let path = "/v1/signals/backfill";
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let owner = s.cookie("owner").await;
    for (by, status, code) in [
        (As::Nobody, 401, "E_AUTH_REQUIRED"),
        (As::Token("tk_rd_nonsense"), 401, "E_AUTH_REQUIRED"),
        (As::Token(&ingest), 403, "E_FORBIDDEN"),
        (As::OtherSite(&owner), 403, "E_FORBIDDEN"),
    ] {
        let (got, body) = s.post(&by, path, json!({})).await;
        assert_eq!((got, &body["error"]["code"]), (status, &json!(code)));
    }
    let rule = json!({"name": "two-in-a-row", "description": "", "mode": "deterministic",
        "rule_json": {"kind": "retry_loop", "min_consecutive": 2}, "severity": "high"});
    let (status, body) = s.post(&As::Browser(&owner), "/v1/signals", rule).await;
    assert_eq!(status, 201, "{body}");
    let only = json!({"rule_id": "two-in-a-row", "limit": 10});
    let (status, done) = s.post(&As::Token(&read), path, only.clone()).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(
        done,
        json!({"sessions_scanned": 3, "rules_evaluated": 1, "hits_added": 3,
            "costs_estimated": 0, "prices_as_of": PRICES_AS_OF})
    );
    let (_, done) = s.post(&As::Browser(&owner), path, only).await;
    assert_eq!(
        (&done["sessions_scanned"], &done["hits_added"]),
        (&json!(4), &json!(1)),
        "{done}"
    );
    let empty = s.request(Method::POST, path, &As::Browser(&owner));
    let (status, done) = ask(empty).await;
    assert_eq!((status, &done["hits_added"]), (200, &json!(0)), "{done}");
    for (bad, status) in [
        (json!({"limit": 0}), 400),
        (json!({"limit": 5001}), 400),
        (json!({"limit": "all"}), 400),
        (json!({"rule_id": "no-such-rule"}), 404),
        (json!({"rule_id": "x".repeat(5000)}), 413),
    ] {
        let (got, body) = s.post(&As::Token(&read), path, bad.clone()).await;
        assert_eq!(got, status, "{bad}: {body}");
    }
}

fn state_of<'a>(status: &'a Value, handle: &str) -> &'a Value {
    let people = status["developers"].as_array().unwrap();
    people.iter().find(|p| p["actor_handle"] == handle).unwrap()
}

#[tokio::test]
async fn a_collector_reports_with_its_upload_token_and_the_team_sees_it() {
    let s = Server::start().await;
    let (beat, status) = ("/v1/collector/heartbeat", "/v1/collectors/status");
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let admin = s.token("bob", TokenScope::Admin, None).await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let owner = s.cookie("owner").await;
    for (by, code) in [
        (As::Nobody, 401),
        (As::Token("tk_ing_nonsense"), 401),
        (As::Browser(&owner), 401),
        (As::Token(&read), 403),
    ] {
        assert_eq!(s.post(&by, beat, json!({})).await.0, code);
    }
    for by in [As::Nobody, As::Token(&ingest)] {
        assert_eq!(s.get(&by, status).await.0, 401);
    }
    let (_, before) = s.get(&As::Token(&read), status).await;
    assert_eq!(before["self_handle"], "ann");
    assert_eq!(before["stale_after_secs"], 180);
    assert_eq!(state_of(&before, "ann")["state"], "never");
    assert_eq!(state_of(&before, "ann")["is_self"], true);
    assert_eq!(state_of(&before, "adam")["last_seen_at"], Value::Null);

    let told = json!({"client_id": "laptop", "status": "active", "collector_version": "1.1.1",
        "actor_handle": "owner", "last_seen_at": "2099-01-01T00:00:00Z"});
    let (code, ack) = s.post(&As::Token(&ingest), beat, told).await;
    assert_eq!((code, &ack["ok"]), (200, &json!(true)), "{ack}");
    let now = ack["server_time"].as_str().unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(now).is_ok(), "{now}");
    let empty = s.request(Method::POST, beat, &As::Token(&admin));
    assert_eq!(ask(empty).await.0, 200);
    let (_, seen) = s.get(&As::Browser(&owner), status).await;
    assert_eq!(seen["developers"][0]["actor_handle"], "owner");
    assert_eq!(state_of(&seen, "owner")["state"], "never", "{seen}");
    for handle in ["ann", "bob"] {
        let person = state_of(&seen, handle);
        assert_eq!(person["state"], "recording", "{seen}");
        assert_eq!(person["active_collectors"], 1);
        assert_eq!(person["last_upload_at"], Value::Null);
        assert!(
            person["last_seen_at"].as_str().unwrap() < "2099",
            "{person}"
        );
    }
    let stop = json!({"client_id": "laptop", "status": "stopped"});
    assert_eq!(s.post(&As::Token(&ingest), beat, stop).await.0, 200);
    let (_, seen) = s.get(&As::Token(&read), status).await;
    assert_eq!(state_of(&seen, "ann")["state"], "stopped");

    s.upload(&ingest, &failing_session("up", API, Visibility::Team))
        .await;
    let (_, seen) = s.get(&As::Token(&read), status).await;
    let ann = state_of(&seen, "ann");
    assert_eq!(ann["state"], "recording", "an upload is a sign of life");
    assert_eq!(ann["last_upload_at"], ann["last_seen_at"], "{ann}");

    for (bad, code) in [
        (json!({"status": "asleep"}), 400),
        (json!([1]), 400),
        (json!({"client_id": "x".repeat(200)}), 400),
        (json!({"client_id": "x".repeat(5000)}), 413),
    ] {
        let (got, body) = s.post(&As::Token(&ingest), beat, bad.clone()).await;
        assert_eq!(got, code, "{bad}: {body}");
    }
    let (_, api) = s.get(&As::Nobody, "/v1/openapi.json").await;
    for (path, method) in [
        (beat, "post"),
        (status, "get"),
        ("/v1/signals/backfill", "post"),
    ] {
        assert!(api["paths"][path][method].is_object(), "{path}");
    }
}

#[tokio::test]
async fn the_api_marks_an_estimated_cost() {
    let s = Server::start().await;
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let mut batch = failing_session("est", API, Visibility::Team);
    for event in &mut batch.events {
        event.cost_usd = None;
        event.model = Some("claude-opus-5-6".into());
    }
    s.upload(&ingest, &batch).await;
    s.upload(&ingest, &failing_session("told", API, Visibility::Team))
        .await;
    for (uid, is_estimated) in [("est", true), ("told", false)] {
        let (_, page) = s
            .get(&As::Token(&read), &format!("/v1/sessions/{uid}"))
            .await;
        let session = &page["session"];
        assert_eq!(session["cost_estimated"], is_estimated, "{session}");
        assert!(session["cost_usd"].as_f64().unwrap() > 0.0, "{session}");
        assert_eq!(page["events"][1]["cost_estimated"], is_estimated);
        assert_eq!(page["events"][2]["cost_estimated"], false);
    }
}

#[tokio::test]
async fn the_console_opens_at_its_new_pages() {
    let s = Server::start().await;
    let ann = s.cookie("ann").await;
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for page in ["/signals", "/evals", "/sql"] {
        let url = format!("{}{page}", s.url);
        let stranger = http.get(&url).send().await.unwrap();
        assert_eq!(stranger.headers()["location"], "/login", "{page}");
        let known = http.get(&url).header("cookie", &ann).send().await.unwrap();
        assert_eq!(known.status(), 200, "{page}");
        assert!(known.text().await.unwrap().contains("<html"), "{page}");
    }
}

#[tokio::test]
async fn a_list_of_sessions_has_the_new_fields_and_is_kept_to_one_signal() {
    let s = filled().await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let (_, list) = s.get(&As::Token(&read), "/v1/sessions").await;
    let readable = ["ann-private", "ann-team", "bob-team"];
    assert_eq!(field(&list, "session_uid"), readable);
    let id = list[0]["signals"][0]["signal_id"].as_str().unwrap();
    for (signal, expected) in [
        ("retry-loop", &readable[..]),
        (id, &readable[..]),
        ("%20", &readable[..]),
        ("cache-thrash", &[]),
        ("nothing", &[]),
    ] {
        let path = format!("/v1/sessions?signal={signal}");
        let (status, kept) = s.get(&As::Token(&read), &path).await;
        assert_eq!(status, 200, "{path}: {kept}");
        assert_eq!(field(&kept, "session_uid"), expected, "{path}");
    }
    for ses in list.as_array().unwrap() {
        let badge = json!([{ "signal_id": ses["signals"][0]["signal_id"], "name": "retry-loop",
                             "severity": "high", "count": 1 }]);
        assert_eq!(ses["signals"], badge, "{ses}");
        assert_eq!(ses["avg_score"], 0.5);
        assert_eq!(ses["cost_usd"], 1.5);
        assert_eq!(ses["duration_ms"], 20);
    }
    let (_, one) = s.get(&As::Token(&read), "/v1/sessions/ann-team").await;
    assert_eq!(one["session"]["signals"][0]["name"], "retry-loop");
    assert_eq!(one["events"][1]["cost_usd"], 0.5);
}

#[tokio::test]
async fn scores_go_in_come_out_and_go_away() {
    let s = filled().await;
    let ann = s.token("ann", TokenScope::Ingest, None).await;
    let bob = s.token("bob", TokenScope::Ingest, None).await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let score = json!({
        "session_uid": "ann-team", "event_uid": "ann-team-e1", "name": "correctness",
        "value_num": 1.0, "label": "pass", "source": "human", "comment": "right",
    });
    let (status, made) = s.post(&As::Token(&ann), "/v1/scores", score).await;
    assert_eq!(status, 201, "{made}");
    let shape = "score_uid session_uid event_uid name value_num label source comment actor_handle created_at";
    assert_eq!(keys(&made), sorted(shape));
    assert_eq!(
        (&made["source"], &made["actor_handle"]),
        (&json!("human"), &json!("ann"))
    );
    let (_, scores) = s
        .get(&As::Token(&read), "/v1/sessions/ann-team/scores")
        .await;
    assert_eq!((scores.as_array().unwrap().len(), &scores[0]), (2, &made));

    let path = format!("/v1/scores/{}", made["score_uid"].as_str().unwrap());
    assert_eq!(
        s.send(&As::Token(&bob), Method::DELETE, &path, json!({}))
            .await
            .0,
        403
    );
    let (status, gone) = s
        .send(&As::Token(&ann), Method::DELETE, &path, json!({}))
        .await;
    assert_eq!(
        (status, gone),
        (
            200,
            json!({ "deleted": true, "score_uid": made["score_uid"] })
        )
    );
    assert_eq!(
        s.send(&As::Token(&ann), Method::DELETE, &path, json!({}))
            .await
            .0,
        404
    );

    for (bad, expected) in [
        (
            json!({ "session_uid": "bob-private", "name": "x", "value_num": 1 }),
            404,
        ),
        (json!({ "session_uid": "ann-team", "name": "x" }), 400),
        (
            json!({ "session_uid": "ann-team", "name": "x", "value_num": "high" }),
            422,
        ),
        (json!({ "name": "x", "value_num": 1 }), 422),
        (
            json!({ "session_uid": "ann-team", "name": "x", "value_num": 1,
                 "comment": "github_pat_11AAAAAAA0abcdefghijkl" }),
            422,
        ),
    ] {
        let (status, body) = s.post(&As::Token(&ann), "/v1/scores", bad.clone()).await;
        assert_eq!(status, expected, "{bad}: {body}");
        assert!(body["error"]["hint"].is_string(), "{body}");
        assert!(!body.to_string().contains("github_pat_11"), "{body}");
    }
}

#[tokio::test]
async fn owners_and_admins_change_signal_rules_over_the_api() {
    let s = filled().await;
    let (owner, adam, ann) = (
        s.cookie("owner").await,
        s.cookie("adam").await,
        s.cookie("ann").await,
    );
    let read = s.token("ann", TokenScope::Read, None).await;
    let ingest = s.token("owner", TokenScope::Ingest, None).await;
    let (_, rules) = s.get(&As::Token(&read), "/v1/signals").await;
    let shape = "signal_id name description mode rule_json severity enabled webhook_url hits_24h hits_7d daily_7d created_at updated_at";
    assert_eq!(keys(&rules[0]), sorted(shape));
    assert_eq!(rules.as_array().unwrap().len(), 5);
    assert_eq!(
        (&rules[0]["name"], &rules[0]["hits_24h"]),
        (&json!("retry-loop"), &json!(3))
    );
    assert_eq!(rules[0]["daily_7d"], json!([0, 0, 0, 0, 0, 0, 3]));

    let rule = json!({
        "name": "two-errors", "description": "Two in a row", "mode": "deterministic",
        "severity": "medium", "rule_json": { "kind": "retry_loop", "min_consecutive": 2 },
    });
    for by in [As::Browser(&ann), As::Token(&ingest)] {
        assert_eq!(s.post(&by, "/v1/signals", rule.clone()).await.0, 403);
        let off = json!({ "enabled": false });
        assert_eq!(
            s.send(&by, Method::PATCH, "/v1/signals/retry-loop", off)
                .await
                .0,
            403
        );
        assert_eq!(
            s.send(&by, Method::DELETE, "/v1/signals/retry-loop", json!({}))
                .await
                .0,
            403
        );
    }
    let (status, made) = s
        .post(&As::Browser(&adam), "/v1/signals", rule.clone())
        .await;
    assert_eq!((status, keys(&made)), (201, sorted(shape)), "{made}");
    assert_eq!(
        s.post(&As::Browser(&owner), "/v1/signals", rule).await.0,
        409
    );

    let (status, told) = s
        .post(&As::Token(&read), "/v1/signals/two-errors/test", json!({}))
        .await;
    assert_eq!(status, 200, "{told}");
    assert_eq!(
        (&told["sessions_scanned"], &told["matched_count"]),
        (&json!(3), &json!(3))
    );
    assert_eq!(
        keys(&told["matches"][0]),
        sorted("session_uid title reason event_uid")
    );
    assert_eq!(
        field(&told["matches"], "session_uid"),
        ["ann-private", "ann-team", "bob-team"]
    );

    let id = made["signal_id"].as_str().unwrap();
    let change = json!({ "enabled": false, "severity": "info" });
    let path = format!("/v1/signals/{id}");
    let (status, changed) = s
        .send(&As::Browser(&owner), Method::PATCH, &path, change)
        .await;
    assert_eq!(
        (status, &changed["enabled"], &changed["severity"]),
        (200, &json!(false), &json!("info"))
    );
    let bad = json!({ "rule_json": { "kind": "retry_loop", "min_consecutive": -1 } });
    assert_eq!(
        s.send(&As::Browser(&owner), Method::PATCH, &path, bad)
            .await
            .0,
        400
    );
    let (status, gone) = s
        .send(&As::Browser(&owner), Method::DELETE, &path, json!({}))
        .await;
    assert_eq!(
        (status, gone),
        (200, json!({ "deleted": true, "signal_id": id }))
    );
    let built_in = "/v1/signals/retry-loop";
    assert_eq!(
        s.send(&As::Browser(&owner), Method::DELETE, built_in, json!({}))
            .await
            .0,
        409
    );

    let hits = "/v1/signals/hits?signal=retry-loop";
    let (_, found) = s.get(&As::Token(&read), hits).await;
    let shape = "hit_uid signal_id signal_name severity session_uid event_uid reason detail_json created_at";
    assert_eq!(keys(&found[0]), sorted(shape));
    assert_eq!(
        field(&found, "session_uid"),
        ["ann-private", "ann-team", "bob-team"]
    );
    let (_, found) = s
        .get(
            &As::Token(&read),
            &format!("{hits}&session=ann-team&limit=50"),
        )
        .await;
    assert_eq!(field(&found, "session_uid"), ["ann-team"]);
    let (_, found) = s
        .get(&As::Token(&read), &format!("{hits}&session=bob-private"))
        .await;
    assert_eq!(found, json!([]));
    assert_eq!(
        s.get(&As::Token(&read), &format!("{hits}&limit=x")).await.0,
        400
    );
}

#[tokio::test]
async fn anybody_previews_and_proposes_a_rule_and_only_managers_approve_it() {
    let s = filled().await;
    let (owner, adam, ann) = (
        s.cookie("owner").await,
        s.cookie("adam").await,
        s.cookie("ann").await,
    );
    let read = s.token("ann", TokenScope::Read, None).await;
    let mcp = s.token("ann", TokenScope::McpRead, None).await;
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let preview = "/v1/signals/preview";
    let proposals = "/v1/signals/proposals";
    let rule = json!({ "kind": "event_match", "tool_name": "^Bash$", "text_pattern": "entry 2" });
    let asked = json!({ "rule_json": rule });
    let idea = |name: &str| {
        json!({ "name": name, "rule_json": rule, "rationale": "Seen often",
                "sample_session_uids": ["ann-team", "bob-private"] })
    };
    for (path, body) in [(preview, asked.clone()), (proposals, idea("x"))] {
        for (by, status) in [
            (As::Nobody, 401),
            (As::Token("tk_in_nonsense"), 401),
            (As::OtherSite(&owner), 403),
        ] {
            assert_eq!(s.post(&by, path, body.clone()).await.0, status, "{path}");
        }
        let old = s
            .request(Method::POST, path, &As::Token(&read))
            .header("x-tapekeep-protocol", "9");
        assert_eq!(ask(old.json(&body)).await.0, 426, "{path}");
    }

    for (by, count) in [
        (As::Token(&read), 3),
        (As::Token(&mcp), 3),
        (As::Browser(&ann), 3),
        (As::Browser(&owner), 4),
        (As::Token(&ingest), 0),
    ] {
        let (status, told) = s.post(&by, preview, asked.clone()).await;
        assert_eq!(status, 200, "{told}");
        assert_eq!(told["sessions_scanned"], count, "{told}");
        assert_eq!(told["matched_count"], count, "{told}");
        assert_eq!(told["matches"].as_array().unwrap().len(), count);
    }
    let (_, told) = s.post(&As::Token(&read), preview, asked).await;
    assert_eq!(
        keys(&told),
        sorted("sessions_scanned matched_count matches")
    );
    let first = &told["matches"][0];
    let uid = first["session_uid"].as_str().unwrap();
    assert_eq!(first["event_uid"], format!("{uid}-e2"));
    assert_eq!(
        first["reason"],
        format!("Matched 1 tool_result span (Bash): entry 2 of {uid}")
    );
    for bad in [
        json!({ "mode": "llm", "rule_json": { "prompt": "x" } }),
        json!({ "rule_json": { "kind": "event_match" } }),
        json!({}),
    ] {
        let (status, body) = s.post(&As::Token(&read), preview, bad.clone()).await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (400, &json!("E_INVALID_INPUT")),
            "{bad}"
        );
    }

    let (status, made) = s
        .post(&As::Token(&read), proposals, idea("entry-two"))
        .await;
    assert_eq!(status, 201, "{made}");
    let shape = "proposal_id name description mode rule_json severity rationale sample_session_uids preview_matched_count preview_scanned_count proposed_by_actor proposed_by_source status reviewed_by_actor review_note created_signal_id created_at reviewed_at";
    assert_eq!(keys(&made), sorted(shape));
    for (key, value) in [
        ("status", json!("pending")),
        ("mode", json!("deterministic")),
        ("severity", json!("medium")),
        ("description", json!("")),
        ("proposed_by_source", json!("api")),
        ("proposed_by_actor", json!("ann")),
        ("preview_matched_count", json!(3)),
        ("sample_session_uids", json!(["ann-team"])),
        ("reviewed_at", Value::Null),
    ] {
        assert_eq!(made[key], value, "{key}");
    }
    assert_eq!(
        s.post(&As::Token(&mcp), proposals, idea("entry-two"))
            .await
            .0,
        409
    );
    let mut by_upload = idea("from-upload");
    by_upload["proposed_by_source"] = json!("cli");
    let (status, uploaded) = s.post(&As::Token(&ingest), proposals, by_upload).await;
    assert_eq!(status, 201, "{uploaded}");
    assert_eq!(
        (
            &uploaded["preview_scanned_count"],
            &uploaded["sample_session_uids"],
            &uploaded["proposed_by_source"]
        ),
        (&json!(0), &json!([]), &json!("cli"))
    );

    let approve = format!(
        "{proposals}/{}/approve",
        made["proposal_id"].as_str().unwrap()
    );
    let dismiss = format!(
        "{proposals}/{}/dismiss",
        uploaded["proposal_id"].as_str().unwrap()
    );
    for by in [As::Browser(&ann), As::Token(&read), As::Token(&ingest)] {
        for path in [&approve, &dismiss] {
            assert_eq!(s.post(&by, path, json!({})).await.0, 403, "{path}");
        }
    }
    let nothing = s.request(Method::POST, &approve, &As::Browser(&adam));
    let (status, done) = ask(nothing).await;
    assert_eq!((status, keys(&done)), (200, sorted("proposal signal")));
    assert_eq!(done["proposal"]["status"], "approved");
    assert_eq!(done["proposal"]["reviewed_by_actor"], "adam");
    assert_eq!(
        done["proposal"]["created_signal_id"],
        done["signal"]["signal_id"]
    );
    assert_eq!(done["signal"]["enabled"], true);
    let note = json!({ "review_note": "Already covered" });
    let (status, done) = s.post(&As::Browser(&owner), &dismiss, note).await;
    assert_eq!((status, keys(&done)), (200, vec!["proposal"]));
    assert_eq!(done["proposal"]["review_note"], "Already covered");
    assert_eq!(
        s.post(&As::Browser(&owner), &dismiss, json!({})).await.0,
        409
    );
    let missing = format!("{proposals}/sigp_none/approve");
    assert_eq!(
        s.post(&As::Browser(&owner), &missing, json!({})).await.0,
        404
    );

    let by = As::Token(&read);
    for (query, count) in [
        ("", 0),
        ("?status=pending", 0),
        ("?status=approved", 1),
        ("?status=dismissed", 1),
        ("?status=all", 2),
        ("?status=all&limit=1", 1),
    ] {
        let (status, found) = s.get(&by, &format!("{proposals}{query}")).await;
        assert_eq!((status, keys(&found)), (200, vec!["proposals"]));
        assert_eq!(
            found["proposals"].as_array().unwrap().len(),
            count,
            "{query}"
        );
    }
    for query in ["?status=open", "?limit=0", "?limit=x"] {
        let (status, _) = s.get(&by, &format!("{proposals}{query}")).await;
        assert_eq!(status, 400, "{query}");
    }
}

#[tokio::test]
async fn an_eval_goes_from_a_session_to_a_comparison() {
    let s = filled().await;
    let ann = s.token("ann", TokenScope::Ingest, None).await;
    let read = s.token("ann", TokenScope::Read, None).await;
    let (ann, read) = (As::Token(&ann), As::Token(&read));
    let (status, set) = s
        .post(
            &ann,
            "/v1/datasets",
            json!({ "name": "auth-bugfixes-v2", "description": "Fixes" }),
        )
        .await;
    assert_eq!(status, 201, "{set}");
    let items = "/v1/datasets/auth-bugfixes-v2/items";
    let promoted = json!({ "source_session_uid": "ann-team", "source_event_uid": "ann-team-e2" });
    let (status, first) = s.post(&ann, items, promoted).await;
    assert_eq!(status, 201, "{first}");
    let shape = "item_uid dataset_id source_session_uid source_event_uid title input_json expected_json metadata_json created_at";
    assert_eq!(keys(&first), sorted(shape));
    let own = json!({ "title": "Mine", "input_json": { "q": 1 }, "expected_json": { "a": 2 } });
    let (_, second) = s.post(&ann, items, own).await;
    let hidden = json!({ "source_session_uid": "bob-private" });
    assert_eq!(s.post(&ann, items, hidden).await.0, 404);
    let (_, listed) = s.get(&read, &format!("{items}?limit=200")).await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["input_json"]["text"], "entry 0 of ann-team");
    assert_eq!(listed[0]["expected_json"]["text"], "entry 2 of ann-team");
    let after = format!("{items}?after={}", listed[0]["item_uid"].as_str().unwrap());
    assert_eq!(s.get(&read, &after).await.1, json!([listed[1]]));

    let run = |passed: [bool; 2], baseline: Value| {
        let result = |item: &Value, passed: bool| {
            json!({ "item_uid": item["item_uid"], "output_json": { "ok": passed }, "passed": passed,
                    "score_num": 1.0, "latency_ms": 1200, "cost_usd": 0.04, "error_text": null })
        };
        json!({ "dataset": "auth-bugfixes-v2", "name": "nightly", "git_sha": "4f1c2ab",
                "model": "model-1", "baseline_run_uid": baseline,
                "results": [result(&first, passed[0]), result(&second, passed[1])] })
    };
    let (status, before) = s
        .post(&ann, "/v1/evals/runs", run([true, false], Value::Null))
        .await;
    assert_eq!(status, 201, "{before}");
    let shape = "run_uid dataset_id dataset_name name git_sha model baseline_run_uid total_cases passed_cases pass_rate p95_ms total_cost_usd created_at";
    assert_eq!(
        (keys(&before), keys(&before["run"])),
        (sorted("run results"), sorted(shape))
    );
    let baseline = before["run"]["run_uid"].clone();
    let (_, now) = s
        .post(&ann, "/v1/evals/runs", run([true, true], baseline.clone()))
        .await;
    let candidate = now["run"]["run_uid"].as_str().unwrap();
    let (status, same) = s.get(&read, &format!("/v1/evals/runs/{candidate}")).await;
    assert_eq!((status, &same), (200, &now));

    let baseline = baseline.as_str().unwrap();
    let path = format!("/v1/evals/compare?baseline={baseline}&candidate={candidate}");
    let (status, both) = s.get(&read, &path).await;
    assert_eq!(
        (status, &both["pass_rate_delta"]),
        (200, &json!(0.5)),
        "{both}"
    );
    let shape = "baseline candidate pass_rate_delta p95_ms_delta cost_usd_delta cases";
    assert_eq!(keys(&both), sorted(shape));
    let shape =
        "item_uid title source_session_uid input_json expected_json baseline candidate status";
    assert_eq!(keys(&both["cases"][0]), sorted(shape));
    let status_of = |item: &Value| {
        let cases = both["cases"].as_array().unwrap();
        let case = cases.iter().find(|c| c["item_uid"] == item["item_uid"]);
        case.unwrap()["status"].clone()
    };
    assert_eq!(
        (status_of(&first), status_of(&second)),
        (json!("same_pass"), json!("improved"))
    );
    assert_eq!(s.get(&read, "/v1/evals/compare?baseline=x").await.0, 400);

    let (_, runs) = s
        .get(&read, "/v1/evals/runs?dataset=auth-bugfixes-v2&limit=1")
        .await;
    assert_eq!(runs.as_array().unwrap().len(), 1);
    let (_, sets) = s.get(&read, "/v1/datasets").await;
    let shape = "dataset_id name description item_count run_count latest_pass_rate created_at";
    assert_eq!(keys(&sets[0]), sorted(shape));
    assert_eq!(
        (&sets[0]["item_count"], &sets[0]["run_count"]),
        (&json!(2), &json!(2))
    );
    let gone = format!("{items}/{}", second["item_uid"].as_str().unwrap());
    let (status, body) = s.send(&ann, Method::DELETE, &gone, json!({})).await;
    assert_eq!(
        (status, body),
        (
            200,
            json!({ "deleted": true, "item_uid": second["item_uid"] })
        )
    );
}

#[tokio::test]
async fn a_large_eval_run_is_taken_and_a_huge_one_is_refused() {
    let s = Server::start().await;
    let ann = s.token("ann", TokenScope::Ingest, None).await;
    let ann = As::Token(&ann);
    s.post(&ann, "/v1/datasets", json!({ "name": "big" })).await;
    let mut results = Vec::new();
    for n in 0..5 {
        let item = json!({ "title": format!("{n}"), "input_json": n });
        let (_, item) = s.post(&ann, "/v1/datasets/big/items", item).await;
        results.push(json!({ "item_uid": item["item_uid"], "passed": true,
                             "output_json": "x".repeat(800_000) }));
    }
    let run = json!({ "dataset": "big", "results": results });
    let (status, body) = s.post(&ann, "/v1/evals/runs", run).await;
    assert_eq!(status, 201, "{:.300}", body.to_string());
    let huge = json!({ "dataset": "big", "name": "x".repeat(17 << 20), "results": [] });
    assert_eq!(s.post(&ann, "/v1/evals/runs", huge).await.0, 413);
}

#[tokio::test]
async fn sql_answers_each_person_with_what_they_may_read() {
    let s = filled().await;
    let ann_read = s.token("ann", TokenScope::Read, None).await;
    let api_only = s.token("ann", TokenScope::McpRead, Some(&[API])).await;
    let web_only = s.token("ann", TokenScope::Read, Some(&[WEB])).await;
    let (owner, audra) = (s.cookie("owner").await, s.cookie("audra").await);
    let everything = vec!["ann-private", "ann-team", "bob-private", "bob-team"];
    for (who, by, visible) in [
        (
            "ann",
            As::Token(&ann_read),
            vec!["ann-private", "ann-team", "bob-team"],
        ),
        (
            "ann in api",
            As::Token(&api_only),
            vec!["ann-private", "ann-team"],
        ),
        ("ann in web", As::Token(&web_only), vec!["bob-team"]),
        ("owner", As::Browser(&owner), everything.clone()),
        ("audra", As::Browser(&audra), everything),
    ] {
        for view in ["v_traces", "v_spans", "v_scores", "v_signal_hits"] {
            let rows = s
                .sql(&by, &format!("SELECT DISTINCT trace_uid FROM {view}"))
                .await;
            assert_eq!(column(&rows, 0), visible, "{who}: {view}");
        }
    }
    let by = As::Token(&ann_read);
    let ask = json!({ "sql": "SELECT span_uid, cost_usd FROM v_spans", "limit": 2 });
    let (_, answer) = s.post(&by, "/v1/sql", ask).await;
    assert_eq!(
        keys(&answer),
        sorted("columns rows row_count truncated elapsed_ms backend")
    );
    assert_eq!(answer["columns"], json!(["span_uid", "cost_usd"]));
    assert_eq!(
        (&answer["row_count"], &answer["truncated"]),
        (&json!(2), &json!(true))
    );
    for sql in [
        "SELECT * FROM operators",
        "SELECT token_hash FROM tokens",
        "SELECT * FROM operator_sessions",
        "SELECT * FROM audit_log",
        "SELECT * FROM sessions",
        "SELECT 1; SELECT 2",
        "DELETE FROM v_traces",
        "PRAGMA table_info(operators)",
        "",
    ] {
        let (status, body) = s
            .post(&As::Browser(&owner), "/v1/sql", json!({ "sql": sql }))
            .await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (400, &json!("E_INVALID_INPUT")),
            "{sql}: {body}"
        );
    }
    assert_eq!(
        s.post(&by, "/v1/sql", json!({ "query": "SELECT 1" }))
            .await
            .0,
        422
    );
}

// why: reads until all of the expected events came, and then shows that nothing else is on its way
async fn heard(stream: &mut Response, last: &str) -> String {
    let mut text = String::new();
    let all = async {
        while !text.contains(last) {
            let Some(part) = stream.chunk().await.unwrap() else {
                panic!("the stream ended: {text}")
            };
            text.push_str(&String::from_utf8_lossy(&part));
        }
    };
    let done = tokio::time::timeout(Duration::from_secs(30), all).await;
    assert!(done.is_ok(), "no {last} within 30 s: {text}");
    text
}

#[tokio::test]
async fn the_live_stream_tells_each_person_only_what_they_may_read() {
    let s = Server::start().await;
    let ann = s.token("ann", TokenScope::Read, None).await;
    let bob = s.token("bob", TokenScope::McpRead, None).await;
    let web_only = s.token("ann", TokenScope::Read, Some(&[WEB])).await;
    let owner = s.cookie("owner").await;
    let mut streams = Vec::new();
    for (by, visible) in [
        (As::Token(ann.as_str()), vec!["ann-private", "ann-team"]),
        (As::Token(&bob), vec!["ann-team"]),
        (As::Token(&web_only), vec![]),
        (As::Browser(&owner), vec!["ann-private", "ann-team"]),
    ] {
        let mut stream = s.listen(&by).await;
        assert_eq!(stream.headers()["content-type"], "text/event-stream");
        assert_eq!(stream.headers()["x-tapekeep-protocol"], "1");
        heard(&mut stream, ": still here\n\n").await;
        streams.push((stream, visible));
    }
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    for (uid, visibility) in [
        ("ann-private", Visibility::Private),
        ("ann-team", Visibility::Team),
    ] {
        s.upload(&ingest, &failing_session(uid, API, visibility))
            .await;
        let score = json!({ "session_uid": uid, "name": "tone", "value_num": 1.0 });
        s.post(&As::Token(&ingest), "/v1/scores", score).await;
    }
    s.upload(&ingest, &failing_session("the-last", WEB, Visibility::Team))
        .await;
    for (mut stream, visible) in streams {
        let text = heard(&mut stream, "\"session_uid\":\"the-last\"").await;
        for uid in ["ann-private", "ann-team"] {
            let count = |event: &str| {
                text.split("\n\n")
                    .filter(|e| {
                        e.contains(&format!("event: {event}\n"))
                            || e.starts_with(&format!("event:{event}"))
                    })
                    .filter(|e| e.contains(&format!("\"session_uid\":\"{uid}\"")))
                    .count()
            };
            let expected = usize::from(visible.contains(&uid));
            for event in ["trace_ingested", "signal_hit", "score_created"] {
                assert_eq!(count(event), expected, "{event}: {text}");
            }
            assert_eq!(text.contains(uid), expected == 1, "{text}");
        }
    }
    let log = s.archive.store.list_audit(&s.owner, 50).await.unwrap();
    assert_eq!(log.iter().filter(|e| e.action == "stream.open").count(), 1);
}

#[tokio::test]
async fn a_live_event_is_one_named_json_message() {
    let s = Server::start().await;
    let ann = s.token("ann", TokenScope::Read, None).await;
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let mut stream = s.listen(&As::Token(&ann)).await;
    s.upload(&ingest, &failing_session("one", API, Visibility::Team))
        .await;
    let text = heard(&mut stream, "event: signal_hit").await + &heard(&mut stream, "").await;
    let body = |event: &str| -> Value {
        let at = text
            .find(&format!("event: {event}\ndata: "))
            .unwrap_or_else(|| panic!("{text}"));
        let data = text[at..].lines().nth(1).unwrap();
        serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap()
    };
    let trace = body("trace_ingested");
    let shape = "session_uid title harness repo_slug error_count started_at signals";
    assert_eq!(keys(&trace), sorted(shape));
    assert_eq!(
        (&trace["error_count"], &trace["harness"]),
        (&json!(3), &json!("claude-code"))
    );
}

#[tokio::test]
async fn a_server_that_stops_ends_its_live_streams() {
    let s = Server::start().await;
    let ann = s.token("ann", TokenScope::Read, None).await;
    let mut stream = s.listen(&As::Token(&ann)).await;
    heard(&mut stream, ": still here\n\n").await;
    s.archive.store.end_live_events();
    let end = tokio::time::timeout(Duration::from_secs(10), stream.chunk()).await;
    assert_eq!(end.unwrap().unwrap(), None);
    let (status, body) = s.get(&As::Token(&ann), "/v1/stream").await;
    assert_eq!(status, 503, "{body}");
}

async fn mcp(s: &Server, token: &str, tool: &str, arguments: Value) -> (bool, String) {
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": tool, "arguments": arguments } });
    let (status, body) = s.post(&As::Token(token), "/mcp", call).await;
    assert_eq!(status, 200, "{body}");
    let result = &body["result"];
    let text = result["content"][0]["text"].as_str().unwrap().to_string();
    (result["isError"] == true, text)
}

#[tokio::test]
async fn mcp_reads_signals_evals_and_sql_and_changes_nothing() {
    let s = filled().await;
    let ann = s.token("ann", TokenScope::McpRead, None).await;
    let api_only = s.token("ann", TokenScope::McpRead, Some(&[API])).await;
    let ingest = s.token("ann", TokenScope::Ingest, None).await;
    let (_, tools) = s
        .post(
            &As::Token(&ann),
            "/mcp",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await;
    let names = field(&tools["result"]["tools"], "name");
    let expected = "search_traces get_trace top_failures trace_stats export_slice query_sql list_signals list_eval_runs preview_signal propose_signal list_signal_proposals";
    assert_eq!(names, sorted(expected));

    for (token, visible) in [(&ann, 3), (&api_only, 2)] {
        let sql = json!({ "sql": "SELECT trace_uid FROM v_traces ORDER BY trace_uid" });
        let (failed, text) = mcp(&s, token, "query_sql", sql).await;
        assert!(
            !failed && text.starts_with("<<<TAPEKEEP_UNTRUSTED_TRACE_DATA:"),
            "{text}"
        );
        assert!(text.contains(&format!("\"row_count\":{visible}")), "{text}");
        let (failed, text) =
            mcp(&s, token, "list_signals", json!({ "signal": "retry-loop" })).await;
        assert!(
            !failed && text.contains(&format!("\"hits_7d\":{visible}")),
            "{text}"
        );
        for hidden in ["bob-private", "webhook_url\":\"", "cache-thrash"] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
        assert_eq!(text.contains("bob-team"), visible == 3, "{text}");
    }
    let (_, two) = mcp(
        &s,
        &ann,
        "query_sql",
        json!({ "sql": "SELECT * FROM v_spans", "limit": 2 }),
    )
    .await;
    assert!(
        two.contains("\"row_count\":2") && two.contains("\"truncated\":true"),
        "{two}"
    );
    for sql in [
        "SELECT * FROM operators",
        "DROP TABLE sessions",
        "SELECT 1; SELECT 2",
    ] {
        let (failed, text) = mcp(&s, &ann, "query_sql", json!({ "sql": sql })).await;
        assert!(failed && text.contains("E_INVALID_INPUT"), "{sql}: {text}");
    }
    for (tool, arguments) in [
        ("query_sql", json!({})),
        ("list_signals", json!({ "signal": "nothing" })),
        ("list_eval_runs", json!({ "dataset": "nothing" })),
        ("delete_signal", json!({})),
    ] {
        assert!(mcp(&s, &ann, tool, arguments).await.0, "{tool}");
    }

    let by = As::Token(&ingest);
    s.post(&by, "/v1/datasets", json!({ "name": "d" })).await;
    let (_, item) = s
        .post(&by, "/v1/datasets/d/items", json!({ "input_json": 1 }))
        .await;
    let results = json!([{ "item_uid": item["item_uid"], "output_json": 1, "passed": true }]);
    let run = json!({ "dataset": "d", "name": "nightly", "results": results });
    assert_eq!(s.post(&by, "/v1/evals/runs", run).await.0, 201);
    let (failed, text) = mcp(&s, &ann, "list_eval_runs", json!({ "dataset": "d" })).await;
    assert!(
        !failed && text.contains("\"pass_rate\":1.0") && text.contains("nightly"),
        "{text}"
    );
}

#[tokio::test]
async fn an_agent_tries_and_proposes_a_rule_over_mcp() {
    let s = filled().await;
    let ann = s.token("ann", TokenScope::McpRead, None).await;
    let rule = json!({ "kind": "trace_metric", "metric": "error_count", "op": "gte", "value": 3 });
    let (failed, text) = mcp(&s, &ann, "preview_signal", json!({ "rule_json": rule })).await;
    assert!(
        !failed && text.starts_with("<<<TAPEKEEP_UNTRUSTED_TRACE_DATA:"),
        "{text}"
    );
    assert!(
        text.contains("\"matched_count\":3") && text.contains("error_count was 3 (rule: >= 3)"),
        "{text}"
    );
    assert!(!text.contains("bob-private"), "{text}");
    let one = json!({ "rule_json": rule, "limit": 1 });
    let (_, text) = mcp(&s, &ann, "preview_signal", one).await;
    assert!(text.contains("\"sessions_scanned\":1"), "{text}");

    let idea = json!({ "name": "many-errors", "rule_json": rule, "severity": "high",
        "rationale": "Three sessions failed", "sample_session_uids": ["ann-team", "bob-private"] });
    let (failed, text) = mcp(&s, &ann, "propose_signal", idea.clone()).await;
    assert!(!failed, "{text}");
    let made: Value = serde_json::from_str(&text).unwrap();
    let id = made["proposal"]["proposal_id"].as_str().unwrap();
    assert_eq!(
        made["note"],
        format!(
            "Pending owner/admin approval in the Tapekeep Console (Signals) or via tapekeep signals approve {id}."
        )
    );
    assert_eq!(made["proposal"]["proposed_by_source"], "mcp");
    assert_eq!(made["proposal"]["preview_matched_count"], 3);
    assert_eq!(made["proposal"]["sample_session_uids"], json!(["ann-team"]));
    let (_, rules) = s.get(&As::Token(&ann), "/v1/signals").await;
    assert_eq!(rules.as_array().unwrap().len(), 5, "a proposal is no rule");

    let (failed, text) = mcp(&s, &ann, "propose_signal", idea).await;
    assert!(failed && text.contains("E_CONFLICT"), "{text}");
    let (failed, text) = mcp(&s, &ann, "list_signal_proposals", json!({})).await;
    assert!(
        !failed && text.contains(id) && text.starts_with("<<<TAPEKEEP_UNTRUSTED_TRACE_DATA:"),
        "{text}"
    );
    let done = json!({ "status": "approved" });
    let (_, text) = mcp(&s, &ann, "list_signal_proposals", done).await;
    assert!(text.contains("\"proposals\":[]"), "{text}");
    for (tool, arguments) in [
        ("preview_signal", json!({})),
        ("preview_signal", json!({ "rule_json": "retry_loop" })),
        ("propose_signal", json!({ "name": "x", "rule_json": rule })),
        (
            "propose_signal",
            json!({ "name": "x", "rule_json": rule, "rationale": "x", "sample_session_uids": 1 }),
        ),
        ("list_signal_proposals", json!({ "status": "open" })),
    ] {
        let (failed, text) = mcp(&s, &ann, tool, arguments).await;
        assert!(failed && text.contains("E_INVALID_INPUT"), "{tool}: {text}");
    }
}
