#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tapekeep_auth::{HashParams, OperatorRole, TokenScope, hash_password_sync, mint_scoped_token};
use tapekeep_schema::{
    BatchEnvelope, DEFAULT_WORKSPACE_ID, EventKind, EventRecord, HarnessKind, RedactionProof,
    SessionLink, SessionUpsert, ToolCallRecord, ToolStatus, UsageRecord, Visibility,
    WIRE_SCHEMA_VERSION, new_ulid,
};
use tapekeep_store::{
    ArchiveStore, CallerContext, NewAuditEntry, NewTokenParams, OperatorRecord, PageStart,
    PostgresStore, SessionFilter, SessionSummary, SqliteStore, StoreError, load_family,
    with_families,
};

struct Team {
    store: Arc<dyn ArchiveStore>,
    team_id: String,
    owner: CallerContext,
    token_id: String,
    ingest_hash: Vec<u8>,
}

impl Team {
    async fn new(store: &Arc<dyn ArchiveStore>, name: &str) -> Self {
        let id = new_ulid().to_ascii_lowercase();
        let handle = format!("{name}{}", &id[id.len() - 12..]);
        let team_id = store
            .ensure_team(&handle, name, Visibility::Team)
            .await
            .unwrap()
            .team_id;
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator(&handle, &phc, OperatorRole::Owner, &team_id)
            .await
            .unwrap();
        let mut team = Self {
            store: Arc::clone(store),
            owner: CallerContext {
                workspace_id: DEFAULT_WORKSPACE_ID.into(),
                actor_type: "operator".into(),
                actor_id: op.operator_id,
                actor_handle: handle.clone(),
                role: OperatorRole::Owner,
                team_ids: vec![team_id.clone()],
                token_id: None,
                token_scope: None,
                allowed_repos: None,
            },
            team_id,
            token_id: String::new(),
            ingest_hash: Vec::new(),
        };
        (team.token_id, team.ingest_hash) = team.token(&handle, TokenScope::Ingest, None).await;
        team
    }

    async fn token(
        &self,
        handle: &str,
        scope: TokenScope,
        allowed_repos: Option<&[String]>,
    ) -> (String, Vec<u8>) {
        let tok = mint_scoped_token(scope);
        self.store
            .insert_token(
                NewTokenParams {
                    token_id: &tok.token_id,
                    token_hash: &tok.token_hash,
                    token_prefix: &tok.prefix,
                    owner_operator_id: &self.owner.actor_id,
                    team_id: &self.team_id,
                    actor_handle: handle,
                    scope,
                    allowed_repos,
                    expires_at: None,
                },
                &self.owner,
            )
            .await
            .unwrap();
        (tok.token_id, tok.token_hash)
    }

    async fn upload(&self, session: &str, tool: &str) {
        let batch = batch(
            vec![upsert(session, Some("github.com/acme/api"))],
            vec![failed_call(session, 1, tool)],
        );
        self.store
            .ingest_batch(&self.ingest_hash, &new_ulid(), &batch)
            .await
            .unwrap();
    }
}

fn batch(sessions: Vec<SessionUpsert>, events: Vec<EventRecord>) -> BatchEnvelope {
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
        sessions,
        events,
    }
}

fn upsert(uid: &str, repo: Option<&str>) -> SessionUpsert {
    SessionUpsert {
        session_uid: uid.into(),
        harness: HarnessKind::ClaudeCode,
        external_session_id: "20260101_1".into(),
        parent_session_uid: None,
        parent_link: None,
        parent_call_id: None,
        title: Some(format!("title of {uid}")),
        repo_slug: repo.map(str::to_string),
        git_branch: None,
        cwd_hash: None,
        primary_model: None,
        visibility: Some(Visibility::Team),
        title_from_tool: false,
        started_at: at(1),
    }
}

fn failed_call(session: &str, n: i64, tool: &str) -> EventRecord {
    EventRecord {
        event_uid: format!("{session}-{n}"),
        session_uid: session.into(),
        seq_num: n,
        parent_event_uid: None,
        event_kind: EventKind::ToolResult,
        role: Some("tool".into()),
        model: None,
        occurred_at: at(n),
        text_body: format!("{tool} failed"),
        tool_call: Some(ToolCallRecord {
            started_session_uid: None,
            call_id: Some(format!("call-{n}")),
            tool_name: tool.into(),
            status: ToolStatus::Error,
            exit_code: Some(1),
            duration_ms: None,
            error_fingerprint: Some(format!("fp-{tool}")),
            error_summary: Some(format!("{tool} says no")),
        }),
        usage: None,
        files_touched: Vec::new(),
        redaction_count: 0,
        raw_verbatim_json: format!("{{\"n\":{n}}}"),
        duration_ms: None,
        ttft_ms: None,
        cost_usd: None,
        cost_estimated: None,
        span_kind: None,
    }
}

fn at(second: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_766_000_000 + second, 0).unwrap()
}

fn uid(name: &str) -> String {
    format!("ses_{name}_{}", new_ulid().to_ascii_lowercase())
}

static MIGRATING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn stores() -> Vec<(&'static str, Arc<dyn ArchiveStore>)> {
    let mut out: Vec<(&'static str, Arc<dyn ArchiveStore>)> =
        vec![("sqlite", Arc::new(SqliteStore::open_in_memory().unwrap()))];
    if let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") {
        let _one_at_a_time = MIGRATING.lock().await;
        out.push((
            "postgres",
            Arc::new(PostgresStore::connect(&url).await.unwrap()),
        ));
    } else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_with_one_token_at_the_same_moment_all_arrive() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let mut uploads = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let (store, hash) = (Arc::clone(&store), red.ingest_hash.clone());
            uploads.spawn(async move {
                for _ in 0..10 {
                    let session = uid("parallel");
                    let one = batch(
                        vec![upsert(&session, None)],
                        vec![failed_call(&session, 1, "Bash")],
                    );
                    store.ingest_batch(&hash, &new_ulid(), &one).await?;
                }
                Ok::<_, StoreError>(())
            });
        }
        while let Some(done) = uploads.join_next().await {
            assert!(matches!(done, Ok(Ok(()))), "{db}: {done:?}");
        }
        let stored = store
            .list_sessions(&red.owner, &everything())
            .await
            .unwrap();
        assert_eq!(stored.len(), 40, "{db}");
        let tokens = store.list_tokens(&red.owner).await.unwrap();
        assert!(tokens[0].last_used_at.is_some(), "{db}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_uploads_cannot_overtake_a_revoke_that_waits() {
    let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        return;
    };
    let (running_upload, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let store: Arc<dyn ArchiveStore> = Arc::new(PostgresStore::connect(&url).await.unwrap());

    let mut overtaken = Vec::new();
    for how in ["revoke", "disable", "disable the maker"] {
        let red = Team::new(&store, "red").await;
        let me = red.owner.clone();
        let (token_id, hash) = if how == "disable the maker" {
            red.token(&format!("{}h", me.actor_handle), TokenScope::Ingest, None)
                .await
        } else {
            (red.token_id.clone(), red.ingest_hash.clone())
        };
        running_upload.batch_execute("BEGIN").await.unwrap();
        running_upload
            .execute(
                "SELECT 1 FROM tokens WHERE token_hash = $1 FOR SHARE",
                &[&hash],
            )
            .await
            .unwrap();

        let revoking = {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                if how == "revoke" {
                    return store.revoke_token(&token_id, &me).await;
                }
                let others_too = how == "disable the maker";
                store
                    .disable_operator(&me.actor_handle, None, others_too, &me)
                    .await
                    .map(drop)
            })
        };
        let mut revoke_waits = false;
        for _ in 0..500 {
            revoke_waits = running_upload
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if revoke_waits {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(revoke_waits, "{how}: nothing waited for the running upload");

        let session = uid("late");
        let late = batch(
            vec![upsert(&session, None)],
            vec![failed_call(&session, 1, "Bash")],
        );
        let key = new_ulid();
        let (uploaded, ()) = tokio::join!(store.ingest_batch(&hash, &key, &late), async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            running_upload.batch_execute("COMMIT").await.unwrap();
        });
        revoking.await.unwrap().unwrap();
        if !matches!(uploaded, Err(StoreError::Unauthorized(_))) {
            overtaken.push((how, uploaded));
        }
    }
    assert!(overtaken.is_empty(), "{overtaken:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoke_ends_uploads_that_never_pause() {
    for (db, store) in stores().await {
        for how in ["revoke", "disable"] {
            let red = Team::new(&store, "red").await;
            let me = &red.owner;
            let mut senders = tokio::task::JoinSet::new();
            for _ in 0..12 {
                let (store, hash) = (Arc::clone(&store), red.ingest_hash.clone());
                senders.spawn(async move {
                    let mut stored = 0;
                    loop {
                        let session = uid("flood");
                        let calls = (1..=40).map(|n| failed_call(&session, n, "Bash"));
                        let one = batch(vec![upsert(&session, None)], calls.collect());
                        match store.ingest_batch(&hash, &new_ulid(), &one).await {
                            Ok(_) => stored += 1,
                            Err(StoreError::Unauthorized(_)) => return stored,
                            Err(e) => panic!("{db}, {how}: {e}"),
                        }
                    }
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let stop = async {
                if how == "revoke" {
                    store.revoke_token(&red.token_id, me).await
                } else {
                    let handle = &me.actor_handle;
                    store
                        .disable_operator(handle, None, false, me)
                        .await
                        .map(drop)
                }
            };
            let limit = std::time::Duration::from_secs(2);
            let in_time = tokio::time::timeout(limit, stop).await;
            assert!(matches!(in_time, Ok(Ok(()))), "{db}, {how}: {in_time:?}");

            let at_return = store.archive_stats(me).await.unwrap().session_count;
            let stored: i64 = senders.join_all().await.into_iter().sum();
            let at_the_end = store.archive_stats(me).await.unwrap().session_count;
            assert!(stored > 0, "{db}, {how}: nothing was uploaded before it");
            assert_eq!(at_return, stored, "{db}, {how}");
            assert_eq!(at_the_end, stored, "{db}, {how}");
        }
    }
}

#[tokio::test]
async fn one_team_sees_nothing_of_another_team() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let (red_ses, blue_ses) = (uid("red"), uid("blue"));
        red.upload(&red_ses, "RedTool").await;
        blue.upload(&blue_ses, "BlueTool").await;

        let mut firsts = Vec::new();
        for (team, ses) in [(&red, &red_ses), (&blue, &blue_ses)] {
            let detail = store.get_session_detail(&team.owner, ses, false, 1, 0);
            firsts.push(detail.await.unwrap().events.remove(0).event_uid);
        }

        for (me, own, tool, other_ses, other_event) in [
            (&red, &red_ses, "RedTool", &blue_ses, &firsts[1]),
            (&blue, &blue_ses, "BlueTool", &red_ses, &firsts[0]),
        ] {
            let who = &me.owner;
            let seen: Vec<String> = store
                .list_sessions(who, &everything())
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.session_uid)
                .collect();
            assert_eq!(&seen, std::slice::from_ref(own), "{db}: sessions");

            assert!(
                matches!(
                    store.get_session_detail(who, other_ses, false, 10, 0).await,
                    Err(StoreError::NotFound(_))
                ),
                "{db}: session detail"
            );
            for ses in [other_ses, own] {
                let start = PageStart::After(other_event);
                assert!(
                    matches!(
                        store.get_session_page(who, ses, false, 10, start).await,
                        Err(StoreError::NotFound(_))
                    ),
                    "{db}: page after an event of the other team"
                );
            }

            let tools: Vec<String> = store
                .top_failures(who, None, None, 100)
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.tool_name)
                .collect();
            assert_eq!(tools, [tool], "{db}: failures");

            let stats = store.archive_stats(who).await.unwrap();
            assert_eq!(stats.session_count, 1, "{db}: session count");
            assert_eq!(stats.event_count, 1, "{db}: event count");
            assert_eq!(stats.error_count, 1, "{db}: error count");
            assert_eq!(stats.total_raw_uncompressed_bytes, 7, "{db}: bytes");
            assert_eq!(
                stats.by_harness,
                [("claude-code".to_string(), 1)],
                "{db}: harnesses"
            );

            let counts = store.session_counts(who, None).await.unwrap();
            assert_eq!(
                (counts.main.total, counts.sub_agents.total),
                (1, 0),
                "{db}: session counts"
            );
            let theirs = store
                .families(who, std::slice::from_ref(other_ses))
                .await
                .unwrap();
            assert!(theirs.is_empty(), "{db}: families");
        }
    }
}

