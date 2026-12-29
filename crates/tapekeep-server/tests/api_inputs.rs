#![allow(clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use tapekeep_auth::{AuthRateLimiter, HashParams, McpSessionSigner, PasswordHasher};
use tapekeep_server::{
    AppState, build_router, check_trusted_proxies, extract_client_ip, is_https, seed_demo_archive,
};
use tokio::net::TcpListener;

use common::{TestArchive, empty_archive};

struct Server {
    url: String,
    token: String,
    http: Client,
    _archive: TestArchive,
}

impl Server {
    async fn start() -> Self {
        let archive = empty_archive().await;
        let store = Arc::clone(&archive.store);
        let token = seed_demo_archive(&store, "demo", "demo-pass-12345")
            .await
            .unwrap();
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
            token,
            http: Client::new(),
            _archive: archive,
        }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        ask(self
            .http
            .get(format!("{}{path}", self.url))
            .bearer_auth(&self.token))
        .await
    }

    async fn mcp(&self, body: Value) -> (u16, Value) {
        let ask_mcp = self.http.post(format!("{}/mcp", self.url)).json(&body);
        ask(ask_mcp.bearer_auth(&self.token)).await
    }
}

async fn ask(request: RequestBuilder) -> (u16, Value) {
    let answer = request.send().await.unwrap();
    let status = answer.status().as_u16();
    let text = answer.text().await.unwrap();
    let body = match text.is_empty() {
        true => Value::Null,
        false => serde_json::from_str(&text).unwrap_or(Value::String(text)),
    };
    (status, body)
}

#[tokio::test]
async fn a_number_or_flag_that_cannot_be_read_is_refused() {
    let s = Server::start().await;
    for path in ["/v1/sessions?", "/v1/export?format=jsonl&"] {
        for bad in [
            "limit=abc",
            "limit=-1",
            "limit=0",
            "limit=99999999999",
            "limit=1.5",
            "offset=-1",
            "offset=x",
            "has_error=maybe",
        ] {
            let (status, body) = s.get(&format!("{path}{bad}")).await;
            assert_eq!(status, 400, "{path}{bad}: {body}");
            assert_eq!(body["error"]["code"], "E_INVALID_INPUT", "{path}{bad}");
            let name = bad.split('=').next().unwrap();
            let said = body["error"]["message"].as_str().unwrap();
            assert!(said.contains(name), "{path}{bad}: {said}");
        }
        for good in [
            "limit=2",
            "limit=&offset=&has_error=",
            "offset=0",
            "has_error=off",
        ] {
            let (status, _) = s.get(&format!("{path}{good}")).await;
            assert_eq!(status, 200, "{path}{good}");
        }
    }
    assert_eq!(s.get("/v1/sessions?limit=5000").await.0, 200);
    let (status, body) = s.get("/v1/sessions?limit=5001").await;
    assert_eq!(status, 400, "not cut short in silence");
    assert!(body.to_string().contains("from 1 to 5000"), "{body}");
    for path in ["/v1/sessions/x?limit=abc", "/v1/failures?limit=abc"] {
        assert_eq!(s.get(path).await.0, 400, "{path}");
    }
    let (_, all) = s.get("/v1/sessions").await;
    let mut parts = 0;
    for flag in ["true", "false"] {
        let (_, part) = s.get(&format!("/v1/sessions?has_error={flag}")).await;
        for session in part.as_array().unwrap() {
            let failed = session["error_count"].as_i64().unwrap() > 0;
            assert_eq!(failed.to_string(), flag, "{session}");
        }
        parts += part.as_array().unwrap().len();
    }
    assert_eq!(parts, all.as_array().unwrap().len());
}

#[tokio::test]
async fn every_refusal_has_the_same_shape() {
    let s = Server::start().await;
    let to = |path: &str| format!("{}{path}", s.url);
    let form = "application/x-www-form-urlencoded";
    for (request, expected) in [
        (s.http.get(to("/nope")), 404),
        (s.http.post(to("/v1/nope")), 404),
        (s.http.delete(to("/v1/sessions")), 405),
        (s.http.get(to("/mcp")), 405),
        (
            s.http.get(to("/v1/sessions/%ff")).bearer_auth(&s.token),
            400,
        ),
        (
            s.http
                .post(to("/login"))
                .header("content-type", form)
                .body("handle=x"),
            422,
        ),
        (s.http.post(to("/login")).json(&json!({"handle": "x"})), 415),
    ] {
        let (status, body) = ask(request).await;
        assert_eq!(status, expected, "{body}");
        for part in ["code", "message", "hint"] {
            assert!(!body["error"][part].as_str().unwrap().is_empty(), "{body}");
        }
    }
    let wrong = s.http.delete(to("/v1/sessions")).send().await.unwrap();
    let allowed = wrong.headers()["allow"].to_str().unwrap();
    assert!(allowed.contains("GET"), "{allowed}");
    for page in ["/login", "/sessions"] {
        let page = s.http.get(to(page)).send().await.unwrap();
        assert_eq!(page.status(), 200);
        assert!(page.text().await.unwrap().contains("<html"));
    }
}

