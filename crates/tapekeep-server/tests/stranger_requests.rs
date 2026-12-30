//! Requests from strangers and from other websites, against a running server.

#![allow(clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use common::{TestArchive, empty_archive};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use tapekeep_auth::{AuthRateLimiter, HashParams, McpSessionSigner, PasswordHasher};
use tapekeep_schema::zstd_compress;
use tapekeep_server::{AppState, build_router, seed_demo_archive};
use tokio::net::TcpListener;

const PASSWORD: &str = "made-up-password-42";
const PUBLIC: &str = "https://tapekeep.example.com";

struct Server {
    url: String,
    admin: String,
    http: Client,
    _archive: TestArchive,
}

impl Server {
    async fn start() -> Self {
        let archive = empty_archive().await;
        let admin = seed_demo_archive(&archive.store, "zoe", PASSWORD)
            .await
            .unwrap();
        let state = AppState {
            store: Arc::clone(&archive.store),
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::default_production(),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "test".into(),
            binary_sha256: String::new(),
            secure_cookies: false,
            tokens_css: String::new(),
            trusted_proxies: vec!["127.0.0.1".into()],
            public_url: Some(PUBLIC.into()),
            mcp_oauth: Default::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            url,
            admin,
            http,
            _archive: archive,
        }
    }

