//! Many sign-in tries at once, and usernames nobody can have, against a running server.

#![allow(clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{Database, empty_archive};
use reqwest::Client;
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, hash_password_sync,
};
use tapekeep_schema::{DEFAULT_WORKSPACE_ID, Visibility};
use tapekeep_server::{AppState, build_router};
use tapekeep_store::{ArchiveStore, CallerContext};
use tokio::net::TcpListener;

const PASSWORD: &str = "made-up-password-42";

struct Server {
    store: Arc<dyn ArchiveStore>,
    owner: CallerContext,
    url: String,
    http: Client,
}

impl Server {
    async fn start(store: Arc<dyn ArchiveStore>) -> Self {
        let team = store
            .ensure_team("core", "Core", Visibility::Team)
            .await
            .unwrap();
        let phc = hash_password_sync(PASSWORD.into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator("zoe", &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let state = AppState {
            store: Arc::clone(&store),
            hasher: PasswordHasher::new(HashParams::fast_for_tests(), 2),
            rate_limiter: AuthRateLimiter::default_production(),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "test".into(),
            binary_sha256: String::new(),
            secure_cookies: false,
            tokens_css: String::new(),
            trusted_proxies: vec!["127.0.0.1".into()],
            public_url: None,
            mcp_oauth: Default::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/login", listener.local_addr().unwrap());
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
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
        Self {
            store,
            owner,
            url,
            http,
        }
    }

    async fn sign_in(&self, address: &str, handle: &str, password: &str) -> u16 {
        self.http
            .post(&self.url)
            .header("x-forwarded-for", address)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("handle={handle}&password={password}"))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn audit(&self, outcome: &str) -> Vec<String> {
        let log = self.store.list_audit(&self.owner, 500).await.unwrap();
        log.into_iter()
            .filter(|line| line.action == "auth.login" && line.outcome == outcome)
            .map(|line| line.actor_handle)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tries_at_the_same_moment_do_not_get_past_the_lock_of_an_account() {
    let archive = empty_archive().await;
    let server = Server::start(Arc::clone(&archive.store)).await;
    let tries = (1..=50).map(|n| {
        let server = &server;
        async move {
            let address = format!("192.0.2.{n}");
            server.sign_in(&address, "zoe", "wrong-password").await
        }
    });
    let answers = futures_util::future::join_all(tries).await;
    let count = |status| answers.iter().filter(|&&a| a == status).count();
    assert_eq!((count(401), count(429)), (5, 45));
    assert_eq!(server.sign_in("198.51.100.7", "zoe", PASSWORD).await, 429);

    assert_eq!(server.audit("deny_auth").await, ["zoe"; 5]);
    assert_eq!(server.audit("deny_rate_limit").await, ["zoe"]);
}

#[tokio::test]
async fn the_right_password_clears_earlier_wrong_ones() {
    let archive = empty_archive().await;
    let server = Server::start(Arc::clone(&archive.store)).await;
    for round in 1..=3 {
        let address = format!("192.0.2.{round}");
        for _ in 0..4 {
            assert_eq!(server.sign_in(&address, "zoe", "wrong-password").await, 401);
        }
        assert_eq!(server.sign_in(&address, "zoe", PASSWORD).await, 303);
    }
}

#[tokio::test]
async fn a_username_nobody_can_have_is_refused_and_not_written_down() {
    let archive = empty_archive().await;
    let server = Server::start(Arc::clone(&archive.store)).await;
    let long = "a".repeat(1_900_000);
    let names = [long.as_str(), "", "z", "zoe@example.com", "zoe%00"];
    for (n, name) in names.iter().cycle().take(20).enumerate() {
        let address = format!("192.0.2.{}", n % 5);
        assert_eq!(server.sign_in(&address, name, PASSWORD).await, 401);
    }
    let written = server.audit("deny_auth").await;
    assert_eq!(written, ["(not a valid username)"; 20]);

    for _ in 0..10 {
        server.sign_in("192.0.2.99", &long, PASSWORD).await;
    }
    assert_eq!(server.sign_in("192.0.2.99", &long, PASSWORD).await, 429);
    assert_eq!(server.sign_in("192.0.2.1", "zoe", PASSWORD).await, 303);
}

#[tokio::test]
async fn strangers_cannot_lock_someone_out_where_they_signed_in_before() {
    let archive = empty_archive().await;
    let server = Server::start(Arc::clone(&archive.store)).await;
    assert_eq!(server.sign_in("198.51.100.7", "zoe", PASSWORD).await, 303);
    for n in 1..=5 {
        let address = format!("192.0.2.{n}");
        assert_eq!(server.sign_in(&address, "zoe", "wrong-password").await, 401);
    }
    assert_eq!(server.sign_in("203.0.113.9", "zoe", PASSWORD).await, 429);
    assert_eq!(server.sign_in("198.51.100.7", "zoe", PASSWORD).await, 303);
    assert_eq!(server.sign_in("203.0.113.9", "zoe", PASSWORD).await, 429);
}

#[tokio::test]
async fn a_reset_password_works_at_once_on_a_running_server() {
    let archive = empty_archive().await;
    let server = Server::start(Arc::clone(&archive.store)).await;
    for n in 1..=5 {
        let address = format!("192.0.2.{n}");
        assert_eq!(server.sign_in(&address, "zoe", "wrong-password").await, 401);
    }
    assert_eq!(server.sign_in("203.0.113.9", "zoe", PASSWORD).await, 429);

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_tapekeepd"));
    match &archive.database {
        Database::Sqlite(path) => command.arg("--db").arg(path),
        Database::Postgres(url) => command.arg("--postgres-url").arg(url),
    };
    let new = "another-made-up-password-43";
    let done = command
        .args(["reset-password", "--handle", "zoe", "--password", new])
        .env_clear()
        .env("HOME", archive.dir.path())
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");

    assert_eq!(server.sign_in("203.0.113.9", "zoe", PASSWORD).await, 401);
    assert_eq!(server.sign_in("203.0.113.9", "zoe", new).await, 303);
}
