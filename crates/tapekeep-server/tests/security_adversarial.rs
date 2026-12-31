mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use reqwest::Client;
use serde_json::{Value, json};
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, TokenScope,
    mint_scoped_token,
};
use tapekeep_mcp::{send_feedback_tool_definition, tool_definitions};
use tapekeep_server::{AppState, build_router, extract_client_ip, seed_demo_archive};
use tapekeep_store::{CallerContext, NewTokenParams};
use tokio::net::TcpListener;

use common::empty_archive;

#[test]
fn trusted_proxies_blocks_spoofed_xff_and_honors_trusted_cidr() {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.99"));
    let untrusted_peer = Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)));
    let trusted_peer = Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 4)));

    assert_eq!(
        extract_client_ip(&headers, untrusted_peer, &[]),
        "198.51.100.7"
    );
    assert_eq!(
        extract_client_ip(&headers, untrusted_peer, &["192.0.2.0/24".into()]),
        "198.51.100.7"
    );
    assert_eq!(
        extract_client_ip(&headers, trusted_peer, &["192.0.2.0/24".into()]),
        "203.0.113.99"
    );
    assert_eq!(
        extract_client_ip(&headers, trusted_peer, &["192.0.2.4".into()]),
        "203.0.113.99"
    );
}

#[test]
fn forged_forwarded_addresses_are_ignored_behind_a_trusted_proxy() {
    let trust: Vec<String> = vec!["127.0.0.1".into(), "192.0.2.0/24".into(), "::1".into()];
    let local = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let seen = |lines: &[&'static str], peer: Option<IpAddr>| {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append("x-forwarded-for", HeaderValue::from_static(line));
        }
        extract_client_ip(&headers, peer, &trust)
    };
    for (lines, client) in [
        (vec!["127.0.0.1, 203.0.113.9"], "203.0.113.9"),
        (vec!["127.0.0.1", "203.0.113.9"], "203.0.113.9"),
        (vec!["198.51.100.1, 203.0.113.9, 192.0.2.8"], "203.0.113.9"),
        (vec!["127.0.0.1, 203.0.113.9:51544"], "203.0.113.9"),
        (vec!["::1, [2001:db8::7]:443"], "2001:db8::7"),
        (vec!["127.0.0.1, [2001:db8::7]"], "2001:db8::7"),
        (vec!["127.0.0.1, ::ffff:203.0.113.9"], "203.0.113.9"),
        (vec!["203.0.113.9, unknown"], "127.0.0.1"),
        (vec!["203.0.113.9,"], "127.0.0.1"),
        (vec![], "127.0.0.1"),
    ] {
        assert_eq!(seen(&lines, local), client, "{lines:?}");
    }
    let mapped = "::ffff:127.0.0.1".parse().ok();
    assert_eq!(seen(&["203.0.113.9"], mapped), "203.0.113.9");
    assert_eq!(seen(&["127.0.0.1"], None), "unknown");
}