    async fn upload(&self, address: &str, token: &str, key: &[u8], body: Vec<u8>) -> u16 {
        self.http
            .post(format!("{}/v1/ingest/batches", self.url))
            .bearer_auth(token)
            .header("x-forwarded-for", address)
            .header("idempotency-key", key)
            .header("content-encoding", "zstd")
            .body(body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn refused_uploads(&self) -> Vec<Value> {
        let overview: Value = self
            .http
            .get(format!("{}/v1/admin/overview", self.url))
            .bearer_auth(&self.admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let audits = overview["audits"].as_array().unwrap().iter();
        audits
            .filter(|a| a["action"] == "ingest.batch" && a["outcome"] != "allow")
            .cloned()
            .collect()
    }

    async fn mint(&self) -> (String, String) {
        let made: Value = self
            .http
            .post(format!("{}/v1/admin/tokens", self.url))
            .bearer_auth(&self.admin)
            .json(&json!({"actor_handle": "zoe", "scope": "ingest"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let text = |name: &str| made[name].as_str().unwrap().to_string();
        (text("token_id"), text("plaintext"))
    }

    async fn sign_in(&self, headers: &[(&str, &str)]) -> Response {
        let body = format!("handle=zoe&password={PASSWORD}");
        let form = ("content-type", "application/x-www-form-urlencoded");
        self.post("/login", &[&[form], headers].concat(), body)
            .await
    }

    async fn post(&self, path: &str, headers: &[(&str, &str)], body: String) -> Response {
        let mut request = self.http.post(format!("{}{path}", self.url)).body(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }
}

#[tokio::test]
async fn a_made_up_token_is_refused_unread_and_logged_once() {
    let server = Server::start().await;
    let key = vec![b'K'; 100_000];
    let bomb = zstd_compress(&vec![b' '; 40 << 20], 3).unwrap();
    assert_eq!(
        server
            .upload("192.0.2.1", &server.admin, b"k", bomb.clone())
            .await,
        413
    );
    for body in [bomb, b"not zstd".to_vec()].iter().cycle().take(30) {
        let status = server
            .upload("192.0.2.1", "made-up", &key, body.clone())
            .await;
        assert_eq!(status, 401);
    }
    let logged = server.refused_uploads().await;
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0]["outcome"], "deny_auth");
    assert_eq!(logged[0]["target_id"], Value::Null);
    let detail = logged[0]["detail_json"].as_str().unwrap();
    let detail: Value = serde_json::from_str(detail).unwrap();
    assert_eq!(
        detail,
        json!({"reason": "unknown_token", "address": "192.0.2.1"})
    );
}

#[tokio::test]
async fn a_revoked_token_is_logged_with_its_person_and_a_large_upload_gets_the_answer() {
    let server = Server::start().await;
    let (id, token) = server.mint().await;
    let bearer = format!("Bearer {}", server.admin);
    let path = format!("/v1/admin/tokens/{id}/revoke");
    let revoked = server
        .post(&path, &[("authorization", &bearer)], String::new())
        .await;
    assert_eq!(revoked.status().as_u16(), 200);
    for _ in 0..3 {
        let large = vec![b'x'; 1_900_000];
        assert_eq!(server.upload("192.0.2.2", &token, b"k", large).await, 401);
    }
    let logged = server.refused_uploads().await;
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0]["outcome"], "deny_revoked");
    assert_eq!(logged[0]["actor_id"], id.as_str());
    assert_eq!(logged[0]["actor_handle"], "zoe");
}

#[tokio::test]
async fn an_idempotency_key_is_short_and_printable() {
    let server = Server::start().await;
    let body = zstd_compress(b"{}", 3).unwrap();
    let longest = vec![b'k'; 200];
    let too_long = vec![b'k'; 201];
    let table: [(&[u8], u16); 6] = [
        (&longest, 422),
        (b"two words", 422),
        (b"", 422),
        (&too_long, 400),
        (b"a\tb", 400),
        ("caf\u{e9}".as_bytes(), 400),
    ];
    for (key, status) in table {
        let got = server
            .upload("192.0.2.3", &server.admin, key, body.clone())
            .await;
        assert_eq!(got, status, "{}", String::from_utf8_lossy(key));
    }
}

#[tokio::test]
async fn another_website_cannot_act_for_someone_who_is_signed_in() {
    let server = Server::start().await;
    let own = server.url.clone();
    let foreign: &[&[(&str, &str)]] = &[
        &[("origin", "https://evil.example")],
        &[("origin", "http://localhost:3000")],
        &[("origin", "http://127.0.0.1:3000")],
        &[("origin", "http://127.0.0.1")],
        &[("origin", "http://tapekeep.example.com")],
        &[("origin", "null")],
        &[("origin", "")],
        &[("sec-fetch-site", "cross-site")],
        &[("sec-fetch-site", "same-site")],
        &[("sec-fetch-site", "cross-site"), ("origin", &own)],
    ];
    let same: &[&[(&str, &str)]] = &[
        &[],
        &[("origin", &own)],
        &[("origin", PUBLIC)],
        &[("origin", "https://TAPEKEEP.example.com:443")],
        &[("sec-fetch-site", "same-origin"), ("origin", &own)],
        &[("sec-fetch-site", "none")],
    ];
    for headers in foreign {
        let answer = server.sign_in(headers).await;
        assert_eq!(answer.status().as_u16(), 403, "{headers:?}");
        assert!(!answer.headers().contains_key("set-cookie"), "{headers:?}");
    }
    let mut cookie = String::new();
    for headers in same {
        let answer = server.sign_in(headers).await;
        assert_eq!(answer.status().as_u16(), 303, "{headers:?}");
        let set = answer.headers()["set-cookie"].to_str().unwrap();
        cookie = set.split(';').next().unwrap().to_string();
    }

    let mint = r#"{"actor_handle":"zoe","scope":"ingest"}"#;
    let json = ("content-type", "application/json");
    let signed_in = [json, ("cookie", &cookie)];
    let (id, _) = server.mint().await;
    let revoke = format!("/v1/admin/tokens/{id}/revoke");
    for headers in foreign {
        for bearer in [&[][..], &[("authorization", "Bearer made-up")]] {
            let headers = [&signed_in, bearer, headers].concat();
            for path in ["/v1/admin/tokens", &revoke, "/logout"] {
                let answer = server.post(path, &headers, mint.into()).await;
                assert_eq!(answer.status().as_u16(), 403, "{path} {headers:?}");
                assert!(!answer.headers().contains_key("set-cookie"), "{path}");
            }
        }
        let bearer = format!("Bearer {}", server.admin);
        let headers = [&[json, ("authorization", &bearer)], *headers].concat();
        let answer = server.post("/v1/admin/tokens", &headers, mint.into()).await;
        assert_eq!(answer.status().as_u16(), 201, "{headers:?}");
    }
    for headers in same {
        let headers = [&signed_in, *headers].concat();
        let answer = server.post("/v1/admin/tokens", &headers, mint.into()).await;
        assert_eq!(answer.status().as_u16(), 201, "{headers:?}");
    }
    let revoked = server.post(&revoke, &signed_in, String::new()).await;
    assert_eq!(revoked.status().as_u16(), 200);
    let own_page = [&signed_in[..], &[("origin", own.as_str())]].concat();
    let left = server.post("/logout", &own_page, String::new()).await;
    assert_eq!(left.status().as_u16(), 303);
}