fn below(parent: &str, uid: &str, call: &str) -> SessionUpsert {
    SessionUpsert {
        parent_session_uid: Some(parent.into()),
        parent_link: Some(SessionLink::SubAgent),
        parent_call_id: Some(call.into()),
        ..upsert(uid, Some("github.com/acme/api"))
    }
}

fn call(session: &str, n: i64) -> EventRecord {
    let mut ev = failed_call(session, n, "Agent");
    ev.event_kind = EventKind::ToolCall;
    ev.role = Some("assistant".into());
    if let Some(tc) = &mut ev.tool_call {
        tc.status = ToolStatus::Ok;
        tc.error_summary = None;
    }
    ev
}

fn starts(session: &str, n: i64, started: &str) -> EventRecord {
    let mut ev = call(session, n);
    if let Some(tc) = &mut ev.tool_call {
        tc.started_session_uid = Some(started.into());
    }
    ev
}

async fn all_answers(store: &dyn ArchiveStore, who: &CallerContext, uids: &[&str]) -> String {
    let list = store.list_sessions(who, &everything()).await.unwrap();
    let mut out = serde_json::to_string(&with_families(store, who, list).await.unwrap()).unwrap();
    for uid in uids {
        let family = load_family(store, who, uid, 200).await.unwrap();
        out += &serde_json::to_string(&family).unwrap();
        if let Ok(detail) = store.get_session_detail(who, uid, false, 100, 0).await {
            out += &serde_json::to_string(&detail).unwrap();
        }
    }
    out
}

// why: whoever may open the chat and the lowest sub-agent must not learn that there is one in between
#[tokio::test]
async fn a_hidden_relative_looks_like_one_that_is_not_there() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        for (hide, by_chat) in ["private", "other repo", "nothing"]
            .into_iter()
            .flat_map(|hide| [(hide, false), (hide, true)])
        {
            let red = Team::new(&store, "red").await;
            let mut reader = red.owner.clone();
            match hide {
                "private" => {
                    reader.actor_handle = "mate".into();
                    reader.role = OperatorRole::Member;
                }
                "other repo" => reader.allowed_repos = Some(vec![api.into()]),
                _ => {}
            }
            let reader = &reader;
            let [chat, middle, low] = ["chat", "middle", "low"].map(uid);
            // why: some tools name the parent in the sub-agent's log, others name the sub-agent in the chat's log
            let (mut mid, bottom, first, second) = if by_chat {
                (
                    upsert(&middle, Some(api)),
                    upsert(&low, Some(api)),
                    starts(&chat, 1, &middle),
                    starts(&middle, 2, &low),
                )
            } else {
                (
                    below(&chat, &middle, "call-1"),
                    below(&middle, &low, "call-2"),
                    call(&chat, 1),
                    call(&middle, 2),
                )
            };
            match hide {
                "private" => mid.visibility = Some(Visibility::Private),
                "other repo" => mid.repo_slug = Some(web.into()),
                _ => {}
            }
            let one = batch(
                vec![upsert(&chat, Some(api)), mid, bottom],
                vec![first, second, failed_call(&low, 3, "Bash")],
            );
            store
                .ingest_batch(&red.ingest_hash, &new_ulid(), &one)
                .await
                .unwrap();

            let uids = [chat.clone(), middle.clone(), low.clone()];
            let families = store.families(reader, &uids).await.unwrap();
            let of = |uid: &str| families.get(uid).cloned().unwrap_or_default();
            let ids = |uid: &str| -> Vec<String> {
                of(uid).parents.into_iter().map(|p| p.session_uid).collect()
            };
            let detail = |uid: String| {
                let store = Arc::clone(&store);
                async move { store.get_session_detail(reader, &uid, false, 100, 0).await }
            };
            let (top, bottom) = (
                detail(chat.clone()).await.unwrap(),
                detail(low.clone()).await.unwrap(),
            );
            let says_so = !by_chat || hide == "nothing";
            let link = says_so.then_some(SessionLink::SubAgent);
            assert_eq!(bottom.session.parent_link, link, "{db}: {hide}");
            if hide == "nothing" {
                assert_eq!((of(&chat).sub_agents, of(&middle).sub_agents), (2, 1));
                assert_eq!(ids(&low), [chat.clone(), middle.clone()], "{db}");
                assert_eq!(of(&low).started_by_event, Some(format!("{middle}-2")));
                assert_eq!(top.events[0].started_session_uid.as_ref(), Some(&middle));
                assert_eq!(bottom.session.parent_session_uid.as_ref(), Some(&middle));
                assert_eq!(bottom.session.parent_call_id.as_deref(), Some("call-2"));
                continue;
            }
            assert_eq!(of(&chat), Default::default(), "{db}: {hide}");
            assert_eq!(of(&low), Default::default(), "{db}: {hide}");
            assert!(!families.contains_key(&middle), "{db}: {hide}");
            assert_eq!(top.events[0].started_session_uid, None, "{db}: {hide}");
            assert_eq!(bottom.session.parent_session_uid, None, "{db}: {hide}");
            assert_eq!(bottom.session.parent_call_id, None, "{db}: {hide}");
            let said = all_answers(store.as_ref(), reader, &[&chat, &middle, &low]).await;
            assert!(said.contains(&low), "{db}: {hide}");
            assert!(!said.contains(&middle), "{db}: {hide}: {said}");
            assert!(!said.contains("call-2"), "{db}: {hide}: {said}");
        }
    }
}

#[tokio::test]
async fn a_sub_agent_below_a_hidden_chat_is_only_marked_if_its_own_log_says_so() {
    let (api, web) = (Some("github.com/acme/api"), Some("github.com/acme/web"));
    for (db, store) in stores().await {
        for by_chat in [false, true] {
            let red = Team::new(&store, "red").await;
            let mut reader = red.owner.clone();
            reader.allowed_repos = api.map(|r| vec![r.into()]);
            let [chat, middle, low] = ["chat", "middle", "low"].map(uid);
            let (mid, first) = if by_chat {
                (upsert(&middle, api), starts(&chat, 1, &middle))
            } else {
                (below(&chat, &middle, "call-1"), call(&chat, 1))
            };
            let sessions = vec![upsert(&chat, web), mid, below(&middle, &low, "call-2")];
            let one = batch(sessions, vec![first, call(&middle, 2), call(&low, 3)]);
            store
                .ingest_batch(&red.ingest_hash, &new_ulid(), &one)
                .await
                .unwrap();
            for (who, marked) in [(&red.owner, true), (&reader, !by_chat)] {
                let family = store.families(who, std::slice::from_ref(&low)).await;
                let parents = family.unwrap().remove(&low).unwrap().parents;
                let last = parents.last().unwrap();
                assert_eq!(
                    (&last.session_uid, last.sub_agent),
                    (&middle, marked),
                    "{db}"
                );
                let seen = store.get_session_detail(who, &middle, false, 9, 0).await;
                let link = seen.unwrap().session.parent_link;
                assert_eq!(link.is_some(), marked, "{db}: named by its chat: {by_chat}");
            }
        }
    }
}

