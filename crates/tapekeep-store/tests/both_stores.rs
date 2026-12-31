#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use tapekeep_auth::{HashParams, OperatorRole, TokenScope, hash_password_sync, mint_scoped_token};
use tapekeep_schema::{
    BatchEnvelope, EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, IngestAck,
    RedactionProof, SessionLink, SessionUpsert, ToolCallRecord, ToolStatus, UsageRecord,
    Visibility, WIRE_SCHEMA_VERSION, new_ulid,
};
use tapekeep_store::{
    ArchiveStore, CallerContext, KindCounts, NewTokenParams, PageStart, PostgresStore,
    SessionFilter, SessionKind, SessionSummary, SqliteStore, StoreError, load_family,
};

struct Bench {
    name: &'static str,
    store: Arc<dyn ArchiveStore>,
    caller: CallerContext,
    ingest_hash: Vec<u8>,
    prefix: String,
}

impl Bench {
    async fn new(name: &'static str, store: Arc<dyn ArchiveStore>) -> Self {
        let prefix = new_ulid().to_ascii_lowercase();
        let handle = format!("m{}", &prefix[prefix.len() - 12..]);
        let team = store
            .ensure_team(&handle, "Test", Visibility::Team)
            .await
            .unwrap();
        let phc =
            hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator(&handle, &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let caller = CallerContext {
            workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
            actor_type: "operator".into(),
            actor_id: op.operator_id.clone(),
            actor_handle: handle.clone(),
            role: OperatorRole::Owner,
            team_ids: vec![team.team_id.clone()],
            token_id: None,
            token_scope: None,
            allowed_repos: None,
        };
        let tok = mint_scoped_token(TokenScope::Ingest);
        store
            .insert_token(
                NewTokenParams {
                    token_id: &tok.token_id,
                    token_hash: &tok.token_hash,
                    token_prefix: &tok.prefix,
                    owner_operator_id: &op.operator_id,
                    team_id: &team.team_id,
                    actor_handle: &handle,
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &caller,
            )
            .await
            .unwrap();
        Self {
            name,
            store,
            caller,
            ingest_hash: tok.token_hash.to_vec(),
            prefix,
        }
    }

    fn uid(&self, short: &str) -> String {
        format!("{}-{short}", self.prefix)
    }

    async fn ingest(&self, sessions: Vec<SessionUpsert>, events: Vec<EventRecord>) {
        let batch = BatchEnvelope {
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
        };
        self.store
            .ingest_batch(&self.ingest_hash, &new_ulid(), &batch)
            .await
            .unwrap();
    }

    fn session(&self, short: &str, title: &str, start: i64) -> SessionUpsert {
        SessionUpsert {
            session_uid: self.uid(short),
            harness: HarnessKind::ClaudeCode,
            external_session_id: short.into(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some(title.into()),
            repo_slug: Some("github.com/acme/api".into()),
            git_branch: None,
            cwd_hash: None,
            primary_model: None,
            visibility: Some(Visibility::Team),
            title_from_tool: false,
            started_at: at(start),
        }
    }

    fn event(&self, session: &str, n: i64, text: &str) -> EventRecord {
        EventRecord {
            event_uid: self.uid(&format!("{session}-{n}")),
            session_uid: self.uid(session),
            seq_num: n,
            parent_event_uid: None,
            event_kind: EventKind::AssistantMsg,
            role: Some("assistant".into()),
            model: None,
            occurred_at: at(n),
            text_body: text.into(),
            tool_call: None,
            usage: None,
            files_touched: Vec::new(),
            redaction_count: 0,
            raw_verbatim_json: "{}".into(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        }
    }

    async fn find(&self, filter: SessionFilter) -> Vec<String> {
        self.store
            .list_sessions(&self.caller, &filter)
            .await
            .unwrap_or_else(|e| panic!("{}: {:?}: {e}", self.name, filter.query))
            .into_iter()
            .map(|s| s.external_session_id)
            .collect()
    }

    async fn search(&self, query: &str) -> Vec<String> {
        self.find(SessionFilter {
            query: Some(query.into()),
            limit: 200,
            ..SessionFilter::default()
        })
        .await
    }
}

fn tool(
    mut ev: EventRecord,
    kind: EventKind,
    id: Option<&str>,
    name: &str,
    status: ToolStatus,
) -> EventRecord {
    ev.role = Some(
        if kind == EventKind::ToolCall {
            "assistant"
        } else {
            "tool"
        }
        .into(),
    );
    ev.event_kind = kind;
    ev.tool_call = Some(ToolCallRecord {
        started_session_uid: None,
        call_id: id.map(str::to_string),
        tool_name: name.into(),
        status,
        exit_code: None,
        duration_ms: None,
        error_fingerprint: (status == ToolStatus::Error).then(|| "same".into()),
        error_summary: (status == ToolStatus::Error).then(|| "it failed".into()),
    });
    ev
}

fn reply(mut ev: EventRecord, key: &str, output_tokens: i64) -> EventRecord {
    ev.usage = Some(UsageRecord {
        dedup_key: key.into(),
        input_tokens: 100,
        output_tokens,
        cache_read_tokens: 7,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
    });
    ev
}

fn shuffle<T>(items: &mut [T], seed: &mut u64) {
    for i in (1..items.len()).rev() {
        items.swap(i, random_below(i + 1, seed));
    }
}

fn random_below(limit: usize, seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    usize::try_from((*seed >> 8) % limit as u64).unwrap()
}

// why: one plan is an order of the events and the sizes of the uploads they go out in
#[derive(Debug)]
struct Plan {
    order: Vec<usize>,
    sizes: Vec<usize>,
}

impl Plan {
    fn from_seed(events: usize, repeats: usize, largest: usize, seed: &mut u64) -> Self {
        let mut order: Vec<usize> = (0..events).collect();
        shuffle(&mut order, seed);
        let mut left = events + repeats;
        let mut sizes = Vec::new();
        while left > 0 {
            sizes.push(1 + random_below(left.min(largest), seed));
            left -= sizes[sizes.len() - 1];
        }
        Self { order, sizes }
    }

    fn any(events: usize, repeats: usize, largest: usize) -> impl Strategy<Value = Self> {
        let order = Just((0..events).collect::<Vec<_>>()).prop_shuffle();
        let sizes = prop::collection::vec(1..=largest, events + repeats);
        (order, sizes).prop_map(|(order, sizes)| Self { order, sizes })
    }

    fn uploads(&self, events: &[EventRecord], repeats: usize) -> Vec<Vec<EventRecord>> {
        let mut left: Vec<_> = self.order.iter().map(|n| events[*n].clone()).collect();
        left.extend_from_within(..repeats);
        let mut uploads = Vec::new();
        for size in &self.sizes {
            uploads.push(left.drain(..left.len().min(*size)).collect());
        }
        assert!(left.is_empty());
        uploads.retain(|part: &Vec<_>| !part.is_empty());
        uploads
    }
}

fn check_any_plan(
    cases: u32,
    plans: impl Strategy<Value = Plan>,
    check: &impl AsyncFn(&Bench, &str, &Plan),
) {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = cases;
    }
    config.failure_persistence = Some(Box::new(FileFailurePersistence::WithSource(
        "proptest-regressions",
    )));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let benches = runtime.block_on(stores());
    proptest!(config, |(plan in plans)| {
        for b in &benches {
            runtime.block_on(check(b, &new_ulid().to_ascii_lowercase(), &plan));
        }
    });
}

fn at(second: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_766_000_000 + second, 0).unwrap()
}

async fn stores() -> Vec<Bench> {
    let sqlite: Arc<dyn ArchiveStore> = Arc::new(SqliteStore::open_in_memory().unwrap());
    let mut out = vec![Bench::new("sqlite", sqlite).await];
    if let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") {
        let pg: Arc<dyn ArchiveStore> = Arc::new(PostgresStore::connect(&url).await.unwrap());
        out.push(Bench::new("postgres", pg).await);
    } else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
    }
    out
}

#[tokio::test]
async fn search_finds_file_names_paths_and_word_beginnings() {
    for b in stores().await {
        b.ingest(
            vec![
                b.session("rust", "", 1),
                b.session("web", "", 2),
                b.session("titled", "Tidy up lib.rs 100%", 3),
            ],
            vec![
                b.event(
                    "rust",
                    1,
                    "Edited crates/server/src/main.rs, then ran it. The build_all step failed.",
                ),
                b.event(
                    "web",
                    1,
                    "main menu in App.tsx; rs is not a word here. Grüße",
                ),
            ],
        )
        .await;
        for (query, expected) in [
            ("main.rs", vec!["rust"]),
            ("src/main.rs", vec!["rust"]),
            ("crates/server/src/main.rs", vec!["rust"]),
            ("MAIN.RS", vec!["rust"]),
            ("server/src", vec!["rust"]),
            ("build_all", vec!["rust"]),
            ("App.tsx", vec!["web"]),
            ("App.ts", vec!["web"]),
            ("main", vec!["web", "rust"]),
            ("the", vec!["rust"]),
            ("failed edited", vec!["rust"]),
            ("edited missing", vec![]),
            ("grüße", vec!["web"]),
            ("lib.rs", vec!["titled"]),
            ("100%", vec!["titled"]),
            ("1_0", vec![]),
            ("other.rs", vec![]),
        ] {
            assert_eq!(b.search(query).await, expected, "{}: {query}", b.name);
        }
    }
}

