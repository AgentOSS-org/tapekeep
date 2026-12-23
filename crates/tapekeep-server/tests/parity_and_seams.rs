mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::Client;
use serde_json::{Value, json};
use tapekeep_auth::{AuthRateLimiter, HashParams, McpSessionSigner, PasswordHasher};
use tapekeep_schema::{E_NOT_FOUND, E_PROTOCOL_MISMATCH, PROTOCOL_HEADER, PROTOCOL_VERSION};
use tapekeep_server::{AppState, build_router, seed_demo_archive};
use tokio::net::TcpListener;

use common::empty_archive;

#[tokio::test]
async fn parity_across_http_mcp_openapi_readyz_metrics_and_protocol_skew() {
    let archive = empty_archive().await;
    let store = Arc::clone(&archive.store);
    let token = seed_demo_archive(&store, "demo", "demo-pass-12345")
        .await
        .unwrap();
    let state = AppState {
        store,
        hasher: PasswordHasher::new(HashParams::fast_for_tests(), 4),
        rate_limiter: AuthRateLimiter::default_production(),
        mcp_signer: McpSessionSigner::random(),
        backend_label: "sqlite-wal".into(),
        binary_sha256: "testsha".into(),
        secure_cookies: false,
        tokens_css: String::new(),
        trusted_proxies: Vec::new(),
        public_url: None,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        axum::serve(
            listener,
            build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let base = format!("http://{addr}");
    let http = Client::new();

    let ready = http.get(format!("{base}/readyz")).send().await.unwrap();
    assert_eq!(ready.status().as_u16(), 200);
    assert_eq!(
        ready
            .headers()
            .get("x-tapekeep-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    let openapi: Value = http
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(openapi["openapi"], "3.1.0");
    assert!(openapi["paths"]["/v1/sessions"].is_object());

    let metrics_txt = http
        .get(format!("{base}/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_txt.contains("tapekeep_sessions_total 3"));
    assert!(metrics_txt.contains("tapekeep_workspace_sessions{workspace_id=\"default\"} 3"));

    let skew = http
        .get(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .header(PROTOCOL_HEADER, "99")
        .send()
        .await
        .unwrap();
    assert_eq!(skew.status().as_u16(), 426);
    let skew_body: Value = skew.json().await.unwrap();
    assert_eq!(skew_body["error"]["code"], E_PROTOCOL_MISMATCH);

    let http_sessions: Vec<Value> = http
        .get(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(http_sessions.len(), 3);

    let missing = http
        .get(format!("{base}/v1/sessions/does-not-exist"))
        .bearer_auth(&token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 404);
    let missing_body: Value = missing.json().await.unwrap();
    assert_eq!(missing_body["error"]["code"], E_NOT_FOUND);
    assert!(
        !missing_body["error"]["hint"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );

    let mcp_init = http
        .post(format!("{base}/mcp"))
        .bearer_auth(&token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
        .send()
        .await
        .unwrap();
    let mcp_sid = mcp_init
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let mcp_stats: Value = http
        .post(format!("{base}/mcp"))
        .bearer_auth(&token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .header("Mcp-Session-Id", &mcp_sid)
        .json(&json!({
            "jsonrpc":"2.0",
            "id":2,
            "method":"tools/call",
            "params":{"name":"trace_stats","arguments":{}}
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stats_text = mcp_stats["result"]["content"][0]["text"].as_str().unwrap();
    assert!(stats_text.contains("\"session_count\": 3"), "{stats_text}");

    let mcp_missing: Value = http
        .post(format!("{base}/mcp"))
        .bearer_auth(&token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .header("Mcp-Session-Id", &mcp_sid)
        .json(&json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"tools/call",
            "params":{"name":"get_trace","arguments":{"session_uid":"does-not-exist"}}
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mcp_missing["result"]["isError"], Value::Bool(true));
    assert!(
        mcp_missing["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(E_NOT_FOUND)
    );

    srv.abort();
}