#[tokio::test]
async fn a_limited_token_moves_no_session_of_another_repository_below_its_chat() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let limit = [api.to_string()];
        let me = red.owner.actor_handle.clone();
        let (_, limited) = red.token(&me, TokenScope::Ingest, Some(&limit)).await;
        let [chat, same, other] = ["chat", "same", "other"].map(uid);
        let sessions = vec![upsert(&same, Some(api)), upsert(&other, Some(web))];
        let events = vec![call(&same, 1), call(&other, 2)];
        let claim = vec![starts(&chat, 3, &same), starts(&chat, 4, &other)];
        for (hash, one) in [
            (&red.ingest_hash, batch(sessions, events)),
            (&limited, batch(vec![upsert(&chat, Some(api))], claim)),
        ] {
            store.ingest_batch(hash, &new_ulid(), &one).await.unwrap();
        }
        for (uid, parent) in [(&same, Some(&chat)), (&other, None)] {
            let seen = store.get_session_detail(&red.owner, uid, false, 9, 0);
            let seen = seen.await.unwrap().session;
            assert_eq!(seen.parent_session_uid.as_ref(), parent, "{db}");
        }
    }
}

#[tokio::test]
async fn a_session_that_names_someone_elses_as_parent_gets_no_link() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let (_, other) = red.token("someone", TokenScope::Ingest, None).await;
        let (chat, first, later) = (uid("chat"), uid("first"), uid("later"));
        let api = Some("github.com/acme/api");
        for (hash, one) in [
            (&other, below(&chat, &first, "call-1")),
            (&red.ingest_hash, upsert(&chat, api)),
            (&other, below(&chat, &later, "call-1")),
        ] {
            let events = vec![call(&one.session_uid, 1)];
            let one = batch(vec![one], events);
            store.ingest_batch(hash, &new_ulid(), &one).await.unwrap();
        }
        let family = load_family(store.as_ref(), &red.owner, &chat, 200)
            .await
            .unwrap();
        assert!(family.sub_agents.is_empty(), "{db}");
        for uid in [&first, &later] {
            let seen = store.get_session_detail(&red.owner, uid, false, 10, 0);
            assert_eq!(seen.await.unwrap().session.parent_session_uid, None, "{db}");
        }

        let own = batch(vec![upsert(&chat, api)], vec![]);
        store.ingest_batch(&other, &new_ulid(), &own).await.unwrap();
        for uid in [first, later] {
            let seen = store.get_session_detail(&red.owner, &uid, false, 10, 0);
            let parent = seen.await.unwrap().session.parent_session_uid.unwrap();
            assert!(parent != chat && parent.contains("_own_"), "{db}: {parent}");
        }
    }
}

fn everything() -> SessionFilter {
    SessionFilter {
        limit: 200,
        ..SessionFilter::default()
    }
}

fn someone_elses(session: &str, by: &str) -> BatchEnvelope {
    let mut ev = failed_call(session, 1, by);
    ev.usage = Some(UsageRecord {
        dedup_key: format!("goose:{session}:1"),
        input_tokens: 100,
        output_tokens: 10,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
    });
    let mut ses = upsert(session, Some("github.com/acme/api"));
    ses.title = Some(format!("by {by}"));
    ses.git_branch = Some(format!("branch-{by}"));
    batch(vec![ses], vec![ev])
}

#[tokio::test]
async fn an_upload_never_changes_someone_elses_session() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let (_, bob_hash) = red.token("bob", TokenScope::Ingest, None).await;
        let ses = uid("shared");
        let key = new_ulid();
        let alice = someone_elses(&ses, "Alice");
        store
            .ingest_batch(&red.ingest_hash, &key, &alice)
            .await
            .unwrap();
        let read = async |who: &CallerContext, uid: &str| {
            let d = store
                .get_session_detail(who, uid, true, 100, 0)
                .await
                .unwrap();
            serde_json::to_value(d).unwrap()
        };
        let before = read(&red.owner, &ses).await;

        for (hash, name) in [(&bob_hash, "Bob"), (&blue.ingest_hash, "Carol")] {
            let forged = someone_elses(&ses, name);
            let ack = store.ingest_batch(hash, &key, &forged).await.unwrap();
            assert_eq!(
                (ack.accepted, ack.batch_replayed),
                (1, false),
                "{db}: {name}"
            );
            let again = store.ingest_batch(hash, &key, &forged).await.unwrap();
            assert!(again.batch_replayed, "{db}: {name} sends it twice");
            let resent = store
                .ingest_batch(hash, &new_ulid(), &forged)
                .await
                .unwrap();
            assert_eq!(
                (resent.accepted, resent.deduplicated),
                (0, 1),
                "{db}: {name}"
            );

            let mut only_event = batch(vec![], vec![failed_call(&ses, 2, name)]);
            only_event.events[0].parent_event_uid = Some(format!("{ses}-1"));
            let ack = store
                .ingest_batch(hash, &new_ulid(), &only_event)
                .await
                .unwrap();
            assert_eq!(ack.accepted, 1, "{db}: {name}, event without its session");
        }
        assert_eq!(
            read(&red.owner, &ses).await,
            before,
            "{db}: Alice's session"
        );

        for (who, title, sessions) in [(&red, "by Bob", 2), (&blue, "by Carol", 1)] {
            let list = store
                .list_sessions(&who.owner, &everything())
                .await
                .unwrap();
            assert_eq!(list.len(), sessions, "{db}: {title}");
            let theirs = list.iter().find(|s| s.title == title).unwrap();
            assert_ne!(theirs.session_uid, ses, "{db}");
            assert_eq!(theirs.event_count, 2, "{db}: {title}");
            assert_eq!(
                (theirs.input_tokens, theirs.output_tokens),
                (100, 10),
                "{db}: {title}"
            );
            let detail = read(&who.owner, &theirs.session_uid).await;
            assert_eq!(
                detail["events"][1]["parent_event_uid"], detail["events"][0]["event_uid"],
                "{db}: {title} keeps its links"
            );
        }
    }
}

#[tokio::test]
async fn nobody_can_reserve_the_ids_of_someone_elses_upload() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let (_, bob_hash) = red.token("bob", TokenScope::Ingest, None).await;
        let ses = uid("later");
        let (bobs, key) = (uid("bob"), new_ulid());

        let mut trap = someone_elses(&bobs, "Bob");
        let expected = someone_elses(&ses, "Alice");
        trap.events[0]
            .event_uid
            .clone_from(&expected.events[0].event_uid);
        trap.events[0].usage.clone_from(&expected.events[0].usage);
        store.ingest_batch(&bob_hash, &key, &trap).await.unwrap();
        store
            .ingest_batch(&bob_hash, &new_ulid(), &expected)
            .await
            .unwrap();

        let ack = store
            .ingest_batch(&red.ingest_hash, &key, &expected)
            .await
            .unwrap();
        assert_eq!((ack.accepted, ack.batch_replayed), (1, false), "{db}");
        let handle = red.owner.actor_handle.clone();
        let mine = SessionFilter {
            actor_handle: Some(handle),
            ..everything()
        };
        let list = store.list_sessions(&red.owner, &mine).await.unwrap();
        assert_eq!(list.len(), 1, "{db}");
        assert_eq!(
            (list[0].event_count, list[0].input_tokens),
            (1, 100),
            "{db}"
        );

        let private = list[0].session_uid.clone();
        let theft = someone_elses(&private, "Bob");
        store
            .ingest_batch(&bob_hash, &new_ulid(), &theft)
            .await
            .unwrap();
        let after = store.list_sessions(&red.owner, &mine).await.unwrap();
        assert_eq!(
            after[0].event_count, 1,
            "{db}: a private id cannot be written by others"
        );
        let fresh = format!("ses_own_{}", new_ulid());
        store
            .ingest_batch(&bob_hash, &new_ulid(), &someone_elses(&fresh, "Bob"))
            .await
            .unwrap();
        assert!(
            matches!(
                store
                    .get_session_detail(&red.owner, &fresh, false, 1, 0)
                    .await,
                Err(StoreError::NotFound(_))
            ),
            "{db}: a client cannot pick a private id"
        );
    }
}

