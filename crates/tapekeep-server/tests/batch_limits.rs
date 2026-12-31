mod common;

#[cfg(test)]
mod batch_limits {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use chrono::Utc;
    use reqwest::Client;
    use tapekeep_auth::{
        AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, TokenScope,
        hash_password_sync, mint_scoped_token,
    };
    use tapekeep_schema::{
        BatchEnvelope, EventKind, EventRecord, RedactionProof, Visibility, WIRE_SCHEMA_VERSION,
        zstd_compress,
    };
    use tapekeep_server::{AppState, build_router, tokens_css::render_tokens_css};
    use tapekeep_store::{CallerContext, NewTokenParams};
    use tokio::net::TcpListener;

    use crate::common::{TestArchive, empty_archive};

    const MIB: usize = 1024 * 1024;

    struct Server {
        url: String,
        token: String,
        _archive: TestArchive,
    }

    async fn start() -> Server {
        let archive = empty_archive().await;
        let store = &archive.store;
        let team = store
            .ensure_team("engineering", "Engineering", Visibility::Team)
            .await
            .unwrap();
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("kwalsh", &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let ctx = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: "kwalsh".into(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let token = mint_scoped_token(TokenScope::Ingest);
        store
            .insert_token(
                NewTokenParams {
                    token_id: &token.token_id,
                    token_hash: &token.token_hash,
                    token_prefix: &token.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: "kwalsh",
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &ctx,
            )
            .await
            .unwrap();
        let state = AppState {
            store: std::sync::Arc::clone(store),
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::new(
                Duration::from_secs(60),
                20,
                Duration::from_secs(10),
            ),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "sqlite-wal".into(),
            binary_sha256: "test-sha256".into(),
            secure_cookies: false,
            tokens_css: render_tokens_css(),
            trusted_proxies: Vec::new(),
            public_url: None,
            mcp_oauth: Default::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });
        Server {
            url,
            token: token.plaintext,
            _archive: archive,
        }
    }

    fn batch(events: usize, text: &str) -> Vec<u8> {
        let batch = BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_test".into(),
            host_label: "laptop".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "0.1.0".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions: vec![],
            events: (0..events)
                .map(|n| EventRecord {
                    event_uid: format!("evt_{n}"),
                    session_uid: "ses_1".into(),
                    seq_num: 1,
                    parent_event_uid: None,
                    event_kind: EventKind::UserMsg,
                    role: None,
                    model: None,
                    occurred_at: Utc::now(),
                    text_body: text.into(),
                    tool_call: None,
                    usage: None,
                    files_touched: vec![],
                    redaction_count: 0,
                    raw_verbatim_json: "{}".into(),
                    duration_ms: None,
                    ttft_ms: None,
                    cost_usd: None,
                    cost_estimated: None,
                    span_kind: None,
                })
                .collect(),
        };
        serde_json::to_vec(&batch).unwrap()
    }

    async fn post(server: &Server, token: &str, body: Vec<u8>, zstd: bool) -> u16 {
        let mut req = Client::new()
            .post(format!("{}/v1/ingest/batches", server.url))
            .bearer_auth(token)
            .header("Idempotency-Key", format!("bat_{}", body.len()));
        if zstd {
            req = req.header("Content-Encoding", "zstd");
        }
        req.body(body).send().await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn the_largest_upload_the_client_makes_is_accepted() {
        let server = start().await;
        let plain = batch(3, &"y".repeat(5 * MIB));
        assert!(plain.len() > 15 * MIB);
        let packed = zstd_compress(&plain, 3).unwrap();
        assert!(plain.len() / packed.len() > 200);
        assert_eq!(post(&server, &server.token, packed, true).await, 200);
        let plain = batch(1, &"z".repeat(4 * MIB));
        assert_eq!(post(&server, &server.token, plain, false).await, 200);
    }

    #[tokio::test]
    async fn a_bomb_is_refused_as_too_large() {
        let server = start().await;
        let packed = zstd_compress(&batch(1, &"y".repeat(40 * MIB)), 3).unwrap();
        assert!(packed.len() < MIB);
        assert_eq!(post(&server, &server.token, packed, true).await, 413);
    }

    #[tokio::test]
    async fn a_stranger_cannot_make_the_server_hold_a_large_body() {
        let server = start().await;
        let small = batch(1, "hello");
        assert_eq!(post(&server, "tk_ing_wrong", small, false).await, 401);
        let mut large = std::net::TcpStream::connect(&server.url["http://".len()..]).unwrap();
        let sent = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            write!(
                large,
                "POST /v1/ingest/batches HTTP/1.1\r\nhost: x\r\nauthorization: Bearer tk_ing_wrong\r\nidempotency-key: k\r\ncontent-length: {}\r\n\r\n",
                15 * MIB
            )
            .unwrap();
            large.write_all(&vec![b'x'; 2 * MIB + 1]).unwrap();
            large
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut status = [0u8; 12];
            large.read_exact(&mut status).unwrap();
            String::from_utf8_lossy(&status).into_owned()
        });
        assert_eq!(sent.await.unwrap(), "HTTP/1.1 401");
    }
}