#[tokio::test]
async fn odd_search_input_is_never_an_error() {
    let long = "a.b/c ".repeat(5_000);
    let one_word = "x/".repeat(5_000);
    for b in stores().await {
        b.ingest(
            vec![b.session("one", "plain", 1)],
            vec![b.event("one", 1, "nothing special")],
        )
        .await;
        for query in [
            "\"",
            "\"\"\"",
            "'",
            "' OR 1=1 --",
            "*",
            "a*",
            "^",
            "(",
            ")",
            "a AND",
            "NOT",
            "NEAR(a b)",
            "text_body:foo",
            "{a b}",
            ".",
            "../..",
            "::",
            "\\",
            "%",
            "_",
            "&",
            "|",
            "!",
            "a:*",
            "<->",
            "-",
            "--",
            "e\u{301}",
            "日本語",
            "🦀",
            "½",
            "a\"b\"c",
            &long,
            &one_word,
        ] {
            b.search(query).await;
        }
        assert!(b.search("' OR 1=1 --").await.is_empty(), "{}", b.name);
        assert!(b.search("::").await.is_empty(), "{}", b.name);
    }
}

#[tokio::test]
async fn using_a_token_updates_its_last_used_date() {
    for b in stores().await {
        let last_used = || async {
            let tokens = b.store.list_tokens(&b.caller).await.unwrap();
            assert_eq!(tokens.len(), 1, "{}", b.name);
            tokens[0].last_used_at.clone()
        };
        assert_eq!(last_used().await, None, "{}", b.name);
        b.ingest(vec![b.session("one", "", 1)], vec![]).await;
        let after_upload = last_used().await;
        assert!(after_upload.is_some(), "{}", b.name);
        let caller = b.store.verify_bearer_token(&b.ingest_hash).await.unwrap();
        assert!(caller.is_some(), "{}", b.name);
        assert_eq!(last_used().await, after_upload, "{}", b.name);
    }
    for b in stores().await {
        b.store.verify_bearer_token(&b.ingest_hash).await.unwrap();
        let tokens = b.store.list_tokens(&b.caller).await.unwrap();
        assert!(tokens[0].last_used_at.is_some(), "{}", b.name);
    }
}