#[tokio::test]
async fn an_admin_makes_reading_tokens_only_in_their_own_name() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let tag = red.owner.actor_handle[3..].to_string();
        let (eve, bob) = (format!("eve{tag}"), format!("bob{tag}"));
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator(&eve, &phc, OperatorRole::Admin, &red.team_id)
            .await
            .unwrap();
        let mut admin = red.owner.clone();
        (admin.actor_id, admin.actor_handle) = (op.operator_id, eve.clone());
        admin.role = OperatorRole::Admin;
        let (_, hash) = make(&store, &red, &admin, &eve, TokenScope::Admin)
            .await
            .unwrap();
        let admin_token = store.verify_bearer_token(&hash).await.unwrap().unwrap();
        let (_, hash) = red.token(&eve, TokenScope::Admin, None).await;
        let token_from_owner = store.verify_bearer_token(&hash).await.unwrap().unwrap();
        let mut system = red.owner.clone();
        (system.actor_type, system.actor_handle) = ("system".into(), "ssh-admin".into());

        let bob_shouting = bob.to_ascii_uppercase();
        for scope in [
            TokenScope::Read,
            TokenScope::McpRead,
            TokenScope::Export,
            TokenScope::Admin,
        ] {
            for who in [&admin, &admin_token, &token_from_owner] {
                for name in [&bob, &bob_shouting, &red.owner.actor_handle] {
                    let made = make(&store, &red, who, name, scope).await;
                    let Err(StoreError::Forbidden(why)) = made else {
                        panic!("{db}: {scope:?} for {name}: {made:?}");
                    };
                    assert!(why.contains(&eve) && why.contains("owner"), "{db}: {why}");
                }
                for own in [eve.clone(), format!(" {} ", eve.to_ascii_uppercase())] {
                    make(&store, &red, who, &own, scope).await.unwrap();
                }
            }
            for who in [&red.owner, &system] {
                make(&store, &red, who, &bob, scope).await.unwrap();
            }
        }
        make(&store, &red, &admin, &bob, TokenScope::Ingest)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn older_tokens_an_admin_made_in_other_names_stop_when_the_server_starts() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let tag = red.owner.actor_handle[3..].to_string();
        let (eve, bob) = (format!("eve{tag}"), format!("bob{tag}"));
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator(&eve, &phc, OperatorRole::Admin, &red.team_id)
            .await
            .unwrap();
        let mut admin = red.owner.clone();
        (admin.actor_id, admin.actor_handle) = (op.operator_id, eve.clone());
        admin.role = OperatorRole::Admin;
        let mut system = red.owner.clone();
        (system.actor_type, system.actor_handle) = ("system".into(), "ssh-admin".into());

        // why: such a token can no longer be made, so its entry in the audit log is added by hand
        let older = async |maker: &CallerContext, scope| {
            let made = make(&store, &red, &system, &bob, scope).await.unwrap();
            store
                .append_audit(NewAuditEntry {
                    actor_type: maker.actor_type.clone(),
                    actor_id: maker.actor_id.clone(),
                    actor_handle: maker.actor_handle.clone(),
                    action: "token.mint".into(),
                    target_type: Some("token".into()),
                    target_id: Some(made.0.clone()),
                    outcome: "allow".into(),
                    detail_json: "{}".into(),
                })
                .await
                .unwrap();
            made
        };
        let bad_read = older(&admin, TokenScope::Read).await;
        let bad_admin = older(&admin, TokenScope::Admin).await;
        let as_bob = store
            .verify_bearer_token(&bad_admin.1)
            .await
            .unwrap()
            .unwrap();
        let grandchild = make(&store, &red, &as_bob, &bob, TokenScope::Read)
            .await
            .unwrap();
        let keep = [
            older(&admin, TokenScope::Ingest).await,
            older(&red.owner, TokenScope::Read).await,
            make(&store, &red, &admin, &eve, TokenScope::Read)
                .await
                .unwrap(),
            make(&store, &red, &system, &bob, TokenScope::Read)
                .await
                .unwrap(),
        ];

        let stopped = store.revoke_tokens_made_in_other_names().await.unwrap();
        for (id, hash) in [&bad_read, &bad_admin, &grandchild] {
            assert!(stopped.iter().any(|t| t.token_id == *id), "{db}");
            assert!(
                store.verify_bearer_token(hash).await.unwrap().is_none(),
                "{db}"
            );
        }
        for (id, hash) in &keep {
            assert!(stopped.iter().all(|t| t.token_id != *id), "{db}");
            assert!(
                store.verify_bearer_token(hash).await.unwrap().is_some(),
                "{db}"
            );
        }
        let log = store.list_audit(&red.owner, 500).await.unwrap();
        assert!(
            log.iter().any(|a| a.action == "token.revoke"
                && a.target_id.as_deref() == Some(bad_read.0.as_str())
                && a.detail_json.contains(&eve)),
            "{db}"
        );
        let again = store.revoke_tokens_made_in_other_names().await.unwrap();
        assert!(again.iter().all(|t| t.team_id != red.team_id), "{db}");
    }
}

async fn make(
    store: &Arc<dyn ArchiveStore>,
    team: &Team,
    maker: &CallerContext,
    handle: &str,
    scope: TokenScope,
) -> Result<(String, Vec<u8>), StoreError> {
    let tok = mint_scoped_token(scope);
    store
        .insert_token(
            NewTokenParams {
                token_id: &tok.token_id,
                token_hash: &tok.token_hash,
                token_prefix: &tok.prefix,
                owner_operator_id: &team.owner.actor_id,
                team_id: &team.team_id,
                actor_handle: handle,
                scope,
                allowed_repos: None,
                expires_at: None,
            },
            maker,
        )
        .await?;
    Ok((tok.token_id, tok.token_hash.to_vec()))
}

#[tokio::test]
async fn a_leaving_admin_cannot_keep_access_through_a_token_under_another_name() {
    for (db, store) in stores().await {
        let eve = Team::new(&store, "eve").await;
        let sam = Team::new(&store, "sam").await;
        let name = eve.owner.actor_handle.clone();
        let (_, helper_read) = eve.token("helper", TokenScope::Read, None).await;
        let (_, helper_admin) = eve.token("helper", TokenScope::Admin, None).await;
        let as_helper = store
            .verify_bearer_token(&helper_admin)
            .await
            .unwrap()
            .unwrap();
        let grandchild = mint_scoped_token(TokenScope::Read);
        let on_the_server = mint_scoped_token(TokenScope::Read);
        let mut system = eve.owner.clone();
        system.actor_type = "system".into();
        for (tok, maker) in [(&grandchild, &as_helper), (&on_the_server, &system)] {
            store
                .insert_token(
                    NewTokenParams {
                        token_id: &tok.token_id,
                        token_hash: &tok.token_hash,
                        token_prefix: &tok.prefix,
                        owner_operator_id: &maker.actor_id,
                        team_id: &eve.team_id,
                        actor_handle: "helper",
                        scope: TokenScope::Read,
                        allowed_repos: None,
                        expires_at: None,
                    },
                    maker,
                )
                .await
                .unwrap();
        }
        let works = |hash: Vec<u8>| {
            let store = Arc::clone(&store);
            async move { store.verify_bearer_token(&hash).await.unwrap().is_some() }
        };
        let hers = [
            helper_read,
            helper_admin.clone(),
            grandchild.token_hash.to_vec(),
        ];

        let done = store
            .disable_operator(&name, None, false, &system)
            .await
            .unwrap();
        assert_eq!(done.tokens_revoked, 1, "{db}");
        assert_eq!(done.made_for_others.len(), 3, "{db}: all three are shown");
        for hash in &hers {
            assert!(works(hash.clone()).await, "{db}: only shown, not revoked");
        }

        let done = store
            .disable_operator(&name, None, true, &system)
            .await
            .unwrap();
        assert_eq!(done.made_for_others.len(), 3, "{db}");
        for hash in &hers {
            assert!(!works(hash.clone()).await, "{db}: revoked on request");
        }
        for hash in [on_the_server.token_hash.to_vec(), sam.ingest_hash.clone()] {
            assert!(works(hash).await, "{db}: not made by eve");
        }
        let again = store
            .disable_operator(&name, None, true, &system)
            .await
            .unwrap();
        assert!(again.made_for_others.is_empty(), "{db}");
    }
}

#[tokio::test]
async fn opening_someone_elses_private_session_is_written_to_the_audit_log() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let (bob, session) = (format!("bob{}", new_ulid()), uid("private"));
        let (_, bobs_upload) = red.token(&bob, TokenScope::Ingest, None).await;
        let mut private = upsert(&session, None);
        private.visibility = Some(Visibility::Private);
        let upload = batch(vec![private], vec![failed_call(&session, 1, "Bash")]);
        store
            .ingest_batch(&bobs_upload, &new_ulid(), &upload)
            .await
            .unwrap();
        let mut as_bob = red.owner.clone();
        as_bob.actor_handle = bob.to_ascii_lowercase();
        let reads = async || {
            let log = store.list_audit(&red.owner, 500).await.unwrap();
            log.into_iter()
                .filter(|a| a.action == "session.audit_read_private")
                .filter(|a| a.target_id.as_deref() == Some(session.as_str()))
                .collect::<Vec<_>>()
        };
        let open = async |who: &CallerContext| {
            store
                .get_session_detail(who, &session, false, 10, 0)
                .await
                .unwrap()
        };
        open(&as_bob).await;
        assert!(reads().await.is_empty(), "{db}: bob reads his own session");
        open(&red.owner).await;
        let log = reads().await;
        assert_eq!(log.len(), 1, "{db}: the owner opened bob's session");
        assert_eq!(log[0].actor_handle, red.owner.actor_handle, "{db}");
    }
}

#[tokio::test]
async fn a_hidden_session_is_answered_like_one_that_does_not_exist() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let (theirs, private, nowhere) = (uid("theirs"), uid("private"), uid("nowhere"));
        blue.upload(&theirs, "Bash").await;
        let (_, bobs_upload) = red
            .token(&format!("bob{}", new_ulid()), TokenScope::Ingest, None)
            .await;
        let mut own = upsert(&private, None);
        own.visibility = Some(Visibility::Private);
        store
            .ingest_batch(&bobs_upload, &new_ulid(), &batch(vec![own], vec![]))
            .await
            .unwrap();
        let mut member = red.owner.clone();
        member.role = OperatorRole::Member;
        for hidden in [&theirs, &private, &nowhere] {
            let said = store.get_session_detail(&member, hidden, true, 10, 0).await;
            let said = said.unwrap_err().to_string();
            assert_eq!(said, format!("not found: session '{hidden}'"), "{db}");
        }
    }
}

#[tokio::test]
async fn finding_someone_elses_private_session_is_written_to_the_audit_log() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let (bob, session) = (format!("bob{}", new_ulid()), uid("private"));
        let (_, bobs_upload) = red.token(&bob, TokenScope::Ingest, None).await;
        let mut private = upsert(&session, None);
        private.visibility = Some(Visibility::Private);
        private.title = Some("Salary letter".into());
        store
            .ingest_batch(&bobs_upload, &new_ulid(), &batch(vec![private], vec![]))
            .await
            .unwrap();
        let mut as_bob = red.owner.clone();
        as_bob.actor_handle = bob.to_ascii_lowercase();
        let mut member = red.owner.clone();
        member.role = OperatorRole::Member;
        member.actor_handle = "someone-else".into();
        let search = async |who: &CallerContext, words: Option<&str>| {
            let filter = SessionFilter {
                query: words.map(Into::into),
                ..everything()
            };
            store.list_sessions(who, &filter).await.unwrap().len()
        };
        let log = async || {
            let log = store.list_audit(&red.owner, 500).await.unwrap();
            log.into_iter()
                .filter(|a| a.action == "session.audit_search_private")
                .collect::<Vec<_>>()
        };
        assert_eq!(search(&as_bob, Some("salary")).await, 1, "{db}");
        assert_eq!(search(&member, Some("salary")).await, 0, "{db}");
        assert_eq!(search(&red.owner, Some("holiday")).await, 0, "{db}");
        assert_eq!(search(&red.owner, None).await, 1, "{db}");
        assert!(log().await.is_empty(), "{db}: nothing private was found");
        assert_eq!(search(&red.owner, Some("salary")).await, 1, "{db}");
        let log = log().await;
        assert_eq!(log.len(), 1, "{db}");
        assert_eq!(log[0].actor_handle, red.owner.actor_handle, "{db}");
        for part in [&session, &as_bob.actor_handle] {
            assert!(log[0].detail_json.contains(part.as_str()), "{db}");
        }
        assert!(!log[0].detail_json.to_lowercase().contains("salary"));
    }
}