#[tokio::test]
async fn metrics_are_open_only_to_local_requests_on_a_server_without_a_proxy() {
    let archive = empty_archive().await;
    let store = Arc::clone(&archive.store);
    seed_demo_archive(&store, "boss", "strong-pass-12345")
        .await
        .unwrap();
    let boss = store.list_operators(None).await.unwrap().remove(0);
    let team = store.list_teams().await.unwrap().remove(0);
    let mut tokens = Vec::new();
    for scope in [TokenScope::Admin, TokenScope::Read] {
        let minted = mint_scoped_token(scope);
        store
            .insert_token(
                NewTokenParams {
                    token_id: &minted.token_id,
                    token_hash: &minted.token_hash,
                    token_prefix: &minted.prefix,
                    owner_operator_id: &boss.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "boss",
                    scope,
                    allowed_repos: None,
                    expires_at: None,
                },
                &CallerContext {
                    workspace_id: "default".into(),
                    actor_type: "system".into(),
                    actor_id: "test".into(),
                    actor_handle: "test".into(),
                    role: OperatorRole::Owner,
                    team_ids: vec![],
                    token_id: None,
                    token_scope: None,
                    allowed_repos: None,
                },
            )
            .await
            .unwrap();
        tokens.push(minted.plaintext);
    }

    let proxy = || vec!["127.0.0.1".to_string()];
    let url = || Some("https://tapekeep.example.com".to_string());
    for (secure_cookies, trusted_proxies, public_url, local) in [
        (false, vec![], None, 200),
        (true, vec![], None, 401),
        (false, proxy(), None, 401),
        (false, vec![], url(), 401),
        (true, proxy(), url(), 401),
    ] {
        let state = AppState {
            store: Arc::clone(&store),
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::new(Duration::from_secs(60), 3, Duration::from_secs(30)),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "sqlite-wal".into(),
            binary_sha256: "sec-sha".into(),
            secure_cookies,
            tokens_css: String::new(),
            trusted_proxies,
            public_url,
            mcp_oauth: Default::default(),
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
        let ask = async |headers: &[(&str, &str)]| {
            let mut req = Client::new().get(format!("http://{addr}/metrics"));
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let res = req.send().await.unwrap();
            let status = res.status().as_u16();
            let shows_totals = res
                .text()
                .await
                .unwrap()
                .contains("tapekeep_sessions_total");
            assert_eq!(shows_totals, status == 200, "{headers:?}");
            status
        };

        assert_eq!(ask(&[]).await, local);
        assert_eq!(ask(&[("host", "localhost:7620")]).await, local);
        assert_eq!(ask(&[("host", "[::1]:7620")]).await, local);
        for header in [
            ("x-forwarded-for", "203.0.113.9"),
            ("x-forwarded-for", "127.0.0.1"),
            ("x-forwarded-for", "127.0.0.1, 203.0.113.9"),
            ("x-forwarded-for", ""),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "127.0.0.1"),
            ("x-real-ip", "127.0.0.1"),
            ("forwarded", "for=127.0.0.1"),
            ("via", "1.1 proxy"),
            ("cf-connecting-ip", "127.0.0.1"),
            ("host", "tapekeep.example.com"),
            ("host", "localhost.example.com"),
        ] {
            assert_eq!(ask(&[header]).await, 401, "{header:?}");
        }
        let far = ("x-forwarded-for", "203.0.113.9");
        let bearer = |t: &str| format!("Bearer {t}");
        assert_eq!(
            ask(&[far, ("authorization", &bearer(&tokens[0]))]).await,
            200
        );
        assert_eq!(
            ask(&[far, ("authorization", &bearer(&tokens[1]))]).await,
            403
        );
        srv.abort();
    }
}

#[test]
fn mcp_tools_expose_required_annotations() {
    let tools = tool_definitions();
    let arr = tools.as_array().unwrap();
    assert!(arr.len() >= 5);
    for tool in arr {
        let ann = tool.get("annotations").expect("tool annotations missing");
        // why: it stores a proposal for a manager to review, and nothing else that MCP offers stores anything
        let only_reads = tool["name"] != "propose_signal";
        assert_eq!(
            ann.get("readOnlyHint").and_then(Value::as_bool),
            Some(only_reads),
            "{}",
            tool["name"]
        );
        assert_eq!(
            ann.get("destructiveHint").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            ann.get("idempotentHint").and_then(Value::as_bool),
            Some(only_reads)
        );
    }
    let fb = send_feedback_tool_definition();
    let fb_ann = fb.get("annotations").expect("feedback annotations missing");
    assert_eq!(
        fb_ann.get("readOnlyHint").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        fb_ann.get("destructiveHint").and_then(Value::as_bool),
        Some(false)
    );
}

#[tokio::test]
async fn daemon_enforces_security_headers_public_url_and_unauthenticated_denial() {
    let archive = empty_archive().await;
    let store = Arc::clone(&archive.store);
    let _token = seed_demo_archive(&store, "secadmin", "strong-pass-12345")
        .await
        .unwrap();
    let state = AppState {
        store,
        hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
        rate_limiter: AuthRateLimiter::new(Duration::from_secs(60), 3, Duration::from_secs(30)),
        mcp_signer: McpSessionSigner::random(),
        backend_label: "sqlite-wal".into(),
        binary_sha256: "sec-sha".into(),
        secure_cookies: true,
        tokens_css: String::new(),
        trusted_proxies: vec!["192.0.2.0/24".into()],
        public_url: Some("https://traces.tapekeep.dev".into()),
        mcp_oauth: Default::default(),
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
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let login = http.get(format!("{base}/login")).send().await.unwrap();
    assert_eq!(login.status().as_u16(), 200);
    assert_eq!(
        login
            .headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert_eq!(
        login
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let csp = login
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("script-src 'self'") && !csp.contains("unsafe-inline"));

    let theme_js = http
        .get(format!("{base}/assets/theme-init.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(theme_js.status().as_u16(), 200);
    assert!(theme_js.text().await.unwrap().contains("data-theme"));

    let openapi: Value = http
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        openapi["servers"][0]["url"].as_str(),
        Some("https://traces.tapekeep.dev")
    );

    let unauth_sessions = http
        .get(format!("{base}/v1/sessions"))
        .header("x-forwarded-for", "127.0.0.1")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_sessions.status().as_u16(), 401);

    let unauth_mcp = http
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_mcp.status().as_u16(), 401);

    srv.abort();
}