fn upload_of(sessions: Vec<SessionUpsert>, events: Vec<EventRecord>) -> BatchEnvelope {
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

async fn at_once(b: &Arc<Bench>, uploads: Vec<(String, BatchEnvelope)>) -> Vec<IngestAck> {
    let start = Arc::new(tokio::sync::Barrier::new(uploads.len()));
    let running: Vec<_> = uploads
        .into_iter()
        .map(|(key, upload)| {
            let (b, start) = (Arc::clone(b), Arc::clone(&start));
            tokio::spawn(async move {
                start.wait().await;
                b.store.ingest_batch(&b.ingest_hash, &key, &upload).await
            })
        })
        .collect();
    let mut acks = Vec::new();
    for upload in running {
        acks.push(upload.await.unwrap().unwrap());
    }
    acks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_over_the_same_sessions_in_any_order_do_not_block_each_other() {
    for b in stores().await {
        let b = Arc::new(b);
        for round in 0..15 {
            let names: Vec<String> = (0..6).map(|n| format!("cross{round}-{n}")).collect();
            let uploads = (0..6)
                .map(|n: usize| {
                    let mut order = names.clone();
                    order.rotate_left(n);
                    if n % 2 == 1 {
                        order.reverse();
                    }
                    let named = order.iter().take(n).map(|s| b.session(s, "", 1)).collect();
                    let events = order.iter().map(|s| b.event(s, 1, "crossing")).collect();
                    (new_ulid(), upload_of(named, events))
                })
                .collect();
            let acks = at_once(&b, uploads).await;
            assert_eq!(acks.iter().map(|a| a.accepted).sum::<u64>(), 6);
            assert_eq!(acks.iter().map(|a| a.deduplicated).sum::<u64>(), 30);
        }
        assert_eq!(b.search("crossing").await.len(), 90, "{}", b.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_upload_sent_several_times_at_once_is_stored_once() {
    for b in stores().await {
        let b = Arc::new(b);
        for round in 0..15 {
            let s = format!("twice{round}");
            let events = (0..5).map(|n| b.event(&s, n, "again")).collect();
            let one = (new_ulid(), upload_of(vec![b.session(&s, "", 1)], events));
            let acks = at_once(&b, vec![one; 5]).await;
            let first: Vec<_> = acks.iter().filter(|a| !a.batch_replayed).collect();
            assert_eq!(first.len(), 1, "{}", b.name);
            assert_eq!(first[0].accepted, 5, "{}", b.name);
            let mut repeats = acks.iter().filter(|a| a.batch_replayed);
            assert!(repeats.all(|a| a.accepted == 0 && a.deduplicated == 5));
        }
        let filter = SessionFilter {
            limit: 50,
            ..Default::default()
        };
        let sessions = b.store.list_sessions(&b.caller, &filter).await.unwrap();
        assert_eq!(sessions.len(), 15, "{}", b.name);
        assert!(sessions.iter().all(|s| s.event_count == 5), "{}", b.name);
    }
}

async fn uids_of(
    b: &Bench,
    session: &str,
    limit: u32,
    start: PageStart<'_>,
) -> Result<Vec<String>, StoreError> {
    let page = b
        .store
        .get_session_page(&b.caller, session, false, limit, start)
        .await?;
    Ok(page.events.into_iter().map(|e| e.event_uid).collect())
}

#[tokio::test]
async fn a_session_read_page_by_page_from_the_last_event_is_whole() {
    for b in stores().await {
        let mut events: Vec<_> = (0..60).map(|n| b.event("long", n, "step")).collect();
        for (n, ev) in events.iter_mut().enumerate() {
            // why: some tools number several events alike, so time and id decide the order
            ev.seq_num = i64::try_from(n / 7).unwrap();
            ev.occurred_at = at(i64::try_from(n / 3).unwrap());
        }
        shuffle(&mut events, &mut 11);
        b.ingest(
            vec![b.session("long", "", 1), b.session("other", "", 1)],
            events,
        )
        .await;
        b.ingest(vec![], vec![b.event("other", 1, "elsewhere")])
            .await;

        let long = b.uid("long");
        let whole = uids_of(&b, &long, 500, PageStart::Offset(0)).await.unwrap();
        assert_eq!(whole.len(), 60, "{}", b.name);
        for size in [1, 7, 10, 60] {
            let mut read = Vec::new();
            loop {
                let start = read
                    .last()
                    .map_or(PageStart::Offset(0), |u: &String| PageStart::After(u));
                let more = uids_of(&b, &long, size, start).await.unwrap();
                if more.is_empty() {
                    break;
                }
                read.extend(more);
            }
            assert_eq!(read, whole, "{} {size}", b.name);
        }
        for unknown in [b.uid("other-1"), "nothing".into(), String::new()] {
            let refused = uids_of(&b, &long, 10, PageStart::After(&unknown)).await;
            assert!(
                matches!(refused, Err(StoreError::NotFound(_))),
                "{} {unknown}",
                b.name
            );
        }
    }
}

#[tokio::test]
async fn a_sub_agent_finds_its_chat_and_its_call_in_any_order() {
    for b in &stores().await {
        for (n, child_first) in [(1, true), (2, false)] {
            for child_names_parent in [true, false] {
                let name = |s: &str| format!("{s}-{n}-{child_names_parent}");
                let (chat, agent) = (name("chat"), name("agent"));
                let mut child = b.session(&agent, "look around", 2);
                if child_names_parent {
                    child.parent_session_uid = Some(b.uid(&chat));
                }
                let mut start = tool(
                    b.event(&chat, 1, "start"),
                    EventKind::ToolCall,
                    Some("c1"),
                    "spawn",
                    ToolStatus::Ok,
                );
                let mut done = start.clone();
                done.event_uid = b.uid(&format!("{chat}-2"));
                done.seq_num = 2;
                done.event_kind = EventKind::Meta;
                start.tool_call.as_mut().unwrap().started_session_uid = None;
                done.tool_call.as_mut().unwrap().started_session_uid = Some(b.uid(&agent));
                let mut uploads = vec![
                    (vec![child.clone()], vec![]),
                    (vec![b.session(&chat, "plan", 1)], vec![start, done]),
                ];
                if !child_first {
                    uploads.reverse();
                }
                uploads.push((vec![child], vec![]));
                for (sessions, events) in uploads {
                    b.ingest(sessions, events).await;
                }
                let of = |uid: String| async move {
                    let seen = b.store.get_session_detail(&b.caller, &uid, false, 10, 0);
                    seen.await.unwrap()
                };
                let what = format!("{}: {n} {child_names_parent}", b.name);
                let seen = of(b.uid(&agent)).await.session;
                assert_eq!(seen.parent_session_uid, Some(b.uid(&chat)), "{what}");
                assert_eq!(seen.parent_link, Some(SessionLink::SubAgent), "{what}");
                assert_eq!(seen.parent_call_id.as_deref(), Some("c1"), "{what}");
                let parent = of(b.uid(&chat)).await;
                let started: Vec<_> = parent
                    .events
                    .iter()
                    .map(|e| e.started_session_uid.clone())
                    .collect();
                assert_eq!(started, [Some(b.uid(&agent)), None], "{what}");
                assert_eq!(parent.session.tool_call_count, 1, "{what}");
            }
        }
    }
}

#[tokio::test]
async fn a_call_that_names_its_sub_agent_only_when_it_ends_is_linked_too() {
    for b in &stores().await {
        let call = |status| {
            let ev = b.event("chat", 1, "start");
            tool(ev, EventKind::ToolCall, Some("c1"), "task", status)
        };
        let mut agent = b.session("agent", "look around", 2);
        agent.parent_session_uid = Some(b.uid("chat"));
        let chat = b.session("chat", "plan", 1);
        b.ingest(vec![chat, agent], vec![call(ToolStatus::Unknown)])
            .await;
        for _ in 0..2 {
            let mut ended = call(ToolStatus::Ok);
            ended.tool_call.as_mut().unwrap().started_session_uid = Some(b.uid("agent"));
            b.ingest(vec![], vec![ended]).await;
        }
        let detail = |short: &str| {
            let uid = b.uid(short);
            async move {
                let read = b.store.get_session_detail(&b.caller, &uid, false, 10, 0);
                read.await.unwrap()
            }
        };
        let started = detail("chat").await.events[0].started_session_uid.clone();
        assert_eq!(started, Some(b.uid("agent")), "{}", b.name);
        let call_id = detail("agent").await.session.parent_call_id;
        assert_eq!(call_id.as_deref(), Some("c1"), "{}", b.name);
    }
}

#[tokio::test]
async fn forks_stay_apart_and_a_circle_of_parents_ends_and_is_listed() {
    for b in &stores().await {
        let child = |short: &str, parent: &str, link| SessionUpsert {
            parent_session_uid: Some(b.uid(parent)),
            parent_link: Some(link),
            ..b.session(short, short, 2)
        };
        let (agent, fork) = (SessionLink::SubAgent, SessionLink::Fork);
        b.ingest(
            vec![
                b.session("chat", "chat", 1),
                child("agent", "chat", agent),
                child("fork", "chat", fork),
                child("agent-of-fork", "fork", agent),
                child("a", "b", agent),
                child("b", "a", agent),
                child("self", "self", agent),
            ],
            vec![],
        )
        .await;
        let family = |short: &str| {
            let uid = b.uid(short);
            async move {
                let f = load_family(b.store.as_ref(), &b.caller, &uid, 200)
                    .await
                    .unwrap();
                let agents = f.sub_agents.iter().map(|s| s.session.title.clone());
                (
                    f.parents.into_iter().map(|p| p.title).collect::<Vec<_>>(),
                    agents.collect::<Vec<_>>(),
                    f.forks.into_iter().map(|s| s.title).collect::<Vec<_>>(),
                )
            }
        };
        let filter = SessionFilter {
            kind: SessionKind::Main,
            limit: 50,
            ..SessionFilter::default()
        };
        let rows = b.store.list_sessions(&b.caller, &filter).await.unwrap();
        let mut rows: Vec<_> = rows.into_iter().map(|s| s.title).collect();
        rows.sort();
        assert_eq!(rows, ["a", "b", "chat", "fork", "self"], "{}", b.name);
        let counts = b.store.session_counts(&b.caller, None).await.unwrap();
        let counts = (counts.main.total, counts.sub_agents.total);
        assert_eq!(counts, (5, 2), "{}: counts fit the list", b.name);
        let names = |list: &[&str]| list.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        for (of, parents, agents, forks) in [
            ("chat", &[][..], &["agent"][..], &["fork"][..]),
            ("fork", &[], &["agent-of-fork"], &[]),
            ("agent-of-fork", &["fork"], &[], &[]),
            ("a", &["b"], &["b"], &[]),
            ("self", &[], &[], &[]),
        ] {
            let wanted = (names(parents), names(agents), names(forks));
            assert_eq!(family(of).await, wanted, "{}: {of}", b.name);
        }

        let mut again = b.session("fork", "fork", 2);
        b.ingest(vec![again.clone()], vec![]).await;
        again.parent_session_uid = Some(b.uid("chat"));
        b.ingest(vec![again], vec![]).await;
        assert_eq!(family("chat").await.2, ["fork"], "{}: kept", b.name);
    }
}

#[tokio::test]
async fn main_sessions_and_sub_agents_are_listed_and_counted_apart() {
    for b in stores().await {
        let child = |short: &str, start: i64, parent: &str| {
            let mut s = b.session(short, "", start);
            s.parent_session_uid = Some(b.uid(parent));
            s
        };
        let mut other_repo = child("agent-web", 3, "main");
        other_repo.repo_slug = Some("github.com/acme/web".into());
        let mut no_repo = child("agent-no-repo", 4, "main");
        no_repo.repo_slug = None;
        let mut fork = child("pi-fork", 5, "pi");
        fork.harness = HarnessKind::Pi;
        let mut hidden = child("agent-private", 6, "main");
        hidden.visibility = Some(Visibility::Private);
        let failed = tool(
            b.event("agent-api", 1, "the needle is here"),
            EventKind::ToolResult,
            Some("c1"),
            "Bash",
            ToolStatus::Error,
        );
        b.ingest(
            vec![
                b.session("main", "plan", 1),
                child("agent-api", 2, "main"),
                other_repo,
                no_repo,
                fork,
                hidden,
            ],
            vec![failed],
        )
        .await;

        let of_kind = |kind, query: Option<&str>| {
            b.find(SessionFilter {
                kind,
                query: query.map(str::to_string),
                limit: 200,
                ..SessionFilter::default()
            })
        };
        assert_eq!(
            of_kind(SessionKind::Main, None).await,
            ["pi-fork", "main"],
            "{}",
            b.name
        );
        assert_eq!(
            of_kind(SessionKind::SubAgent, None).await,
            ["agent-private", "agent-no-repo", "agent-web", "agent-api"],
            "{}",
            b.name
        );
        assert_eq!(of_kind(SessionKind::Any, None).await.len(), 6, "{}", b.name);
        for kind in [SessionKind::Any, SessionKind::SubAgent] {
            assert_eq!(
                of_kind(kind, Some("needle")).await,
                ["agent-api"],
                "{}",
                b.name
            );
        }
        assert!(
            of_kind(SessionKind::Main, Some("needle")).await.is_empty(),
            "{}",
            b.name
        );

        let me = b.caller.actor_handle.clone();
        let named = |list: &[(&str, i64)]| -> Vec<(String, i64)> {
            list.iter().map(|(n, c)| ((*n).to_string(), *c)).collect()
        };
        let counts = b.store.session_counts(&b.caller, None).await.unwrap();
        assert_eq!(
            counts.main,
            KindCounts {
                total: 2,
                with_errors: 1,
                by_actor: vec![(me.clone(), 2)],
                by_harness: named(&[("claude-code", 1), ("pi", 1)]),
                by_repo: named(&[("github.com/acme/api", 2)]),
            },
            "{}",
            b.name
        );
        assert_eq!(
            counts.sub_agents,
            KindCounts {
                total: 4,
                with_errors: 1,
                by_actor: vec![(me.clone(), 4)],
                by_harness: named(&[("claude-code", 4)]),
                by_repo: named(&[("github.com/acme/api", 2), ("github.com/acme/web", 1)]),
            },
            "{}",
            b.name
        );

        let found = b
            .store
            .session_counts(&b.caller, Some(" Needle "))
            .await
            .unwrap();
        assert_eq!(
            (found.main.total, found.sub_agents.total),
            (0, 1),
            "{}",
            b.name
        );
        assert_eq!(
            found.main.by_actor,
            named(&[(me.as_str(), 0)]),
            "{}: a search keeps the entries",
            b.name
        );

        let mut colleague = b.caller.clone();
        colleague.actor_handle = "someone-else".into();
        colleague.role = OperatorRole::Member;
        let seen = b.store.session_counts(&colleague, None).await.unwrap();
        assert_eq!(
            (seen.main.total, seen.sub_agents.total),
            (2, 3),
            "{}",
            b.name
        );
        colleague.allowed_repos = Some(vec!["github.com/acme/web".into()]);
        let seen = b.store.session_counts(&colleague, None).await.unwrap();
        assert_eq!(
            (seen.main.total, seen.sub_agents.total),
            (1, 0),
            "{}",
            b.name
        );
    }
}

#[tokio::test]
async fn a_chat_counts_as_failed_when_one_of_its_sub_agents_failed() {
    for b in stores().await {
        let child = |short: &str, start: i64, parent: &str| {
            let mut s = b.session(short, "", start);
            s.parent_session_uid = Some(b.uid(parent));
            s
        };
        let mut hidden = child("hidden", 5, "quiet");
        hidden.visibility = Some(Visibility::Private);
        let mut fork = child("fork", 7, "forked");
        fork.harness = HarnessKind::Pi;
        let failed = |short: &str, n: i64| {
            tool(
                b.event(short, n, "it broke"),
                EventKind::ToolResult,
                Some(&format!("c{n}")),
                "Bash",
                ToolStatus::Error,
            )
        };
        b.ingest(
            vec![
                b.session("chat", "", 1),
                child("helper", 2, "chat"),
                child("helpers-helper", 3, "helper"),
                b.session("quiet", "", 4),
                hidden,
                b.session("forked", "", 6),
                fork,
            ],
            vec![
                failed("helpers-helper", 1),
                failed("helpers-helper", 2),
                failed("hidden", 1),
                failed("fork", 1),
            ],
        )
        .await;

        let mut colleague = b.caller.clone();
        colleague.actor_handle = "someone-else".into();
        colleague.role = OperatorRole::Member;
        let failed_for = async |who: &CallerContext, kind, chat_fails_with_sub_agent| {
            let filter = SessionFilter {
                kind,
                has_error: Some(true),
                chat_fails_with_sub_agent,
                limit: 200,
                ..SessionFilter::default()
            };
            let mut found = b.store.list_sessions(who, &filter).await.unwrap();
            found.sort_by(|x, y| x.started_at.cmp(&y.started_at));
            found.into_iter().map(|s| s.session_uid).collect::<Vec<_>>()
        };
        let uids = |list: &[&str]| list.iter().map(|s| b.uid(s)).collect::<Vec<_>>();
        for (who, main, sub_agents) in [
            (
                &b.caller,
                uids(&["chat", "quiet", "fork"]),
                uids(&["helpers-helper", "hidden"]),
            ),
            (
                &colleague,
                uids(&["chat", "fork"]),
                uids(&["helpers-helper"]),
            ),
        ] {
            let label = format!("{} {}", b.name, who.actor_handle);
            assert_eq!(
                failed_for(who, SessionKind::Main, true).await,
                main,
                "{label}"
            );
            assert_eq!(
                failed_for(who, SessionKind::SubAgent, true).await,
                sub_agents,
                "{label}"
            );
            assert_eq!(
                failed_for(who, SessionKind::Main, false).await,
                uids(&["fork"]),
                "{label}"
            );
            let counts = b.store.session_counts(who, None).await.unwrap();
            assert_eq!(
                (counts.main.with_errors, counts.sub_agents.with_errors),
                (main.len() as i64, sub_agents.len() as i64),
                "{label}"
            );
        }

        let asked = uids(&["chat", "quiet", "forked"]);
        let numbers = async |who: &CallerContext| {
            let families = b.store.families(who, &asked).await.unwrap();
            asked
                .iter()
                .map(|uid| {
                    families
                        .get(uid)
                        .map_or((0, 0), |f| (f.sub_agents, f.sub_agent_errors))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            numbers(&b.caller).await,
            [(2, 2), (1, 1), (0, 0)],
            "{}",
            b.name
        );
        assert_eq!(
            numbers(&colleague).await,
            [(2, 2), (0, 0), (0, 0)],
            "{}",
            b.name
        );
    }
}

#[tokio::test]
async fn a_sub_agent_without_a_chat_to_open_has_a_row_of_its_own() {
    for b in stores().await {
        let child = |short: &str, start: i64, parent: &str| {
            let mut s = b.session(short, "", start);
            s.parent_session_uid = Some(b.uid(parent));
            s
        };
        let mut secret = b.session("secret", "", 1);
        secret.visibility = Some(Visibility::Private);
        let failed = tool(
            b.event("below", 1, "it broke"),
            EventKind::ToolResult,
            Some("c1"),
            "Bash",
            ToolStatus::Error,
        );
        b.ingest(
            vec![
                secret,
                child("own-row", 2, "secret"),
                child("below", 3, "own-row"),
                child("chat-never-uploaded", 4, "nowhere"),
            ],
            vec![failed],
        )
        .await;

        let mut colleague = b.caller.clone();
        colleague.actor_handle = "someone-else".into();
        colleague.role = OperatorRole::Member;
        for (who, main, sub_agents, failed) in [
            (
                &b.caller,
                ["chat-never-uploaded", "secret"],
                vec!["below", "own-row"],
                "secret",
            ),
            (
                &colleague,
                ["chat-never-uploaded", "own-row"],
                vec!["below"],
                "own-row",
            ),
        ] {
            let label = format!("{} {}", b.name, who.actor_handle);
            let listed = async |kind, has_error| {
                let filter = SessionFilter {
                    kind,
                    has_error,
                    chat_fails_with_sub_agent: true,
                    limit: 200,
                    ..SessionFilter::default()
                };
                let found = b.store.list_sessions(who, &filter).await.unwrap();
                found.into_iter().map(|s| s.session_uid).collect::<Vec<_>>()
            };
            let uids = |list: &[&str]| list.iter().map(|s| b.uid(s)).collect::<Vec<_>>();
            assert_eq!(
                listed(SessionKind::Main, None).await,
                uids(&main),
                "{label}"
            );
            assert_eq!(
                listed(SessionKind::SubAgent, None).await,
                uids(&sub_agents),
                "{label}"
            );
            assert_eq!(
                listed(SessionKind::Main, Some(true)).await,
                uids(&[failed]),
                "{label}"
            );
            let fine: Vec<&str> = main.into_iter().filter(|s| *s != failed).collect();
            assert_eq!(
                listed(SessionKind::Main, Some(false)).await,
                uids(&fine),
                "{label}"
            );
            let counts = b.store.session_counts(who, None).await.unwrap();
            assert_eq!(
                (
                    counts.main.total,
                    counts.main.with_errors,
                    counts.sub_agents.total
                ),
                (2, 1, sub_agents.len() as i64),
                "{label}"
            );
        }
    }
}

#[tokio::test]
async fn since_and_until_limit_the_sessions() {
    for b in stores().await {
        b.ingest(
            vec![
                b.session("early", "", 0),
                b.session("middle", "", 1_000),
                b.session("late", "", 2_000),
            ],
            vec![],
        )
        .await;
        let found = b
            .find(SessionFilter {
                since: Some(at(500)),
                until: Some(at(1_500)),
                limit: 200,
                ..SessionFilter::default()
            })
            .await;
        assert_eq!(found, vec!["middle"], "{}", b.name);
    }
}

#[tokio::test]
async fn private_sessions_of_others_stay_hidden_from_search() {
    for b in stores().await {
        let mut secret = b.session("secret", "plan", 1);
        secret.visibility = Some(Visibility::Private);
        b.ingest(vec![secret], vec![b.event("secret", 1, "main.rs")])
            .await;
        let mut other = b.caller.clone();
        other.actor_handle = "someone-else".into();
        other.role = OperatorRole::Member;
        let filter = SessionFilter {
            query: Some("main.rs".into()),
            limit: 200,
            ..SessionFilter::default()
        };
        let seen = b.store.list_sessions(&other, &filter).await.unwrap();
        assert!(seen.is_empty(), "{}", b.name);
        other.role = OperatorRole::Owner;
        other.team_ids = vec!["another-team".into()];
        let seen = b.store.list_sessions(&other, &filter).await.unwrap();
        assert!(seen.is_empty(), "{}", b.name);
        assert_eq!(b.search("main.rs").await, vec!["secret"], "{}", b.name);
    }
}

#[tokio::test]
async fn a_session_turns_private_when_its_private_start_arrives_last() {
    for b in stores().await {
        let part = |visibility, start| SessionUpsert {
            visibility,
            ..b.session("s", "plan", start)
        };
        b.ingest(vec![part(None, 5)], vec![b.event("s", 5, "inside")])
            .await;
        let mut other = b.caller.clone();
        other.actor_handle = "someone-else".into();
        other.role = OperatorRole::Member;
        let all = SessionFilter {
            limit: 200,
            ..SessionFilter::default()
        };
        let seen = b.store.list_sessions(&other, &all).await.unwrap();
        assert_eq!(seen.len(), 1, "{}", b.name);

        let start = part(Some(Visibility::Private), 1);
        b.ingest(vec![start], vec![b.event("s", 1, "outside")])
            .await;
        for later in [None, Some(Visibility::Team)] {
            b.ingest(vec![part(later, 5)], vec![b.event("s", 6, "more")])
                .await;
            let seen = b.store.list_sessions(&other, &all).await.unwrap();
            assert!(seen.is_empty(), "{}", b.name);
        }
        let own = b.store.list_sessions(&b.caller, &all).await.unwrap();
        assert_eq!((own.len(), own[0].event_count), (1, 3), "{}", b.name);
        assert_eq!(own[0].started_at, at(1).to_rfc3339(), "{}", b.name);
    }
}

#[tokio::test]
async fn one_upload_can_name_the_parent_and_turn_the_session_private() {
    for b in stores().await {
        b.ingest(
            vec![b.session("chat", "chat", 1), b.session("agent", "agent", 5)],
            vec![],
        )
        .await;
        let private_child = SessionUpsert {
            visibility: Some(Visibility::Private),
            parent_session_uid: Some(b.uid("chat")),
            parent_link: Some(SessionLink::Fork),
            parent_call_id: Some("c1".into()),
            ..b.session("agent", "agent", 3)
        };
        b.ingest(vec![private_child], vec![]).await;

        let uid = b.uid("agent");
        let read = b.store.get_session_detail(&b.caller, &uid, false, 10, 0);
        let kept = read.await.unwrap().session;
        assert_eq!(kept.visibility, Visibility::Private, "{}", b.name);
        assert_eq!(kept.parent_session_uid, Some(b.uid("chat")), "{}", b.name);
        assert_eq!(kept.parent_link, Some(SessionLink::Fork), "{}", b.name);
        assert_eq!(kept.parent_call_id.as_deref(), Some("c1"), "{}", b.name);
        assert_eq!(kept.started_at, at(3).to_rfc3339(), "{}", b.name);
        assert_eq!(kept.ended_at, at(5).to_rfc3339(), "{}", b.name);

        let mut other = b.caller.clone();
        other.actor_handle = "someone-else".into();
        other.role = OperatorRole::Member;
        let refused = b.store.get_session_detail(&other, &uid, false, 10, 0).await;
        assert!(refused.is_err(), "{}", b.name);
    }
}

#[tokio::test]
async fn a_word_with_thousands_of_matches_finds_the_right_sessions() {
    for b in stores().await {
        let names: Vec<String> = (0..12).map(|n| format!("s{n:02}")).collect();
        let sessions = (0i64..)
            .zip(&names)
            .map(|(n, name)| {
                let mut s = b.session(name, "work", n);
                if n % 4 == 1 {
                    s.repo_slug = Some("github.com/acme/web".into());
                }
                if n % 4 == 2 {
                    s.visibility = Some(Visibility::Private);
                }
                s
            })
            .collect();
        b.ingest(sessions, vec![]).await;
        let has_word = |n: usize| !n.is_multiple_of(3);
        for (n, name) in names.iter().enumerate() {
            let events = (0i64..700)
                .map(|e| {
                    let word = if has_word(n) { "banana" } else { "cherry" };
                    let last = if e == 699 { "needle" } else { "" };
                    b.event(name, e, &format!("{word} split {last}"))
                })
                .collect();
            b.ingest(vec![], events).await;
        }
        let expect = |keep: &dyn Fn(usize) -> bool| -> Vec<String> {
            let mut v: Vec<String> = names
                .iter()
                .enumerate()
                .filter(|(n, _)| keep(*n))
                .map(|(_, name)| name.clone())
                .collect();
            v.reverse();
            v
        };
        let all = expect(&has_word);
        assert_eq!(b.search("banana").await, all, "{}", b.name);
        assert_eq!(b.search("bana").await, all, "{}", b.name);
        assert_eq!(b.search("Banana needle").await, all, "{}", b.name);
        assert_eq!(b.search("banana split").await, all, "{}", b.name);
        assert_eq!(b.search("split").await, expect(&|_| true), "{}", b.name);
        assert!(b.search("banana cherry").await.is_empty(), "{}", b.name);
        let filter = SessionFilter {
            query: Some("banana".into()),
            limit: 3,
            offset: 2,
            ..SessionFilter::default()
        };
        assert_eq!(b.find(filter.clone()).await, all[2..5], "{}", b.name);
        let web = SessionFilter {
            repo_slug: Some("github.com/acme/web".into()),
            offset: 0,
            ..filter.clone()
        };
        let in_web = expect(&|n| has_word(n) && n % 4 == 1);
        assert_eq!(b.find(web).await, in_web, "{}", b.name);

        let mut other = b.caller.clone();
        other.actor_handle = "someone-else".into();
        other.role = OperatorRole::Member;
        let filter = SessionFilter {
            limit: 200,
            offset: 0,
            ..filter
        };
        let seen: Vec<String> = b
            .store
            .list_sessions(&other, &filter)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.external_session_id)
            .collect();
        let shared = expect(&|n| has_word(n) && n % 4 != 2);
        assert_eq!(seen, shared, "{}", b.name);

        let mut limited = b.caller.clone();
        limited.allowed_repos = Some(vec!["github.com/acme/web".into()]);
        for (query, wanted) in [("banana", in_web), ("nowhere", vec![])] {
            let filter = SessionFilter {
                query: Some(query.into()),
                ..filter.clone()
            };
            let seen: Vec<String> = b
                .store
                .list_sessions(&limited, &filter)
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.external_session_id)
                .collect();
            assert_eq!(seen, wanted, "{}: {query}", b.name);
        }
    }
}

#[tokio::test]
async fn a_caller_limited_to_some_repos_lists_only_those() {
    for b in stores().await {
        let mut other_repo = b.session("other-repo", "plan", 2);
        other_repo.repo_slug = Some("github.com/acme/web".into());
        let mut no_repo = b.session("no-repo", "plan", 3);
        no_repo.repo_slug = None;
        b.ingest(
            vec![b.session("api", "plan", 1), other_repo, no_repo],
            vec![],
        )
        .await;
        let list = |repos: Option<Vec<String>>| {
            let mut caller = b.caller.clone();
            caller.allowed_repos = repos;
            let store = Arc::clone(&b.store);
            async move {
                let filter = SessionFilter {
                    query: Some("plan".into()),
                    limit: 200,
                    ..SessionFilter::default()
                };
                store
                    .list_sessions(&caller, &filter)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|s| s.external_session_id)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(list(None).await.len(), 3, "{}", b.name);
        let api = vec!["github.com/acme/api".to_string()];
        assert_eq!(list(Some(api)).await, vec!["api"], "{}", b.name);
        assert!(list(Some(vec![])).await.is_empty(), "{}", b.name);
    }
}

fn calls_and_replies(b: &Bench, s: &str) -> Vec<EventRecord> {
    use EventKind::{Error, ToolCall, ToolResult};
    let key = b.uid(&format!("{s}-usage"));
    let ev = |n: i64| b.event(s, n, "x");
    vec![
        tool(ev(1), ToolCall, Some("a"), "Bash", ToolStatus::Ok),
        tool(
            ev(2),
            ToolResult,
            Some("a"),
            "tool_result",
            ToolStatus::Error,
        ),
        tool(ev(3), ToolCall, Some("b"), "Bash", ToolStatus::Unknown),
        tool(ev(4), Error, Some("b"), "goose_tool", ToolStatus::Error),
        tool(ev(5), ToolCall, Some("c"), "Read", ToolStatus::Ok),
        tool(ev(6), ToolResult, Some("c"), "Read", ToolStatus::Ok),
        tool(ev(7), ToolResult, Some("lost"), "Edit", ToolStatus::Denied),
        tool(ev(8), ToolCall, None, "Glob", ToolStatus::Ok),
        tool(ev(9), ToolResult, None, "tool_result", ToolStatus::Error),
        reply(ev(10), &key, 3),
        reply(ev(11), &key, 250),
        reply(ev(12), &key, 40),
    ]
}

async fn check_counts(b: &Bench, s: &str, plan: &Plan) {
    for part in plan.uploads(&calls_and_replies(b, s), 0) {
        b.ingest(vec![b.session(s, "", 1)], part.clone()).await;
        b.ingest(vec![b.session(s, "", 1)], part).await;
    }
    let detail = b
        .store
        .get_session_detail(&b.caller, &b.uid(s), false, 100, 0)
        .await
        .unwrap();
    let got = &detail.session;
    let at = format!("{} {s}", b.name);
    assert_eq!(got.tool_call_count, 5, "{at}");
    assert_eq!(got.error_count, 4, "{at}");
    assert_eq!(
        (got.input_tokens, got.output_tokens, got.cache_read_tokens),
        (100, 250, 7),
        "{at}"
    );
    let names: BTreeMap<i64, String> = detail
        .events
        .into_iter()
        .filter_map(|e| Some((e.seq_num, e.tool_name?)))
        .collect();
    assert_eq!(names[&2], "Bash", "{at}");
    assert_eq!(names[&4], "Bash", "{at}");
    assert_eq!(names[&7], "Edit", "{at}");
}

#[test]
fn counts_are_the_same_for_any_order_and_size_of_the_uploads() {
    check_any_plan(24, Plan::any(12, 0, 12), &check_counts);
}

#[tokio::test]
async fn counts_do_not_depend_on_the_order_or_size_of_the_uploads() {
    let mut seed = 0x5eed_u64;
    for b in stores().await {
        for round in 0..40 {
            let plan = Plan::from_seed(12, 0, 12, &mut seed);
            check_counts(&b, &format!("counts{round}"), &plan).await;
        }
        let failures = b
            .store
            .top_failures(&b.caller, None, None, 100)
            .await
            .unwrap();
        let count = |tool: &str| {
            failures
                .iter()
                .filter(|f| f.tool_name == tool)
                .map(|f| f.occurrences)
                .sum::<i64>()
        };
        assert_eq!(count("Bash"), 80, "{}", b.name);
        assert_eq!(count("Edit"), 40, "{}", b.name);
        assert_eq!(count("goose_tool"), 0, "{}", b.name);
        assert_eq!(count("tool_result"), 40, "{}", b.name);
    }
}

#[tokio::test]
async fn two_people_with_the_same_session_ids_each_get_their_own_counts() {
    use EventKind::{ToolCall, ToolResult};
    for first in stores().await {
        let mut second = Bench::new(first.name, Arc::clone(&first.store)).await;
        second.prefix.clone_from(&first.prefix);
        for (b, tool_name, failed) in [
            (&first, "Bash", ToolStatus::Ok),
            (&second, "Edit", ToolStatus::Error),
        ] {
            let key = b.uid("usage");
            let ev = |n: i64| b.event("same", n, "x");
            for events in [
                vec![tool(ev(2), ToolResult, Some("a"), "tool_result", failed)],
                vec![tool(ev(1), ToolCall, Some("a"), tool_name, ToolStatus::Ok)],
                vec![reply(ev(3), &key, 5)],
                vec![reply(ev(4), &key, 90)],
            ] {
                b.ingest(vec![b.session("same", "", 1)], events).await;
            }
        }
        for (b, tool_name, errors) in [(&first, "Bash", 0), (&second, "Edit", 1)] {
            let session = first_session(b).await;
            assert_eq!(session.tool_call_count, 1, "{} {tool_name}", b.name);
            assert_eq!(session.error_count, errors, "{} {tool_name}", b.name);
            assert_eq!(session.output_tokens, 90, "{} {tool_name}", b.name);
            let detail = b
                .store
                .get_session_detail(&b.caller, &session.session_uid, false, 9, 0)
                .await
                .unwrap();
            let result = detail.events.iter().find(|e| e.seq_num == 2).unwrap();
            assert_eq!(result.tool_name.as_deref(), Some(tool_name), "{}", b.name);
        }
    }
}

#[tokio::test]
async fn a_token_report_that_comes_twice_counts_once() {
    for b in stores().await {
        let key = b.uid("usage");
        let ev = |n: i64| b.event("twice", n, "x");
        let upload = |events| b.ingest(vec![b.session("twice", "", 1)], events);
        upload(vec![reply(ev(1), &key, 40), reply(ev(2), &key, 40)]).await;
        upload(vec![reply(ev(3), &key, 40)]).await;
        let session = first_session(&b).await;
        assert_eq!(session.event_count, 3, "{}", b.name);
        assert_eq!(session.input_tokens, 100, "{}", b.name);
        assert_eq!(session.output_tokens, 40, "{}", b.name);
        assert_eq!(session.cache_read_tokens, 7, "{}", b.name);
    }
}

const NO_NUMBER: [i64; 3] = [i64::MAX, i64::MIN, -5];

fn with_false_numbers(b: &Bench, s: &str) -> Vec<EventRecord> {
    let mut events = Vec::new();
    for (n, number) in (0i64..).zip(NO_NUMBER.into_iter().cycle().take(9)) {
        let mut ev = reply(b.event(s, n, "x"), &b.uid(&format!("{s}-{n}")), number);
        if let Some(usage) = &mut ev.usage {
            usage.input_tokens = number;
            usage.cache_read_tokens = number;
            usage.cache_write_tokens = number;
            usage.reasoning_tokens = number;
        }
        ev.redaction_count = u64::MAX - u64::try_from(n).unwrap();
        ev.seq_num = number.saturating_add(n);
        events.push(ev);
    }
    events
}

async fn read_everything(b: &Bench) -> Vec<SessionSummary> {
    let filter = SessionFilter {
        limit: 99,
        ..SessionFilter::default()
    };
    let sessions = b.store.list_sessions(&b.caller, &filter).await.unwrap();
    let stats = b.store.archive_stats(&b.caller).await.unwrap();
    let total: i64 = sessions.iter().map(|s| s.input_tokens).sum();
    assert_eq!(stats.total_input_tokens, total, "{}", b.name);
    for s in &sessions {
        let detail = b
            .store
            .get_session_detail(&b.caller, &s.session_uid, true, 100, 0)
            .await
            .unwrap();
        let hidden = detail.events.iter().map(|e| e.redaction_count);
        assert!(hidden.min() >= Some(0), "{}", b.name);
        load_family(b.store.as_ref(), &b.caller, &s.session_uid, 9)
            .await
            .unwrap();
        for number in [
            s.input_tokens,
            s.output_tokens,
            s.cache_read_tokens,
            s.cache_write_tokens,
            s.reasoning_tokens,
        ] {
            assert!((0..1_000_000_000_000).contains(&number), "{}", b.name);
        }
    }
    sessions
}

#[tokio::test]
async fn false_numbers_in_an_upload_leave_the_archive_readable() {
    for b in stores().await {
        b.ingest(
            vec![b.session("honest", "", 1)],
            vec![reply(b.event("honest", 1, "x"), &b.uid("honest"), 40)],
        )
        .await;
        for ev in with_false_numbers(&b, "false") {
            b.ingest(vec![b.session("false", "", 2)], vec![ev]).await;
        }
        // why: the same reply can come again with a larger number
        for key in ["false-2", "honest"] {
            let more = reply(b.event("false", 50, "x"), &b.uid(key), i64::MAX);
            b.ingest(vec![b.session("false", "", 2)], vec![more]).await;
        }
        assert_eq!(read_everything(&b).await.len(), 2, "{}", b.name);
    }
}

async fn upload_before_false_numbers(b: &Bench) {
    for s in ["old", "honest"] {
        let events = (1i64..=3)
            .map(|n| reply(b.event(s, n, "x"), &b.uid(&format!("{s}-{n}")), 40))
            .collect();
        b.ingest(vec![b.session(s, "", 1)], events).await;
    }
}

const FALSE_NUMBERS: &str = "UPDATE usage_tokens SET input_tokens = 9223372036854775807,
        cache_read_tokens = -9223372036854775807
     WHERE event_uid LIKE '%-old-1' OR event_uid LIKE '%-old-2';";

async fn check_numbers_repaired(b: &Bench) {
    let sessions = read_everything(b).await;
    let counts = |short: &str| {
        let uid = b.uid(short);
        let s = sessions.iter().find(|s| s.session_uid == uid).unwrap();
        (s.input_tokens, s.output_tokens, s.cache_read_tokens)
    };
    assert_eq!(counts("old"), (100, 120, 7), "{}", b.name);
    assert_eq!(counts("honest"), (300, 120, 21), "{}", b.name);
    let more = reply(b.event("old", 9, "x"), &b.uid("old-9"), 1);
    b.ingest(vec![b.session("old", "", 1)], vec![more]).await;
    read_everything(b).await;
}

#[tokio::test]
async fn opening_an_archive_repairs_false_numbers_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let mut b = Bench::new("sqlite", Arc::new(SqliteStore::open(&path).unwrap())).await;
    upload_before_false_numbers(&b).await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!(
            "{FALSE_NUMBERS}
             UPDATE sessions SET (input_tokens, cache_read_tokens) =
                 (9223372036854775807 + 9223372036854775807, -9223372036854775807)
             WHERE session_uid LIKE '%-old';"
        ))
        .unwrap();
    let filter = SessionFilter::default();
    assert!(b.store.list_sessions(&b.caller, &filter).await.is_err());
    b.store = Arc::new(SqliteStore::open(&path).unwrap());
    check_numbers_repaired(&b).await;
}

#[tokio::test]
async fn opening_a_postgres_archive_repairs_false_numbers_in_it() {
    let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        return;
    };
    let (admin, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    for sql in [
        "DROP DATABASE IF EXISTS numbers_test",
        "CREATE DATABASE numbers_test",
    ] {
        admin.batch_execute(sql).await.unwrap();
    }
    let own = url.replace("/postgres", "/numbers_test");
    assert_ne!(own, url, "the address must end in /postgres");
    let store = PostgresStore::connect(&own).await.unwrap();
    let mut b = Bench::new("postgres", Arc::new(store)).await;
    upload_before_false_numbers(&b).await;
    let (old, connection) = tokio_postgres::connect(&own, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    old.batch_execute(&format!(
        "{FALSE_NUMBERS}
         UPDATE sessions SET input_tokens = 9223372036854775807,
             cache_read_tokens = -9223372036854775807
         WHERE session_uid LIKE '%-old';"
    ))
    .await
    .unwrap();
    assert!(b.store.archive_stats(&b.caller).await.is_err());
    b.store = Arc::new(PostgresStore::connect(&own).await.unwrap());
    check_numbers_repaired(&b).await;
}

fn growing_copies(b: &Bench, s: &str) -> Vec<EventRecord> {
    use EventKind::{AssistantMsg, Error, ToolCall};
    let key = b.uid(&format!("{s}-usage"));
    let texts = [
        "",
        "Edited alpha.rs with key sk-an",
        "Edited alpha.rs with key [REDACTED:env_secret:0123abcd]",
        "Edited alpha.rs with key [REDACTED:anthropic_key:89abcdef] and beta",
        "Edited alpha.rs with key [REDACTED:anthropic_key:89abcdef] and betamax.rs works",
    ];
    let mut copies = Vec::new();
    for (n, text) in (0i64..).zip(texts) {
        let mut plain = b.event(s, 1, text);
        plain.occurred_at = at(50 - n);
        plain.raw_verbatim_json = format!("{{\"text\":\"{text}\"}}");
        plain.files_touched = vec![FileTouchRecord {
            path_rel: format!("file{n}.rs"),
            op: FileOp::Edit,
        }];
        let mut counted = reply(plain.clone(), &key, 10 * n);
        counted.model = Some("some-model".into());
        copies.extend([plain, counted]);
    }
    for (len, kind, status) in [
        (9, ToolCall, ToolStatus::Unknown),
        (8, ToolCall, ToolStatus::Ok),
        (7, Error, ToolStatus::Error),
    ] {
        let mut call = tool(b.event(s, 2, "Bash(ls)"), kind, Some("a"), "Bash", status);
        call.role = Some("assistant".into());
        call.raw_verbatim_json = format!("{{\"step\":\"{}\"}}", "x".repeat(len));
        copies.push(call);
    }
    copies.push(tool(
        b.event(s, 3, "it failed"),
        EventKind::ToolResult,
        Some("a"),
        "tool_result",
        ToolStatus::Error,
    ));
    copies.push(reply(b.event(s, 4, "same reply, next block"), &key, 25));
    let mut late = b.event(s, 5, "tokens come later");
    copies.push(late.clone());
    late.event_kind = AssistantMsg;
    copies.push(reply(late, &format!("{key}-late"), 9));
    copies
}

const COPIES: usize = 17;
const REPEATS: usize = 5;

async fn state_after(b: &Bench, s: &str, plan: &Plan) -> String {
    let copies = growing_copies(b, s);
    assert_eq!(copies.len(), COPIES);
    for part in plan.uploads(&copies, REPEATS) {
        b.ingest(vec![b.session(s, "", 1)], part).await;
    }
    let detail = b
        .store
        .get_session_detail(&b.caller, &b.uid(s), true, 100, 0)
        .await
        .unwrap();
    let got = &detail.session;
    let at = format!("{} {s}", b.name);
    assert_eq!(got.event_count, 5, "{at}");
    assert_eq!(got.tool_call_count, 1, "{at}");
    assert_eq!(got.error_count, 1, "{at}");
    assert_eq!(
        (got.input_tokens, got.output_tokens, got.cache_read_tokens),
        (200, 49, 14),
        "{at}"
    );
    assert!(detail.events[0].text_body.ends_with("betamax.rs works"));
    assert_eq!(detail.files_touched.len(), 5, "{at}");
    let mut files = detail.files_touched.clone();
    files.sort();
    let state = serde_json::to_string(&(&detail.events, files))
        .unwrap()
        .replace(s, "S");
    let sums = (got.ended_at.clone(), got.primary_model.clone());
    format!("{state} {sums:?}")
}

#[test]
fn copies_of_a_growing_message_end_as_if_they_came_in_order() {
    let in_order = Plan {
        order: (0..COPIES).collect(),
        sizes: vec![1; COPIES + REPEATS],
    };
    let plans = Plan::any(COPIES, REPEATS, 6);
    check_any_plan(24, plans, &async |b, s, plan| {
        let expected = state_after(b, &format!("{s}-in-order"), &in_order).await;
        let got = state_after(b, &format!("{s}-any-order"), plan).await;
        assert_eq!(got, expected, "{}", b.name);
    });
}

#[tokio::test]
async fn copies_of_a_growing_message_end_the_same_in_any_order() {
    let mut seed = 0xc0b1_u64;
    for b in stores().await {
        let mut first: Option<String> = None;
        for round in 0..40 {
            let plan = Plan::from_seed(COPIES, REPEATS, 6, &mut seed);
            let state = state_after(&b, &format!("grow{round}"), &plan).await;
            assert_eq!(
                first.get_or_insert_with(|| state.clone()),
                &state,
                "{} round {round}",
                b.name
            );
        }
        assert_eq!(b.search("betamax.rs works").await.len(), 40, "{}", b.name);
        assert_eq!(b.search("alpha.rs").await.len(), 40, "{}", b.name);
        assert!(b.search("sk-an").await.is_empty(), "{}", b.name);
        assert!(b.search("env_secret").await.is_empty(), "{}", b.name);
        let failures = b
            .store
            .top_failures(&b.caller, None, None, 9)
            .await
            .unwrap();
        assert!(failures.iter().all(|f| f.tool_name == "Bash"), "{}", b.name);
    }
}

#[tokio::test]
async fn a_title_from_the_tool_replaces_the_first_prompt_and_nothing_else_does() {
    const PROMPT: bool = false;
    const TOOL: bool = true;
    let long = "please look\n at ".repeat(20);
    let cut = tapekeep_redact::derive_compact_title(&long);
    // why: a large batch is sent in parts. Each part has the title, but only one has the prompt.
    let whole = [
        (PROMPT, &*cut, Some((1, &*long)), &*cut),
        (PROMPT, "prompt five", None, &*cut),
        (PROMPT, "prompt five", Some((5, "prompt  five")), &*cut),
        (PROMPT, "", None, &*cut),
        (TOOL, "please look at", None, &*cut),
        (TOOL, "Look at it", None, "Look at it"),
        (PROMPT, "prompt six", None, "Look at it"),
        (PROMPT, &*cut, Some((1, &*long)), "Look at it"),
        (TOOL, "Another name", None, "Look at it"),
    ];
    let second_part_first = [
        (PROMPT, &*cut, None, &*cut),
        (PROMPT, &*cut, Some((1, &*long)), &*cut),
        (TOOL, "Look at it", None, "Look at it"),
        (TOOL, "Another name", None, "Look at it"),
    ];
    for b in stores().await {
        for (name, steps) in [("whole", &whole[..]), ("parts", &second_part_first)] {
            for (at, (from_tool, title, prompt, kept)) in steps.iter().enumerate() {
                let mut session = b.session(name, title, 1);
                session.title_from_tool = *from_tool;
                let events = prompt.map(|(n, text)| {
                    let mut event = b.event(name, n, text);
                    event.event_kind = EventKind::UserMsg;
                    event
                });
                b.ingest(vec![session], events.into_iter().collect()).await;
                let detail = b
                    .store
                    .get_session_detail(&b.caller, &b.uid(name), true, 9, 0)
                    .await
                    .unwrap();
                assert_eq!(detail.session.title, *kept, "{} {name} {at}", b.name);
            }
        }
    }
}

#[tokio::test]
async fn half_a_secret_goes_everywhere_when_the_cleaned_copy_arrives() {
    let clean = "[REDACTED:anthropic_key:0123abcd]";
    for b in stores().await {
        for (name, order) in [("half-first", [0, 1]), ("clean-first", [1, 0])] {
            let copy = |secret: &str, padding: usize| {
                let mut call = tool(
                    b.event(name, 1, "run"),
                    EventKind::Error,
                    Some("a"),
                    "Bash",
                    ToolStatus::Error,
                );
                call.raw_verbatim_json =
                    format!("{{\"t\":\"{secret}\",\"x\":\"{}\"}}", "y".repeat(padding));
                call.tool_call.as_mut().unwrap().error_summary = Some(format!("denied {secret}"));
                let mut session = b.session(name, "", 1);
                session.title = Some(format!("my key is {secret}"));
                (session, call)
            };
            let copies = [copy("sk-ant-q1zz", 90), copy(clean, 0)];
            for n in order {
                let (session, call) = copies[n].clone();
                b.ingest(vec![session], vec![call]).await;
            }
            let detail = b
                .store
                .get_session_detail(&b.caller, &b.uid(name), true, 9, 0)
                .await
                .unwrap();
            let failures = b
                .store
                .top_failures(&b.caller, None, None, 9)
                .await
                .unwrap();
            let shown = serde_json::to_string(&(&detail, &failures)).unwrap();
            assert!(!shown.contains("q1zz"), "{} {name}: {shown}", b.name);
            assert_eq!(detail.session.title, format!("my key is {clean}"));
            assert_eq!(detail.session.error_count, 1);
        }
        assert!(b.search("q1zz").await.is_empty(), "{}", b.name);
    }
}

#[tokio::test]
async fn a_message_that_is_sent_again_keeps_its_place() {
    for b in stores().await {
        for (n, raw) in ["{}", r#"{"a":1}"#, r#"{"b":22}"#].into_iter().enumerate() {
            let s = format!("again{n}");
            let first: Vec<_> = (1..=3).map(|i| b.event(&s, i, &format!("m{i}"))).collect();
            let mut again = first.clone();
            for (ev, seq) in again.iter_mut().zip(4..) {
                ev.seq_num = seq;
                ev.raw_verbatim_json = raw.into();
            }
            again.truncate(2);
            b.ingest(vec![b.session(&s, &s, 1)], first).await;
            b.ingest(vec![b.session(&s, &s, 1)], again).await;
            let uid = b.uid(&s);
            let read = b.store.get_session_detail(&b.caller, &uid, false, 10, 0);
            let events = read.await.unwrap().events;
            let order: Vec<_> = events
                .iter()
                .map(|e| (e.seq_num, e.text_body.as_str()))
                .collect();
            assert_eq!(order, [(1, "m1"), (2, "m2"), (3, "m3")], "{} {raw}", b.name);
        }
    }
}

#[tokio::test]
async fn a_different_shorter_or_foreign_copy_changes_nothing() {
    for first in stores().await {
        let mut second = Bench::new(first.name, Arc::clone(&first.store)).await;
        second.prefix.clone_from(&first.prefix);
        let original = || first.event("s", 1, "The original answer");
        let usage = first.uid("usage");
        first
            .ingest(
                vec![first.session("s", "", 1), first.session("other", "", 0)],
                vec![reply(original(), &usage, 5)],
            )
            .await;
        let state = || async {
            let uid = first.uid("s");
            let d = first
                .store
                .get_session_detail(&first.caller, &uid, true, 9, 0)
                .await
                .unwrap();
            let counts = (
                d.session.event_count,
                d.session.tool_call_count,
                d.session.output_tokens,
            );
            (serde_json::to_string(&d.events).unwrap(), counts)
        };
        let before = state().await;

        let text = |t: &str| EventRecord {
            text_body: t.into(),
            raw_verbatim_json: format!("{{\"other\":\"{}\"}}", "x".repeat(500)),
            ..original()
        };
        let mut elsewhere = text("The original answer, continued");
        elsewhere.session_uid = first.uid("other");
        for copy in [
            text(""),
            text("The original"),
            text("The original [REDACTED:x:00000000] and more"),
            text("[REDACTED:x:00000000] No, something else"),
            reply(
                text("Something else, and much longer than before"),
                &usage,
                900,
            ),
            tool(
                text("Something else with a tool"),
                EventKind::ToolCall,
                Some("a"),
                "Bash",
                ToolStatus::Error,
            ),
            reply(elsewhere, &usage, 900),
        ] {
            let sessions = vec![first.session("s", "", 1), first.session("other", "", 0)];
            first.ingest(sessions, vec![copy]).await;
            assert_eq!(state().await, before, "{}", first.name);
        }
        let grown = reply(
            text("The original answer, continued by a thief"),
            &usage,
            900,
        );
        second
            .ingest(vec![second.session("s", "", 1)], vec![grown])
            .await;
        assert_eq!(state().await, before, "{}", first.name);
        assert!(first.search("thief").await.is_empty(), "{}", first.name);
    }
}

const SPOIL_COUNTS: &str = "UPDATE sessions SET tool_call_count = 99, error_count = 99;
     UPDATE tool_calls SET tool_name = 'tool_result' WHERE status = 'error';";

const BEFORE_LINKS: &str = "DROP INDEX idx_tool_calls_started;
     ALTER TABLE tool_calls DROP COLUMN started_session_uid;
     ALTER TABLE sessions DROP COLUMN parent_link;
     ALTER TABLE sessions DROP COLUMN parent_call_id;
     ALTER TABLE sessions DROP COLUMN seen_from;";

const BEFORE_SEEN_FROM: &str = "ALTER TABLE sessions DROP COLUMN seen_from;";

const BEFORE_CONTENT_HASH: &str = "ALTER TABLE ingest_batches DROP COLUMN content_sha256;";

async fn upload_as_example(b: &Bench, title: &str, text: &str) -> Result<bool, StoreError> {
    let batch = upload_of(
        vec![b.session("keyed", title, 1)],
        vec![b.event("keyed", 1, text)],
    );
    let key = b.uid("key");
    let ack = b.store.ingest_batch(&b.ingest_hash, &key, &batch).await?;
    Ok(ack.batch_replayed)
}

// why: an upload from before the check has no hash, and its repeat must not be refused
async fn check_old_key_still_repeats(b: &Bench) {
    assert!(upload_as_example(b, "", "first").await.unwrap());
    assert!(upload_as_example(b, "", "second").await.unwrap());
}

#[tokio::test]
async fn a_key_used_again_for_other_content_is_refused() {
    for b in stores().await {
        assert!(!upload_as_example(&b, "", "first").await.unwrap());
        assert!(upload_as_example(&b, "", "first").await.unwrap());
        let newer_title = upload_as_example(&b, "A title", "first").await;
        assert!(newer_title.unwrap(), "{}: `tapekeep` does this", b.name);
        let other = upload_as_example(&b, "", "second").await;
        assert!(matches!(other, Err(StoreError::Conflict(_))), "{}", b.name);
        assert!(upload_as_example(&b, "", "first").await.unwrap());

        let key = b.uid("no-events");
        let only = async |title: &str| {
            let batch = upload_of(vec![b.session("bare", title, 1)], vec![]);
            b.store.ingest_batch(&b.ingest_hash, &key, &batch).await
        };
        assert!(!only("one").await.unwrap().batch_replayed);
        assert!(only("one").await.unwrap().batch_replayed);
        let other = only("two").await;
        assert!(matches!(other, Err(StoreError::Conflict(_))), "{}", b.name);
    }
}

#[tokio::test]
async fn sessions_without_errors_can_be_listed_alone() {
    for b in stores().await {
        let mut failed = b.event("bad", 1, "x");
        failed = tool(
            failed,
            EventKind::ToolResult,
            None,
            "Bash",
            ToolStatus::Error,
        );
        b.ingest(
            vec![b.session("bad", "", 1), b.session("good", "", 2)],
            vec![failed, b.event("good", 1, "x")],
        )
        .await;
        for (has_error, expected) in [
            (None, vec!["good", "bad"]),
            (Some(true), vec!["bad"]),
            (Some(false), vec!["good"]),
        ] {
            let filter = SessionFilter {
                has_error,
                limit: 200,
                ..SessionFilter::default()
            };
            assert_eq!(b.find(filter).await, expected, "{} {has_error:?}", b.name);
        }
    }
}

async fn check_old_session_stays(b: &Bench) {
    let before = first_session(b).await;
    let mut again = b.session("old", "", 1);
    again.visibility = None;
    again.repo_slug = None;
    b.ingest(vec![again], vec![b.event("old", 9, "after")])
        .await;
    let after = first_session(b).await;
    assert_eq!(after.session_uid, b.uid("old"), "{}", b.name);
    assert_eq!(after.repo_slug, before.repo_slug, "{}", b.name);
    assert_eq!(after.visibility, before.visibility, "{}", b.name);
    assert_eq!(after.event_count, before.event_count + 1, "{}", b.name);
}

async fn check_links(b: &Bench) {
    let mut agent = b.session("agent", "", 0);
    agent.parent_call_id = Some("a".into());
    b.ingest(vec![agent], vec![]).await;
    let filter = SessionFilter {
        limit: 9,
        ..SessionFilter::default()
    };
    let sessions = b.store.list_sessions(&b.caller, &filter).await.unwrap();
    let links: Vec<_> = sessions
        .iter()
        .map(|s| {
            (
                s.parent_session_uid.is_some(),
                s.parent_link,
                s.parent_call_id.as_deref(),
            )
        })
        .collect();
    let agent = (true, Some(SessionLink::SubAgent), Some("a"));
    let fork = (true, Some(SessionLink::Fork), None);
    assert_eq!(links, [(false, None, None), agent, fork], "{}", b.name);
}

async fn check_repaired(b: &Bench, spoiled: &SessionSummary) {
    let filter = SessionFilter::default();
    let sessions = b.store.list_sessions(&b.caller, &filter).await.unwrap();
    assert_eq!(spoiled.tool_call_count, 99, "{}", b.name);
    assert_eq!(sessions[0].tool_call_count, 2, "{}", b.name);
    assert_eq!(sessions[0].error_count, 1, "{}", b.name);
    let failures = b
        .store
        .top_failures(&b.caller, None, None, 9)
        .await
        .unwrap();
    assert_eq!(failures.len(), 1, "{}", b.name);
    assert_eq!(failures[0].tool_name, "Bash", "{}", b.name);
}

async fn upload_two_calls(b: &Bench) {
    use EventKind::{ToolCall, ToolResult};
    let ev = |n: i64| b.event("old", n, "x");
    let below = |short: &str, start: i64, harness| {
        let mut ses = b.session(short, "", start);
        ses.harness = harness;
        ses.parent_session_uid = Some(b.uid("old"));
        ses
    };
    b.ingest(
        vec![
            b.session("old", "", 1),
            below("agent", 0, HarnessKind::ClaudeCode),
            below("fork", -1, HarnessKind::Pi),
        ],
        vec![
            tool(ev(1), ToolCall, Some("a"), "Bash", ToolStatus::Ok),
            tool(
                ev(2),
                ToolResult,
                Some("a"),
                "tool_result",
                ToolStatus::Error,
            ),
            tool(ev(3), ToolCall, None, "Glob", ToolStatus::Ok),
        ],
    )
    .await;
}

async fn first_session(b: &Bench) -> SessionSummary {
    let filter = SessionFilter::default();
    b.store
        .list_sessions(&b.caller, &filter)
        .await
        .unwrap()
        .remove(0)
}

#[tokio::test]
async fn upgrading_an_older_archive_corrects_its_counts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let mut b = Bench::new("sqlite", Arc::new(SqliteStore::open(&path).unwrap())).await;
    upload_two_calls(&b).await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("{SPOIL_COUNTS} PRAGMA user_version = 2;"))
        .unwrap();
    let spoiled = first_session(&b).await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(BEFORE_LINKS)
        .unwrap();
    b.store = Arc::new(SqliteStore::open(&path).unwrap());
    check_repaired(&b, &spoiled).await;
    check_links(&b).await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("{BEFORE_SEEN_FROM} PRAGMA user_version = 4;"))
        .unwrap();
    b.store = Arc::new(SqliteStore::open(&path).unwrap());
    check_links(&b).await;
    check_old_session_stays(&b).await;
    upload_as_example(&b, "", "first").await.unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("{BEFORE_CONTENT_HASH} PRAGMA user_version = 5;"))
        .unwrap();
    b.store = Arc::new(SqliteStore::open(&path).unwrap());
    check_old_key_still_repeats(&b).await;
}

#[tokio::test]
async fn upgrading_an_older_postgres_archive_corrects_its_counts() {
    let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        return;
    };
    let (admin, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    for sql in [
        "DROP DATABASE IF EXISTS upgrade_test",
        "CREATE DATABASE upgrade_test",
    ] {
        admin.batch_execute(sql).await.unwrap();
    }
    let shared = url;
    let url = shared.replace("/postgres", "/upgrade_test");
    assert_ne!(url, shared, "the address must end in /postgres");
    let mut b = Bench::new(
        "postgres",
        Arc::new(PostgresStore::connect(&url).await.unwrap()),
    )
    .await;
    upload_two_calls(&b).await;
    let (old, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    old.batch_execute(SPOIL_COUNTS).await.unwrap();
    old.batch_execute("DELETE FROM tapekeep_schema_migrations WHERE version >= 5")
        .await
        .unwrap();
    let spoiled = first_session(&b).await;
    old.batch_execute(BEFORE_LINKS).await.unwrap();
    b.store = Arc::new(PostgresStore::connect(&url).await.unwrap());
    check_repaired(&b, &spoiled).await;
    check_links(&b).await;
    old.batch_execute(BEFORE_SEEN_FROM).await.unwrap();
    old.batch_execute("DELETE FROM tapekeep_schema_migrations WHERE version >= 8")
        .await
        .unwrap();
    b.store = Arc::new(PostgresStore::connect(&url).await.unwrap());
    check_links(&b).await;
    check_old_session_stays(&b).await;
    upload_as_example(&b, "", "first").await.unwrap();
    old.batch_execute(BEFORE_CONTENT_HASH).await.unwrap();
    old.batch_execute("DELETE FROM tapekeep_schema_migrations WHERE version >= 9")
        .await
        .unwrap();
    b.store = Arc::new(PostgresStore::connect(&url).await.unwrap());
    check_old_key_still_repeats(&b).await;
}

#[tokio::test]
async fn an_event_with_a_huge_text_is_stored() {
    let mut text = String::from("needle.rs ");
    for n in 0..300_000 {
        text.push_str(&format!("w{n} "));
    }
    for b in stores().await {
        b.ingest(
            vec![b.session("huge", "", 1)],
            vec![b.event("huge", 1, &text)],
        )
        .await;
        assert_eq!(b.search("needle.rs").await, vec!["huge"], "{}", b.name);
    }
}

#[tokio::test]
#[ignore = "timing run with 10,000 sessions"]
async fn search_time_with_10_000_sessions() {
    for b in stores().await {
        for chunk in 0..20i64 {
            let ids: Vec<i64> = (chunk * 500..(chunk + 1) * 500).collect();
            let sessions = ids
                .iter()
                .map(|n| b.session(&format!("s{n}"), "Work on the api", *n))
                .collect();
            let events = ids
                .iter()
                .flat_map(|n| {
                    let b = &b;
                    (0..10).map(move |e| {
                        b.event(
                            &format!("s{n}"),
                            e,
                            &format!(
                                "the change in src/file{n}.rs step {e} {}",
                                "lorem ipsum ".repeat(40)
                            ),
                        )
                    })
                })
                .collect();
            b.ingest(sessions, events).await;
        }
        for query in ["src/file7.rs", "file1", "the", "lorem", "nothinghere", ""] {
            let t = Instant::now();
            let hits = b.search(query).await.len();
            eprintln!(
                "{:<9} {query:<14} {hits:>4} hits {:>7.1} ms",
                b.name,
                t.elapsed().as_secs_f64() * 1e3
            );
        }
    }
}