#[tokio::test]
async fn disabling_a_person_stops_their_tokens_and_nobody_elses() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let tag = red.owner.actor_handle[3..].to_string();
        let (dave, erin) = (format!("dave{tag}"), format!("erin{tag}"));
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        store
            .create_operator(&dave, &phc, OperatorRole::Member, &red.team_id)
            .await
            .unwrap();
        let (_, daves_upload) = red.token(&dave, TokenScope::Ingest, None).await;
        let (_, daves_read) = red.token(&dave, TokenScope::Read, None).await;
        let (_, erins_read) = red.token(&erin, TokenScope::Read, None).await;

        let done = store
            .disable_operator(&dave, None, false, &red.owner)
            .await
            .unwrap();
        assert_eq!((done.had_login, done.tokens_revoked), (true, 2), "{db}");
        for hash in [&daves_upload, &daves_read] {
            assert!(
                store.verify_bearer_token(hash).await.unwrap().is_none(),
                "{db}"
            );
        }
        let late = someone_elses(&uid("late"), "Dave");
        assert!(
            matches!(
                store.ingest_batch(&daves_upload, &new_ulid(), &late).await,
                Err(StoreError::Unauthorized(_))
            ),
            "{db}: upload after leaving"
        );
        for hash in [&erins_read, &red.ingest_hash] {
            assert!(
                store.verify_bearer_token(hash).await.unwrap().is_some(),
                "{db}"
            );
        }

        let done = store
            .disable_operator(&erin, None, false, &red.owner)
            .await
            .unwrap();
        assert_eq!(
            (done.had_login, done.tokens_revoked),
            (false, 1),
            "{db}: no login"
        );
        assert!(
            store
                .verify_bearer_token(&erins_read)
                .await
                .unwrap()
                .is_none(),
            "{db}"
        );
        assert!(
            matches!(
                store
                    .disable_operator("nobody-here", None, false, &red.owner)
                    .await,
                Err(StoreError::NotFound(_))
            ),
            "{db}"
        );
    }
}

#[tokio::test]
async fn a_token_limited_to_a_repository_stays_inside_it() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let handle = red.owner.actor_handle.clone();
        let (api_ses, web_ses, loose) = (uid("api"), uid("web"), uid("loose"));
        for (ses, repo) in [(&api_ses, Some(api)), (&web_ses, Some(web)), (&loose, None)] {
            let mut one = upsert(ses, repo);
            one.title = Some(repo.unwrap_or("loose").into());
            let mut call = failed_call(ses, 1, repo.unwrap_or("Loose"));
            call.raw_verbatim_json = "{\"n\":1}".into();
            let batch = batch(vec![one], vec![call]);
            store
                .ingest_batch(&red.ingest_hash, &new_ulid(), &batch)
                .await
                .unwrap();
        }
        let only_web = [web.to_string()];

        for scope in [
            TokenScope::Read,
            TokenScope::McpRead,
            TokenScope::Export,
            TokenScope::Admin,
        ] {
            let (_, hash) = red.token(&handle, scope, Some(&only_web)).await;
            let who = store.verify_bearer_token(&hash).await.unwrap().unwrap();
            let list = store.list_sessions(&who, &everything()).await.unwrap();
            let titles: Vec<&str> = list.iter().map(|s| s.title.as_str()).collect();
            assert_eq!(titles, [web], "{db}: list");
            for hidden in [&api_ses, &loose] {
                assert!(
                    matches!(
                        store.get_session_detail(&who, hidden, true, 10, 0).await,
                        Err(StoreError::NotFound(_))
                    ),
                    "{db}: open"
                );
            }
            store
                .get_session_detail(&who, &web_ses, true, 10, 0)
                .await
                .unwrap();
            let fails = store.top_failures(&who, None, None, 100).await.unwrap();
            assert_eq!(fails.len(), 1, "{db}: failures");
            assert_eq!(fails[0].tool_name, web, "{db}: failures");
            assert!(
                store
                    .top_failures(&who, Some(api), None, 100)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let stats = store.archive_stats(&who).await.unwrap();
            assert_eq!(
                (
                    stats.session_count,
                    stats.event_count,
                    stats.total_raw_uncompressed_bytes
                ),
                (1, 1, 7),
                "{db}: stats"
            );
            assert_eq!(stats.by_harness, [("claude-code".to_string(), 1)], "{db}");
            let counts = store.session_counts(&who, None).await.unwrap();
            assert_eq!(
                (counts.main.total, counts.sub_agents.total),
                (1, 0),
                "{db}: session counts"
            );
        }

        let (_, upload) = red
            .token(&handle, TokenScope::Ingest, Some(&only_web))
            .await;
        let refused = |r: Result<_, StoreError>| matches!(r, Err(StoreError::Forbidden(_)));
        let no_session = batch(vec![], vec![failed_call(&api_ses, 2, "Sneaky")]);
        assert!(
            refused(store.ingest_batch(&upload, &new_ulid(), &no_session).await),
            "{db}"
        );
        let relabelled = batch(
            vec![upsert(&api_ses, Some(web))],
            vec![failed_call(&api_ses, 3, "Sneaky")],
        );
        assert!(
            refused(store.ingest_batch(&upload, &new_ulid(), &relabelled).await),
            "{db}"
        );
        let stats = store.archive_stats(&red.owner).await.unwrap();
        assert_eq!(
            (stats.session_count, stats.event_count),
            (3, 3),
            "{db}: nothing was kept"
        );
        let allowed = batch(vec![], vec![failed_call(&web_ses, 2, "Fine")]);
        store
            .ingest_batch(&upload, &new_ulid(), &allowed)
            .await
            .unwrap();

        let (admin_id, admin) = red.token(&handle, TokenScope::Admin, None).await;
        let as_token = store.verify_bearer_token(&admin).await.unwrap().unwrap();
        let minted = mint_scoped_token(TokenScope::Read);
        store
            .insert_token(
                NewTokenParams {
                    token_id: &minted.token_id,
                    token_hash: &minted.token_hash,
                    token_prefix: &minted.prefix,
                    owner_operator_id: &admin_id,
                    team_id: &red.team_id,
                    actor_handle: &handle,
                    scope: TokenScope::Read,
                    allowed_repos: None,
                    expires_at: None,
                },
                &as_token,
            )
            .await
            .unwrap();
        let listed = store.list_tokens(&red.owner).await.unwrap();
        let new = listed
            .iter()
            .find(|t| t.token_id == minted.token_id)
            .unwrap();
        assert_eq!(
            new.owner_operator_id, red.owner.actor_id,
            "{db}: minted by a token"
        );
    }
}

#[tokio::test]
async fn one_missed_secret_does_not_cost_the_rest_of_the_upload() {
    let secret = format!("sk-ant-{}", "api03-aB3dE5gH7jK9mN1pQ2rS4tU6");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let ses = uid("canary");
        let mut leaky = failed_call(&ses, 2, "Bash");
        leaky.text_body = format!("export K={secret}\nthe rest");
        leaky.raw_verbatim_json = serde_json::json!({"out": leaky.text_body}).to_string();
        let mut one = upsert(&ses, None);
        one.title = Some(format!("why does {secret} fail"));
        let batch = batch(vec![one], vec![failed_call(&ses, 1, "Read"), leaky]);
        let key = new_ulid();
        let ack = store
            .ingest_batch(&red.ingest_hash, &key, &batch)
            .await
            .unwrap();
        assert_eq!(ack.accepted, 2, "{db}");
        let kept = store
            .get_session_detail(&red.owner, &ses, true, 10, 0)
            .await
            .unwrap();
        assert!(kept.events[1].text_body.ends_with("\nthe rest"), "{db}");
        assert!(
            kept.session.title.starts_with("why does [REDACTED:"),
            "{db}"
        );
        assert!(
            !serde_json::to_string(&kept).unwrap().contains("aB3dE5gH"),
            "{db}"
        );
        let audits = store.list_audit(&red.owner, 500).await.unwrap();
        let entry = audits
            .iter()
            .find(|a| a.target_id.as_ref() == Some(&key))
            .unwrap();
        assert!(
            entry.detail_json.contains("\"secrets_hidden_by_server\":2"),
            "{db}"
        );
    }
}

#[tokio::test]
async fn an_admin_sees_and_changes_only_their_own_team() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        for (me, other) in [(&red, &blue), (&blue, &red)] {
            let who = &me.owner;
            let tokens = store.list_tokens(who).await.unwrap();
            assert_eq!(tokens.len(), 1, "{db}: tokens");
            assert_eq!(tokens[0].token_id, me.token_id, "{db}: tokens");

            let operators = store.list_operators(Some(who)).await.unwrap();
            assert_eq!(operators.len(), 1, "{db}: operators");
            assert_eq!(operators[0].operator_id, who.actor_id, "{db}: operators");

            let audits = store.list_audit(who, 500).await.unwrap();
            let targets: Vec<_> = audits.iter().filter_map(|a| a.target_id.clone()).collect();
            assert!(targets.contains(&me.token_id), "{db}: own audit entries");
            for a in &audits {
                assert_ne!(a.actor_id, other.owner.actor_id, "{db}: audit actor");
                assert_ne!(
                    a.target_id.as_ref(),
                    Some(&other.token_id),
                    "{db}: audit target"
                );
            }

            assert!(
                matches!(
                    store.revoke_token(&other.token_id, who).await,
                    Err(StoreError::NotFound(_))
                ),
                "{db}: revoke another team's token"
            );
            assert!(
                store
                    .verify_bearer_token(&other.ingest_hash)
                    .await
                    .unwrap()
                    .is_some(),
                "{db}: the other team's token still works"
            );
        }
        let nobody = CallerContext {
            team_ids: Vec::new(),
            ..red.owner.clone()
        };
        assert!(store.list_tokens(&nobody).await.unwrap().is_empty(), "{db}");
        assert!(
            store.list_audit(&nobody, 500).await.unwrap().is_empty(),
            "{db}"
        );
        assert!(
            store
                .list_operators(Some(&nobody))
                .await
                .unwrap()
                .is_empty(),
            "{db}"
        );
        let everyone = store.list_operators(None).await.unwrap();
        assert!(everyone.len() >= 2, "{db}: the server's own command line");
        store.revoke_token(&red.token_id, &red.owner).await.unwrap();
        assert!(
            store
                .verify_bearer_token(&red.ingest_hash)
                .await
                .unwrap()
                .is_none(),
            "{db}: own token revoked"
        );
    }
}