#[tokio::test]
async fn the_word_bearer_may_have_any_case() {
    let s = Server::start().await;
    for (scheme, expected) in [
        ("Bearer", 200),
        ("bearer", 200),
        ("BEARER ", 200),
        ("Basic", 401),
    ] {
        let me = s.http.get(format!("{}/v1/me", s.url));
        let me = me.header("authorization", format!("{scheme} {}", s.token));
        assert_eq!(ask(me).await.0, expected, "{scheme}");
    }
}

#[tokio::test]
async fn mcp_takes_batches_and_answers_no_notification() {
    let s = Server::start().await;
    let ping = |id: Value| json!({"jsonrpc": "2.0", "id": id, "method": "ping"});
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let ids = |answers: &Value| -> Vec<Value> {
        answers
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].clone())
            .collect()
    };

    let (status, one) = s.mcp(ping(json!("a"))).await;
    assert_eq!((status, &one["id"]), (200, &json!("a")));
    let (status, answers) = s.mcp(json!([ping(json!(1)), note, ping(json!("b"))])).await;
    assert_eq!((status, ids(&answers)), (200, vec![json!(1), json!("b")]));

    let an_answer = json!({"jsonrpc": "2.0", "id": 4, "result": {}});
    for silent in [note.clone(), json!([note, note]), an_answer] {
        assert_eq!(s.mcp(silent).await, (202, Value::Null));
    }

    for bad in [
        json!({"id": 1, "method": "ping"}),
        json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1}),
        json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        json!([]),
        json!("ping"),
        Value::Array(vec![ping(json!(1)); 51]),
    ] {
        let (status, body) = s.mcp(bad.clone()).await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (400, &json!(-32600)),
            "{bad}"
        );
        assert_eq!(body["jsonrpc"], "2.0");
    }
    let start = json!({"jsonrpc": "2.0", "id": 2, "method": "initialize"});
    let (status, mixed) = s.mcp(json!([ping(json!(1)), 7, start])).await;
    assert_eq!(status, 200);
    assert_eq!(ids(&mixed), [json!(1), Value::Null, json!(2)]);
    assert_eq!(mixed[1]["error"]["code"], -32600);
    assert_eq!(mixed[2]["error"]["code"], -32600);

    let call =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "nope"}});
    let (_, unknown) = s.mcp(call).await;
    let said = unknown["result"]["content"][0]["text"].as_str().unwrap();
    assert!(said.contains("E_INVALID_INPUT"), "{said}");
}

#[tokio::test]
async fn an_idempotency_key_used_for_other_content_is_a_conflict() {
    let s = Server::start().await;
    let batch = |title: &str| {
        json!({
            "schema_version": 1, "client_id": "cli_test", "host_label": "laptop",
            "redaction_proof": {"checked": true, "redactor_version": "test", "ruleset_sha256": "a".repeat(64), "counts": {}},
            "sessions": [{
                "session_uid": format!("ses_{title}"), "harness": "codex", "external_session_id": title,
                "title": title, "started_at": "2026-12-20T10:00:00Z",
            }],
            "events": [],
        })
    };
    let send = async |title: &str| {
        let request = s.http.post(format!("{}/v1/ingest/batches", s.url));
        let request = request
            .header("Idempotency-Key", "same")
            .json(&batch(title));
        ask(request.bearer_auth(&s.token)).await
    };
    let (status, first) = send("one").await;
    assert_eq!(
        (status, &first["batch_replayed"]),
        (200, &json!(false)),
        "{first}"
    );
    let (status, again) = send("one").await;
    assert_eq!((status, &again["batch_replayed"]), (200, &json!(true)));
    let (status, other) = send("two").await;
    assert_eq!(
        (status, &other["error"]["code"]),
        (409, &json!("E_CONFLICT"))
    );
}

#[test]
fn only_addresses_and_ranges_count_as_proxies() {
    let list = |entries: &str| entries.split(',').map(str::to_string).collect::<Vec<_>>();
    for good in [
        "127.0.0.1,::1",
        "10.0.0.0/8, 192.0.2.7",
        "0.0.0.0/0",
        "fd00::/8",
        "::/0",
    ] {
        assert_eq!(check_trusted_proxies(&list(good)), Ok(()), "{good}");
    }
    for bad in [
        "localhost",
        "10.0.0.0/99",
        "::1/129",
        "10.0.0.0/",
        "10.0.0.1,nonsense",
        "",
    ] {
        let said = check_trusted_proxies(&list(bad)).unwrap_err();
        assert!(said.contains(bad.split(',').next_back().unwrap()), "{said}");
    }
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
    for (peer, proxies, seen) in [
        ("10.1.2.3", "10.0.0.0/8", "203.0.113.9"),
        ("11.1.2.3", "10.0.0.0/8", "11.1.2.3"),
        ("11.1.2.3", "0.0.0.0/0", "203.0.113.9"),
        ("10.1.2.3", "::ffff:10.1.2.3", "203.0.113.9"),
        ("fd00::1", "fd00::/8", "203.0.113.9"),
    ] {
        let ip = extract_client_ip(&headers, Some(peer.parse().unwrap()), &list(proxies));
        assert_eq!(ip, seen, "{peer} {proxies}");
    }
}

#[test]
fn https_is_known_in_any_case() {
    assert!(is_https("https://x.example") && is_https(" HTTPS://x.example"));
    assert!(
        !is_https("http://x.example") && !is_https("https") && !is_https("é".repeat(9).as_str())
    );
}