#[tokio::test]
async fn a_failed_sign_in_is_shown_to_the_team_it_aimed_at() {
    let failed = |handle: &str| NewAuditEntry {
        actor_type: "operator".into(),
        actor_id: "unknown".into(),
        actor_handle: handle.into(),
        action: "auth.login".into(),
        target_type: None,
        target_id: None,
        outcome: "deny_auth".into(),
        detail_json: "{}".into(),
    };
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let nobody = format!("ghost{}", &red.owner.actor_handle[3..]);
        if db == "sqlite" {
            store.append_audit(failed(&nobody)).await.unwrap();
            let seen = store.list_audit(&red.owner, 500).await.unwrap();
            assert!(
                seen.iter().any(|a| a.actor_handle == nobody),
                "the only team on a server sees every attempt"
            );
        }
        let blue = Team::new(&store, "blue").await;
        store
            .append_audit(failed(&red.owner.actor_handle))
            .await
            .unwrap();
        for (team, expected) in [(&red, 1), (&blue, 0)] {
            let seen = store.list_audit(&team.owner, 500).await.unwrap();
            let hits = seen
                .iter()
                .filter(|a| a.outcome == "deny_auth" && a.actor_handle == red.owner.actor_handle)
                .count();
            assert_eq!(hits, expected, "{db}");
            assert!(!seen.iter().any(|a| a.actor_handle == nobody), "{db}");
        }
    }
}

#[test]
fn password_hashes_never_leave_the_server() {
    let op = OperatorRecord {
        operator_id: "op_1".into(),
        handle: "ann".into(),
        password_hash: "$argon2id$made-up".into(),
        role: OperatorRole::Owner,
        created_at: String::new(),
        disabled_at: None,
        team_ids: Vec::new(),
    };
    let json = serde_json::to_string(&op).unwrap();
    assert!(json.contains("ann"));
    assert!(!json.contains("argon2id"), "{json}");
}

const TEAM_SCOPED: &[&str] = &[
    "list_sessions",
    "session_counts",
    "families",
    "get_session_detail",
    "get_session_page",
    "top_failures",
    "archive_stats",
    "list_tokens",
    "list_operators",
    "list_audit",
    "revoke_token",
];

const NOT_TEAM_DATA: &[(&str, &str)] = &[
    (
        "revoke_tokens_made_in_other_names",
        "run by the server itself when it starts",
    ),
    ("ensure_team", "run by whoever administers the server"),
    ("list_teams", "run by whoever administers the server"),
    ("create_operator", "run by whoever administers the server"),
    (
        "reset_operator_password",
        "run by whoever administers the server",
    ),
    ("disable_operator", "run by whoever administers the server"),
    ("enable_operator", "run by whoever administers the server"),
    ("compact", "run by whoever administers the server"),
    ("diagnostics", "counts for the whole server, no content"),
    ("health_check", "no data"),
    (
        "find_operator_by_handle",
        "sign-in, before there is a caller",
    ),
    (
        "create_operator_session",
        "sign-in, before there is a caller",
    ),
    ("verify_operator_session", "decides who the caller is"),
    ("verify_bearer_token", "decides who the caller is"),
    ("find_stopped_token", "needs the secret of that token"),
    (
        "revoke_operator_session",
        "needs the secret of that session",
    ),
    ("insert_token", "the server passes the caller's own team"),
    ("ingest_batch", "the team comes from the token"),
    ("append_audit", "write only"),
];

#[test]
fn every_store_method_is_checked_for_team_isolation_or_exempt() {
    let source = include_str!("../src/lib.rs");
    let body = source.split_once("pub trait ArchiveStore").unwrap().1;
    let body = body.split_once("\n}\n").unwrap().0;
    let mut methods: Vec<&str> = body
        .split("async fn ")
        .skip(1)
        .map(|m| m.split_once('(').unwrap().0)
        .collect();
    methods.sort_unstable();
    let mut known: Vec<&str> = TEAM_SCOPED.to_vec();
    known.extend(NOT_TEAM_DATA.iter().map(|(name, _)| *name));
    known.sort_unstable();
    assert_eq!(
        methods, known,
        "a new method belongs in TEAM_SCOPED, with a check in the two-team tests, or in NOT_TEAM_DATA with the reason"
    );
}

#[tokio::test]
async fn a_limited_token_cannot_give_an_older_session_its_repository() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let handle = red.owner.actor_handle.clone();
        let only_web = [web.to_string()];
        let (_, limited) = red
            .token(&handle, TokenScope::Ingest, Some(&only_web))
            .await;
        let (loose, stub, other, own) = (uid("loose"), uid("stub"), uid("api"), uid("web"));
        for (ses, repo) in [(&loose, None), (&other, Some(api)), (&own, Some(web))] {
            let mut first = upsert(ses, repo);
            first.git_branch = Some("before".into());
            let first = batch(vec![first], vec![failed_call(ses, 1, "Bash")]);
            store
                .ingest_batch(&red.ingest_hash, &new_ulid(), &first)
                .await
                .unwrap();
        }
        let events_only = batch(vec![], vec![failed_call(&stub, 1, "Bash")]);
        store
            .ingest_batch(&red.ingest_hash, &new_ulid(), &events_only)
            .await
            .unwrap();

        for ses in [&loose, &stub, &other] {
            for events in [vec![], vec![failed_call(ses, 2, "Edit")]] {
                let mut claim = upsert(ses, Some(web));
                claim.git_branch = Some("taken".into());
                let fresh = uid("fresh");
                let claim = batch(vec![upsert(&fresh, Some(web)), claim], events);
                let sent = store.ingest_batch(&limited, &new_ulid(), &claim).await;
                assert!(
                    matches!(sent, Err(StoreError::Forbidden(_))),
                    "{db}: {ses} {sent:?}"
                );
                assert!(
                    matches!(
                        store
                            .get_session_detail(&red.owner, &fresh, true, 10, 0)
                            .await,
                        Err(StoreError::NotFound(_))
                    ),
                    "{db}: a refused upload stores nothing"
                );
            }
        }
        let list = store
            .list_sessions(&red.owner, &everything())
            .await
            .unwrap();
        assert_eq!(list.len(), 4, "{db}: no second copy");
        for (ses, repo, branch) in [
            (&loose, None, Some("before")),
            (&stub, None, None),
            (&other, Some(api), Some("before")),
        ] {
            let kept = list.iter().find(|s| s.session_uid == *ses).unwrap();
            assert_eq!(kept.repo_slug.as_deref(), repo, "{db}");
            assert_eq!(kept.git_branch.as_deref(), branch, "{db}");
        }

        let more = batch(
            vec![upsert(&own, Some(web))],
            vec![failed_call(&own, 2, "Edit")],
        );
        let sent = store.ingest_batch(&limited, &new_ulid(), &more).await;
        assert_eq!(sent.unwrap().accepted, 1, "{db}: its own repository");
        let named = batch(vec![upsert(&loose, Some(web))], vec![]);
        store
            .ingest_batch(&red.ingest_hash, &new_ulid(), &named)
            .await
            .unwrap();
        let list = store
            .list_sessions(&red.owner, &everything())
            .await
            .unwrap();
        let named = list.iter().find(|s| s.session_uid == loose).unwrap();
        assert_eq!(named.repo_slug.as_deref(), Some(web), "{db}: no limit");
    }
}

#[tokio::test]
async fn disabling_someone_leaves_the_same_name_in_another_team_alone() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let frank = format!("frank{}", &red.owner.actor_handle[3..]);
        let mut made = Vec::new();
        for team in [&red, &blue] {
            let (_, own) = team.token(&frank, TokenScope::Admin, None).await;
            let as_frank = store.verify_bearer_token(&own).await.unwrap().unwrap();
            let (_, for_helper) = make(&store, team, &as_frank, "helper", TokenScope::Ingest)
                .await
                .unwrap();
            made.push((own, for_helper));
        }
        let works = async |hash: &[u8]| store.verify_bearer_token(hash).await.unwrap().is_some();

        for others_too in [false, true] {
            let unclear = store
                .disable_operator(&frank, None, others_too, &red.owner)
                .await;
            let Err(StoreError::Conflict(why)) = unclear else {
                panic!("{db}: two people have this name: {unclear:?}");
            };
            for team in [&red, &blue] {
                assert!(why.contains(&team.owner.actor_handle), "{db}: {why}");
            }
        }
        for (own, for_helper) in &made {
            assert!(works(own).await && works(for_helper).await, "{db}: unclear");
        }

        let only_red = Some(red.team_id.as_str());
        let done = store
            .disable_operator(&frank, only_red, false, &red.owner)
            .await
            .unwrap();
        assert_eq!((done.had_login, done.tokens_revoked), (false, 1), "{db}");
        assert_eq!(done.made_for_others.len(), 1, "{db}: only their own team");
        assert_eq!(done.made_for_others[0].team_id, red.team_id, "{db}");
        assert_eq!(
            done.same_name_in,
            [blue.owner.actor_handle.as_str()],
            "{db}: said out loud"
        );
        let done = store
            .disable_operator(&frank, only_red, true, &red.owner)
            .await
            .unwrap();
        assert_eq!(done.made_for_others.len(), 1, "{db}");
        assert!(!works(&made[0].0).await && !works(&made[0].1).await, "{db}");
        assert!(works(&made[1].0).await && works(&made[1].1).await, "{db}");
    }
}

#[tokio::test]
async fn a_login_is_disabled_only_with_its_own_team() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let name = red.owner.actor_handle.clone();
        let (_, in_blue) = blue.token(&name, TokenScope::Read, None).await;
        let secret = new_ulid();
        let login = store.find_operator_by_handle(&name).await.unwrap().unwrap();
        store
            .create_operator_session(
                &login,
                secret.as_bytes(),
                Utc::now() + chrono::Duration::hours(1),
                "127.0.0.0",
            )
            .await
            .unwrap();
        let signed_in = async || {
            store
                .verify_operator_session(secret.as_bytes())
                .await
                .unwrap()
                .is_some()
        };

        let elsewhere = Team::new(&store, "green").await;
        assert!(
            matches!(
                store
                    .disable_operator(&name, Some(&elsewhere.team_id), true, &red.owner)
                    .await,
                Err(StoreError::NotFound(_))
            ),
            "{db}: nobody with this name there"
        );
        let done = store
            .disable_operator(&name, Some(&blue.team_id), true, &blue.owner)
            .await
            .unwrap();
        assert_eq!((done.had_login, done.tokens_revoked), (false, 1), "{db}");
        assert!(signed_in().await, "{db}: the login belongs to red");
        let own = store.verify_bearer_token(&red.ingest_hash).await.unwrap();
        assert!(own.is_some(), "{db}: red's token");

        let done = store
            .disable_operator(&name, Some(&red.team_id), false, &red.owner)
            .await
            .unwrap();
        assert_eq!((done.had_login, done.tokens_revoked), (true, 1), "{db}");
        assert!(!signed_in().await, "{db}");
        assert!(
            store.verify_bearer_token(&in_blue).await.unwrap().is_none(),
            "{db}"
        );
    }
}

#[tokio::test]
async fn nobody_makes_a_token_for_a_disabled_person() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let tag = red.owner.actor_handle[3..].to_string();
        let (dave, erin) = (format!("dave{tag}"), format!("erin{tag}"));
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        store
            .create_operator(&dave, &phc, OperatorRole::Member, &red.team_id)
            .await
            .unwrap();
        red.token(&erin, TokenScope::Ingest, None).await;
        let mut system = red.owner.clone();
        system.actor_type = "system".into();
        for name in [&dave, &erin] {
            store
                .disable_operator(name, None, false, &system)
                .await
                .unwrap();
        }
        for name in [&dave, &erin] {
            for maker in [&red.owner, &system] {
                for scope in [TokenScope::Ingest, TokenScope::Read] {
                    let shout = name.to_ascii_uppercase();
                    let made = make(&store, &red, maker, &shout, scope).await;
                    let Err(StoreError::Conflict(why)) = made else {
                        panic!("{db}: {name} is disabled");
                    };
                    assert!(why.contains(&format!("@{name} is disabled")), "{db}: {why}");
                }
            }
            make(&store, &blue, &blue.owner, name, TokenScope::Read)
                .await
                .unwrap();
        }
        store
            .create_operator(&erin, &phc, OperatorRole::Member, &red.team_id)
            .await
            .unwrap();
        make(&store, &red, &red.owner, &erin, TokenScope::Read)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_token_made_while_its_person_is_disabled_does_not_work() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        for round in 0..20 {
            let name = format!("gone{round}{}", &red.owner.actor_handle[3..]);
            red.token(&name, TokenScope::Read, None).await;
            let (made, done) = tokio::join!(
                make(&store, &red, &red.owner, &name, TokenScope::Read),
                store.disable_operator(&name, None, false, &red.owner)
            );
            done.unwrap();
            if let Ok((_, hash)) = made {
                let left = store.verify_bearer_token(&hash).await.unwrap();
                assert!(left.is_none(), "{db}: round {round}");
            }
        }
    }
}

#[tokio::test]
async fn a_limited_admin_token_revokes_only_inside_its_repository() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let only_web = [web.to_string()];
        let (_, admin) = red.token("ops", TokenScope::Admin, Some(&only_web)).await;
        let admin = store.verify_bearer_token(&admin).await.unwrap().unwrap();
        let limits: [Option<&[String]>; 4] = [
            None,
            Some(&[api.to_string()]),
            Some(&[web.to_string(), api.to_string()]),
            Some(&[]),
        ];
        for limit in limits {
            let (id, hash) = red.token("bob", TokenScope::Read, limit).await;
            let refused = store.revoke_token(&id, &admin).await;
            assert!(
                matches!(refused, Err(StoreError::Forbidden(_))),
                "{db}: {limit:?} {refused:?}"
            );
            let still = store.verify_bearer_token(&hash).await.unwrap();
            assert!(still.is_some(), "{db}: {limit:?}");
        }
        let (id, hash) = red.token("bob", TokenScope::Read, Some(&only_web)).await;
        store.revoke_token(&id, &admin).await.unwrap();
        assert!(
            store.verify_bearer_token(&hash).await.unwrap().is_none(),
            "{db}"
        );
    }
}

#[tokio::test]
async fn enabling_undoes_a_disable_for_that_person_only() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let blue = Team::new(&store, "blue").await;
        let name = red.owner.actor_handle.clone();
        let erin = format!("erin{}", &name[3..]);
        blue.token(&name, TokenScope::Read, None).await;
        for team in [&red, &blue] {
            team.token(&erin, TokenScope::Read, None).await;
        }
        let (in_red, in_blue) = (Some(red.team_id.as_str()), Some(blue.team_id.as_str()));
        for who in [&name, &erin] {
            let refused = async |team| {
                let tried = store.enable_operator(who, team, &red.owner).await;
                assert!(
                    matches!(tried, Err(StoreError::Conflict(_))),
                    "{db}: {tried:?}"
                );
            };
            refused(in_red).await;
            for team in [in_red, in_blue] {
                store
                    .disable_operator(who, team, false, &red.owner)
                    .await
                    .unwrap();
            }
            refused(None).await;
            let done = store
                .enable_operator(who, in_red, &red.owner)
                .await
                .unwrap();
            assert_eq!(done.has_login, *who == name, "{db}");
            assert_eq!(done.team_ids, [red.team_id.as_str()], "{db}");
            refused(in_red).await;
            make(&store, &red, &red.owner, who, TokenScope::Read)
                .await
                .unwrap();
            let other = make(&store, &blue, &blue.owner, who, TokenScope::Read).await;
            assert!(matches!(other, Err(StoreError::Conflict(_))), "{db}: blue");
        }
        let login = store.find_operator_by_handle(&name).await.unwrap().unwrap();
        assert_eq!(login.disabled_at, None, "{db}");
        let old = store.verify_bearer_token(&red.ingest_hash).await.unwrap();
        assert!(old.is_none(), "{db}: old tokens stay revoked");
        store
            .disable_operator(&erin, in_red, false, &red.owner)
            .await
            .unwrap();
        let again = make(&store, &red, &red.owner, &erin, TokenScope::Read).await;
        assert!(matches!(again, Err(StoreError::Conflict(_))), "{db}: again");
        let nobody = store.enable_operator("nobody-here", None, &red.owner).await;
        assert!(matches!(nobody, Err(StoreError::NotFound(_))), "{db}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_a_disabled_person_is_making_right_then_are_found() {
    for (db, store) in stores().await {
        for round in 0..6 {
            let eve = Team::new(&store, "eve").await;
            let name = eve.owner.actor_handle.clone();
            let mut system = eve.owner.clone();
            system.actor_type = "system".into();
            let (_, helper) = eve.token("helper", TokenScope::Admin, None).await;
            let helper = store.verify_bearer_token(&helper).await.unwrap().unwrap();
            let eve = Arc::new(eve);
            let makers: Vec<_> = (0..8)
                .map(|n| {
                    let (store, eve, helper) =
                        (Arc::clone(&store), Arc::clone(&eve), helper.clone());
                    tokio::spawn(async move {
                        let mut made = Vec::new();
                        let maker = if n % 2 == 0 { &eve.owner } else { &helper };
                        for _ in 0..400 {
                            match make(&store, &eve, maker, "helper", TokenScope::Ingest).await {
                                Ok(token) => made.push(token),
                                Err(StoreError::Unauthorized(_)) => break,
                                Err(e) => panic!("{e}"),
                            }
                        }
                        made
                    })
                })
                .collect();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let stop_all = round % 2 == 0;
            let done = store
                .disable_operator(&name, None, stop_all, &system)
                .await
                .unwrap();
            if !stop_all {
                let last = store.disable_operator(&name, None, true, &system).await;
                assert!(last.unwrap().made_for_others.len() > 1, "{db}");
            }
            for (n, maker) in makers.into_iter().enumerate() {
                for (id, hash) in maker.await.unwrap() {
                    let left = store.verify_bearer_token(&hash).await.unwrap();
                    assert!(left.is_none(), "{db}: round {round} still works");
                    let listed = done.made_for_others.iter().any(|t| t.token_id == id);
                    assert!(listed || (!stop_all && n % 2 == 1), "{db}: {id} not listed");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_sqlite_server_cannot_keep_someone_from_being_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.db");
    let server: Arc<dyn ArchiveStore> = Arc::new(SqliteStore::open(&path).unwrap());
    let red = Arc::new(Team::new(&server, "red").await);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let busy: Vec<_> = (0..8)
        .map(|_| {
            let (server, red, stop) = (Arc::clone(&server), Arc::clone(&red), Arc::clone(&stop));
            tokio::spawn(async move {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    make(&server, &red, &red.owner, "bob", TokenScope::Ingest)
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    let mut slowest = std::time::Duration::ZERO;
    let mut failed = Vec::new();
    for n in 0..12 {
        let name = format!("gone{n}");
        red.token(&name, TokenScope::Read, None).await;
        let command = SqliteStore::open(&path).unwrap();
        let start = std::time::Instant::now();
        let done = command
            .disable_operator(&name, None, false, &red.owner)
            .await;
        slowest = slowest.max(start.elapsed());
        if let Err(e) = done {
            failed.push(e.to_string());
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for one in busy {
        one.await.unwrap();
    }
    assert!(failed.is_empty(), "{failed:?}");
    assert!(slowest < std::time::Duration::from_secs(3), "{slowest:?}");
}

#[tokio::test]
async fn a_sign_in_that_overlaps_a_disable_or_a_new_password_does_not_count() {
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let name = red.owner.actor_handle.clone();
        let in_an_hour = Utc::now() + chrono::Duration::hours(1);
        for reset in [false, true] {
            let checked = store.find_operator_by_handle(&name).await.unwrap().unwrap();
            if reset {
                store
                    .reset_operator_password(&name, "another-hash", &red.owner)
                    .await
                    .unwrap();
            } else {
                store
                    .disable_operator(&name, None, false, &red.owner)
                    .await
                    .unwrap();
            }
            let secret = new_ulid();
            let late = store
                .create_operator_session(&checked, secret.as_bytes(), in_an_hour, "127.0.0.0")
                .await;
            assert!(
                matches!(late, Err(StoreError::Unauthorized(_))),
                "{db}: {late:?}"
            );
            if !reset {
                store
                    .enable_operator(&name, None, &red.owner)
                    .await
                    .unwrap();
            }
            let alive = store
                .verify_operator_session(secret.as_bytes())
                .await
                .unwrap();
            assert!(alive.is_none(), "{db}");
        }
    }
}

fn as_sent(uid: &str, repo: Option<&str>) -> SessionUpsert {
    let mut session = upsert(uid, repo);
    session.visibility = None;
    session
}

fn from_client(client: &str, mut batch: BatchEnvelope) -> BatchEnvelope {
    batch.client_id = client.into();
    batch
}

async fn session_of(store: &Arc<dyn ArchiveStore>, team: &Team, id: &str) -> SessionSummary {
    let list = store.list_sessions(&team.owner, &everything()).await;
    let found = list.unwrap().into_iter().find(|s| s.session_uid == id);
    found.unwrap()
}

#[tokio::test]
async fn uploading_a_session_first_does_not_decide_who_reads_it() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let alice = format!("alice{}", &red.owner.actor_handle[3..]);
        let only_web = [web.to_string()];
        let both = [web.to_string(), api.to_string()];
        let (_, own) = red.token(&alice, TokenScope::Ingest, None).await;
        let (_, own_limited) = red.token(&alice, TokenScope::Ingest, Some(&both)).await;
        let (_, limited) = red.token(&alice, TokenScope::Ingest, Some(&only_web)).await;
        let (_, unlimited) = red.token(&alice, TokenScope::Ingest, None).await;
        let (_, web_reader) = red.token(&alice, TokenScope::Read, Some(&only_web)).await;
        let web_reader = store
            .verify_bearer_token(&web_reader)
            .await
            .unwrap()
            .unwrap();
        let (_, teammate) = red.token("bob", TokenScope::Read, None).await;
        let teammate = store.verify_bearer_token(&teammate).await.unwrap().unwrap();

        for thief in [&limited, &unlimited] {
            for (own, repo, named) in [
                (&own, None, true),
                (&own, None, false),
                (&own, Some(api), true),
                (&own_limited, Some(api), true),
            ] {
                for (with_event, events_first) in [(false, false), (true, false), (false, true)] {
                    let ses = uid("taken");
                    let mut claim = upsert(&ses, Some(web));
                    claim.visibility = Some(Visibility::Team);
                    let events = with_event.then(|| failed_call(&ses, 1, "Bash"));
                    let claim = batch(vec![claim], events.into_iter().collect());
                    store
                        .ingest_batch(thief, &new_ulid(), &from_client("cli_thief", claim))
                        .await
                        .unwrap();
                    if events_first {
                        let early = batch(vec![], vec![failed_call(&ses, 3, "Edit")]);
                        store
                            .ingest_batch(own, &new_ulid(), &from_client("cli_alice", early))
                            .await
                            .unwrap();
                    }
                    let record = named.then(|| as_sent(&ses, repo));
                    let real = batch(
                        record.into_iter().collect(),
                        vec![failed_call(&ses, 2, "Edit")],
                    );
                    store
                        .ingest_batch(own, &new_ulid(), &from_client("cli_alice", real))
                        .await
                        .unwrap();
                    let limits = (thief == &limited, own == &own_limited);
                    let what =
                        format!("{db}: {limits:?} {repo:?} {named} {with_event} {events_first}");
                    let kept = session_of(&store, &red, &ses).await;
                    if thief == &limited {
                        assert_eq!(kept.repo_slug.as_deref(), repo, "{what}");
                        let seen = store.get_session_detail(&web_reader, &ses, true, 10, 0);
                        assert!(matches!(seen.await, Err(StoreError::NotFound(_))), "{what}");
                        let again = batch(vec![upsert(&ses, Some(web))], vec![]);
                        let again = from_client("cli_thief", again);
                        let again = store.ingest_batch(thief, &new_ulid(), &again).await;
                        assert!(matches!(again, Err(StoreError::Forbidden(_))), "{what}");
                    }
                    assert_eq!(kept.visibility, Visibility::Private, "{what}");
                    let seen = store.get_session_detail(&teammate, &ses, true, 10, 0);
                    assert!(matches!(seen.await, Err(StoreError::NotFound(_))), "{what}");
                }
            }
        }
    }
}

#[tokio::test]
async fn an_upload_that_moves_a_session_to_another_repo_makes_it_private() {
    let (api, web) = ("github.com/acme/api", "github.com/acme/web");
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let handle = red.owner.actor_handle.clone();
        let only_api = [api.to_string()];
        let (_, limited) = red
            .token(&handle, TokenScope::Ingest, Some(&only_api))
            .await;
        let ses = uid("moved");
        let steps = [
            ("cli_one", &limited, api, api, Visibility::Team),
            ("cli_two", &limited, api, api, Visibility::Team),
            ("cli_three", &red.ingest_hash, web, web, Visibility::Private),
            ("cli_four", &red.ingest_hash, api, web, Visibility::Private),
        ];
        for (n, (client, token, sent, repo, visibility)) in (1..).zip(steps) {
            let next = batch(
                vec![as_sent(&ses, Some(sent))],
                vec![failed_call(&ses, n, "Bash")],
            );
            store
                .ingest_batch(token, &new_ulid(), &from_client(client, next))
                .await
                .unwrap();
            let kept = session_of(&store, &red, &ses).await;
            assert_eq!(kept.repo_slug.as_deref(), Some(repo), "{db}: step {n}");
            assert_eq!(kept.visibility, visibility, "{db}: step {n}");
        }
    }
}

#[tokio::test]
async fn a_new_token_or_a_second_computer_leaves_a_session_as_it_was() {
    let web = "github.com/acme/web";
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let handle = red.owner.actor_handle.clone();
        let only_web = [web.to_string()];
        let (_, newer) = red.token(&handle, TokenScope::Ingest, None).await;
        let (_, limited) = red
            .token(&handle, TokenScope::Ingest, Some(&only_web))
            .await;
        let ses = uid("mine");
        let steps = [
            ("cli_one", &red.ingest_hash, Some(web)),
            ("cli_one", &red.ingest_hash, None),
            ("cli_one", &newer, None),
            ("cli_two", &newer, Some(web)),
            ("cli_two", &newer, None),
            ("cli_one", &limited, Some(web)),
            ("cli_one", &newer, None),
        ];
        for (n, (client, token, repo)) in (1..).zip(steps) {
            let next = batch(
                vec![as_sent(&ses, repo)],
                vec![failed_call(&ses, n, "Bash")],
            );
            store
                .ingest_batch(token, &new_ulid(), &from_client(client, next))
                .await
                .unwrap();
            let events = batch(vec![], vec![failed_call(&ses, 100 + n, "Bash")]);
            store
                .ingest_batch(token, &new_ulid(), &from_client(client, events))
                .await
                .unwrap();
            let kept = session_of(&store, &red, &ses).await;
            assert_eq!(kept.repo_slug.as_deref(), Some(web), "{db}: step {n}");
            assert_eq!(kept.visibility, Visibility::Team, "{db}: step {n}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limited_and_an_unlimited_upload_at_the_same_moment_do_not_mix() {
    let web = "github.com/acme/web";
    for (db, store) in stores().await {
        let red = Team::new(&store, "red").await;
        let handle = red.owner.actor_handle.clone();
        let only_web = [web.to_string()];
        let (_, limited) = red
            .token(&handle, TokenScope::Ingest, Some(&only_web))
            .await;
        for round in 0..20 {
            let ses = uid("both");
            let send = |token: Vec<u8>, repo: Option<&str>, n: i64| {
                let store = Arc::clone(&store);
                let one = batch(
                    vec![as_sent(&ses, repo)],
                    vec![failed_call(&ses, n, "Bash")],
                );
                tokio::spawn(async move {
                    let sent = store.ingest_batch(&token, &new_ulid(), &one).await;
                    sent.map(drop)
                })
            };
            let first = send(limited.clone(), Some(web), 1);
            let second = send(red.ingest_hash.clone(), None, 2);
            let refused = first.await.unwrap();
            assert!(
                matches!(refused, Ok(()) | Err(StoreError::Forbidden(_))),
                "{refused:?}"
            );
            second.await.unwrap().unwrap();
            let kept = session_of(&store, &red, &ses).await;
            assert_eq!(kept.repo_slug, None, "{db}: round {round}");
            assert_eq!(kept.visibility, Visibility::Private, "{db}: round {round}");
        }
    }
}
