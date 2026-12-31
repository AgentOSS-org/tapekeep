#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use tapekeep_auth::{HashParams, OperatorRole, TokenScope, hash_password_sync, mint_scoped_token};
use tapekeep_schema::collectors::{CollectorStatus, RecordingState};
use tapekeep_schema::observability::{
    ApproveSignalProposal, BackfillRequest, DismissSignalProposal, EvalCaseResult, EvalCaseStatus,
    NewDataset, NewDatasetItem, NewEvalRun, NewScore, NewSignalProposal, NewSignalRule,
    ProposalSource, ProposalStatus, ScoreSource, SignalHit, SignalMode, SignalPreview,
    SignalPreviewRequest, SignalRulePatch,
};
use tapekeep_schema::prices::PRICES_AS_OF;
use tapekeep_schema::{
    BatchEnvelope, EventKind, EventRecord, FileOp, FileTouchRecord, HarnessKind, RedactionProof,
    SessionUpsert, ToolCallRecord, ToolStatus, UsageRecord, Visibility, WIRE_SCHEMA_VERSION,
    new_ulid,
};
use tapekeep_store::{
    ArchiveStore, CallerContext, NewHeartbeat, NewTokenParams, PageStart, PostgresStore,
    SessionFilter, SignalHitFilter, SqliteStore, StoreError,
};

const API: &str = "github.com/acme/api";
const WEB: &str = "github.com/acme/web";

struct Team {
    db: &'static str,
    store: Arc<dyn ArchiveStore>,
    prefix: String,
    owner: CallerContext,
    ann: CallerContext,
    bob: CallerContext,
    auditor: CallerContext,
}

fn person(handle: String, role: OperatorRole, team_id: &str) -> CallerContext {
    CallerContext {
        workspace_id: tapekeep_schema::DEFAULT_WORKSPACE_ID.into(),
        actor_type: "operator".into(),
        actor_id: format!("op_{handle}"),
        actor_handle: handle,
        role,
        team_ids: vec![team_id.to_string()],
        token_id: None,
        token_scope: None,
        allowed_repos: None,
    }
}

fn limited(caller: &CallerContext, repos: &[&str]) -> CallerContext {
    CallerContext {
        allowed_repos: Some(repos.iter().map(|r| (*r).to_string()).collect()),
        ..caller.clone()
    }
}

impl Team {
    async fn new(db: &'static str, store: Arc<dyn ArchiveStore>) -> Self {
        let prefix = new_ulid().to_ascii_lowercase();
        let short = &prefix[prefix.len() - 12..];
        let team = store
            .ensure_team(&format!("t{short}"), "Test", Visibility::Team)
            .await
            .unwrap();
        let handle = format!("own{short}");
        let phc = hash_password_sync(format!("pw-{short}"), HashParams::fast_for_tests()).unwrap();
        let op = store
            .create_operator(&handle, &phc, OperatorRole::Owner, &team.team_id)
            .await
            .unwrap();
        let mut owner = person(handle, OperatorRole::Owner, &team.team_id);
        owner.actor_id = op.operator_id;
        let who = |name: &str, role| person(format!("{name}{short}"), role, &team.team_id);
        Self {
            db,
            ann: who("ann", OperatorRole::Member),
            bob: who("bob", OperatorRole::Member),
            auditor: who("aud", OperatorRole::Auditor),
            store,
            prefix,
            owner,
        }
    }

    fn uid(&self, short: &str) -> String {
        format!("{}-{short}", self.prefix)
    }

    async fn upload(
        &self,
        by: &CallerContext,
        sessions: Vec<SessionUpsert>,
        events: Vec<EventRecord>,
    ) {
        let tok = mint_scoped_token(TokenScope::Ingest);
        self.store
            .insert_token(
                NewTokenParams {
                    token_id: &tok.token_id,
                    token_hash: &tok.token_hash,
                    token_prefix: &tok.prefix,
                    owner_operator_id: &self.owner.actor_id,
                    team_id: &by.team_ids[0],
                    actor_handle: &by.actor_handle,
                    scope: TokenScope::Ingest,
                    allowed_repos: None,
                    expires_at: None,
                },
                &self.owner,
            )
            .await
            .unwrap();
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
            .ingest_batch(&tok.token_hash, &new_ulid(), &batch)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", self.db));
    }

    fn session(&self, short: &str, repo: &str, visibility: Visibility) -> SessionUpsert {
        SessionUpsert {
            session_uid: self.uid(short),
            harness: HarnessKind::ClaudeCode,
            external_session_id: short.into(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some(format!("title of {short}")),
            repo_slug: Some(repo.into()),
            git_branch: Some("main".into()),
            cwd_hash: None,
            primary_model: Some("model-1".into()),
            visibility: Some(visibility),
            title_from_tool: false,
            started_at: at(0),
        }
    }

    fn event(&self, session: &str, n: i64) -> EventRecord {
        EventRecord {
            event_uid: self.uid(&format!("{session}-e{n:03}")),
            session_uid: self.uid(session),
            seq_num: n,
            parent_event_uid: None,
            event_kind: EventKind::AssistantMsg,
            role: Some("assistant".into()),
            model: Some("model-1".into()),
            occurred_at: at(n),
            text_body: format!("text {n}"),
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

    fn call(&self, session: &str, n: i64, tool: &str, status: ToolStatus) -> EventRecord {
        let failed = status == ToolStatus::Error;
        EventRecord {
            event_kind: EventKind::ToolResult,
            role: Some("tool".into()),
            tool_call: Some(ToolCallRecord {
                started_session_uid: None,
                call_id: Some(format!("call-{n}")),
                tool_name: tool.into(),
                status,
                exit_code: None,
                duration_ms: None,
                error_fingerprint: failed.then(|| "fp".into()),
                error_summary: failed.then(|| "exit code 101".into()),
            }),
            ..self.event(session, n)
        }
    }

    fn tokens(&self, session: &str, n: i64, fresh: i64, cached: i64) -> EventRecord {
        EventRecord {
            usage: Some(UsageRecord {
                dedup_key: self.uid(&format!("{session}-use{n}")),
                input_tokens: fresh,
                output_tokens: 10,
                cache_read_tokens: cached,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            ..self.event(session, n)
        }
    }

    async fn hits(&self, by: &CallerContext, signal: &str) -> Vec<SignalHit> {
        let filter = SignalHitFilter {
            signal: Some(signal.into()),
            session_uid: None,
            limit: 100,
        };
        let found = self.store.list_signal_hits(by, filter).await;
        found.unwrap_or_else(|e| panic!("{}: {signal}: {e}", self.db))
    }

    async fn sql(&self, by: &CallerContext, sql: &str) -> Vec<Vec<Value>> {
        let found = self.store.query_sql(by, sql, 1000).await;
        found
            .unwrap_or_else(|e| panic!("{}: {sql}: {e}", self.db))
            .rows
    }

    async fn sql_error(&self, by: &CallerContext, sql: &str) -> String {
        match self.store.query_sql(by, sql, 1000).await {
            Err(StoreError::InvalidInput(why)) => why,
            other => panic!("{}: expected InvalidInput, got {other:?}", self.db),
        }
    }

    // why: one session of every kind that somebody else must not see
    async fn fill(&self) {
        let failing = |s: &str| {
            let calls = (1..=3).map(|n| self.call(s, n, "Bash", ToolStatus::Error));
            calls.collect::<Vec<_>>()
        };
        for (name, by, repo, visibility) in [
            ("ann-team", &self.ann, API, Visibility::Team),
            ("ann-private", &self.ann, API, Visibility::Private),
            ("bob-team", &self.bob, WEB, Visibility::Team),
            ("bob-private", &self.bob, WEB, Visibility::Private),
        ] {
            let ses = self.session(name, repo, visibility);
            self.upload(by, vec![ses], failing(name)).await;
            let score = NewScore {
                session_uid: self.uid(name),
                event_uid: None,
                name: "correctness".into(),
                value_num: Some(0.5),
                label: None,
                source: ScoreSource::Human,
                comment: Some(format!("about {name}")),
            };
            self.store.create_score(by, score).await.unwrap();
        }
    }

    // why: whom each of these people may see, by the rule that also holds for `GET /v1/sessions`
    fn viewers(&self) -> Vec<(&'static str, CallerContext, Vec<&'static str>)> {
        vec![
            (
                "ann",
                self.ann.clone(),
                vec!["ann-private", "ann-team", "bob-team"],
            ),
            (
                "bob",
                self.bob.clone(),
                vec!["ann-team", "bob-private", "bob-team"],
            ),
            (
                "owner",
                self.owner.clone(),
                vec!["ann-private", "ann-team", "bob-private", "bob-team"],
            ),
            (
                "auditor",
                self.auditor.clone(),
                vec!["ann-private", "ann-team", "bob-private", "bob-team"],
            ),
            (
                "ann in api",
                limited(&self.ann, &[API]),
                vec!["ann-private", "ann-team"],
            ),
            ("ann in web", limited(&self.ann, &[WEB]), vec!["bob-team"]),
            ("ann in nothing", limited(&self.ann, &[]), vec![]),
        ]
    }
}

// why: ids sort by the millisecond in which they were made
async fn next_millisecond() {
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
}

fn at(minute: i64) -> DateTime<Utc> {
    Utc::now() - Duration::hours(3) + Duration::minutes(minute)
}

async fn teams() -> Vec<Team> {
    let mut found = vec![
        Team::new("sqlite", Arc::new(SqliteStore::open_in_memory().unwrap())).await,
        Team::new("sqlite file", Arc::new(sqlite_file())).await,
    ];
    if let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") {
        let store = PostgresStore::connect(&url).await.unwrap();
        found.push(Team::new("postgres", Arc::new(store)).await);
    }
    found
}

fn sqlite_file() -> SqliteStore {
    let dir = tempfile::tempdir().unwrap().keep();
    let store = SqliteStore::open(&dir.join("archive.db")).unwrap();
    #[cfg(unix)]
    std::fs::remove_dir_all(dir.join("none")).unwrap_err();
    store
}

fn texts(rows: &[Vec<Value>]) -> Vec<String> {
    let mut found: Vec<String> = rows
        .iter()
        .map(|row| row[0].as_str().unwrap_or("(null)").to_string())
        .collect();
    found.sort();
    found
}

#[tokio::test]
async fn span_numbers_are_stored_and_the_largest_copy_wins() {
    for t in teams().await {
        let mut first = t.event("spans", 1);
        first.duration_ms = Some(1200);
        first.cost_usd = Some(0.25);
        let mut again = t.event("spans", 1);
        again.duration_ms = Some(900);
        again.ttft_ms = Some(340);
        again.span_kind = Some("LLM".into());
        let mut absurd = t.event("spans", 2);
        absurd.duration_ms = Some(-5);
        absurd.cost_usd = Some(1e300);
        absurd.span_kind = Some("sk-live-something".into());
        let ses = t.session("spans", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], vec![first.clone(), absurd])
            .await;
        t.upload(&t.ann, vec![], vec![again]).await;
        t.upload(&t.ann, vec![], vec![first]).await;

        let uid = t.uid("spans");
        let page = t
            .store
            .get_session_page(&t.ann, &uid, false, 10, PageStart::Offset(0))
            .await
            .unwrap();
        let ev = &page.events[0];
        assert_eq!(ev.duration_ms, Some(1200), "{}", t.db);
        assert_eq!(ev.ttft_ms, Some(340), "{}", t.db);
        assert_eq!(ev.cost_usd, Some(0.25), "{}", t.db);
        assert_eq!(ev.span_kind.as_deref(), Some("llm"), "{}", t.db);
        let ev = &page.events[1];
        assert_eq!((ev.duration_ms, ev.cost_usd), (None, None), "{}", t.db);
        assert_eq!(ev.span_kind, None, "{}", t.db);
        assert_eq!(page.session.cost_usd, Some(0.25), "{}", t.db);
        assert!(page.session.duration_ms >= Some(60_000), "{}", t.db);
    }
}

#[tokio::test]
async fn a_list_of_sessions_shows_signals_scores_time_and_cost() {
    for t in teams().await {
        t.fill().await;
        let mut paid = t.event("ann-team", 9);
        paid.cost_usd = Some(0.5);
        let mut paid_too = t.event("ann-team", 10);
        paid_too.cost_usd = Some(0.75);
        t.upload(&t.ann, vec![], vec![paid, paid_too]).await;
        let score = |value| NewScore {
            session_uid: t.uid("ann-team"),
            event_uid: None,
            name: "tone".into(),
            value_num: value,
            label: Some("ok".into()),
            source: ScoreSource::Api,
            comment: None,
        };
        t.store
            .create_score(&t.bob, score(Some(1.0)))
            .await
            .unwrap();
        t.store.create_score(&t.bob, score(None)).await.unwrap();
        let filter = SessionFilter {
            limit: 50,
            ..SessionFilter::default()
        };
        let list = t.store.list_sessions(&t.ann, &filter).await.unwrap();
        assert_eq!(list.len(), 3, "{}", t.db);
        let ses = list
            .iter()
            .find(|s| s.session_uid == t.uid("ann-team"))
            .unwrap();
        assert_eq!(ses.signals.len(), 1, "{}: {:?}", t.db, ses.signals);
        assert_eq!(ses.signals[0].name, "retry-loop");
        assert_eq!(
            (ses.signals[0].severity.as_str(), ses.signals[0].count),
            ("high", 1)
        );
        assert_eq!(ses.avg_score, Some(0.75), "{}", t.db);
        assert_eq!(ses.cost_usd, Some(1.25), "{}", t.db);
        assert_eq!(ses.duration_ms.unwrap() / 60_000, 10, "{}", t.db);
        let quiet = t.session("quiet", API, Visibility::Team);
        t.upload(&t.ann, vec![quiet], vec![t.event("quiet", 1)])
            .await;
        let all = t.store.list_sessions(&t.ann, &filter).await.unwrap();
        assert_eq!(all.len(), 4, "{}", t.db);
        let hit: Vec<String> = list.iter().map(|s| s.session_uid.clone()).collect();
        for (signal, expected) in [
            ("retry-loop", hit.clone()),
            (ses.signals[0].signal_id.as_str(), hit),
            ("cache-thrash", vec![]),
            ("nothing", vec![]),
        ] {
            let filter = SessionFilter {
                signal: Some(signal.into()),
                ..filter.clone()
            };
            let kept = t.store.list_sessions(&t.ann, &filter).await.unwrap();
            let kept: Vec<String> = kept.into_iter().map(|s| s.session_uid).collect();
            assert_eq!(kept, expected, "{}: {signal}", t.db);
        }
    }
}

#[tokio::test]
async fn a_retry_loop_is_three_failures_in_a_row_of_one_tool() {
    use ToolStatus::{Error, Ok as Fine, Unknown};
    for t in teams().await {
        for (name, calls, expected) in [
            ("two", vec![("Bash", Error); 2], vec![]),
            ("three", vec![("Bash", Error); 3], vec![3]),
            ("five", vec![("Bash", Error); 5], vec![5]),
            (
                "broken",
                vec![
                    ("Bash", Error),
                    ("Bash", Error),
                    ("Bash", Fine),
                    ("Bash", Error),
                ],
                vec![],
            ),
            (
                "between",
                vec![
                    ("Bash", Error),
                    ("Read", Fine),
                    ("Bash", Error),
                    ("Bash", Unknown),
                    ("Bash", Error),
                ],
                vec![3],
            ),
            (
                "twice",
                [
                    vec![("Bash", Error); 3],
                    vec![("Bash", Fine)],
                    vec![("Bash", Error); 4],
                ]
                .concat(),
                vec![3, 4],
            ),
            (
                "mixed",
                vec![("Bash", Error), ("Read", Error), ("Edit", Error)],
                vec![],
            ),
        ] {
            let events: Vec<EventRecord> = calls
                .iter()
                .zip(1..)
                .map(|((tool, status), n)| t.call(name, n, tool, *status))
                .collect();
            let ses = t.session(name, API, Visibility::Team);
            t.upload(&t.ann, vec![ses], events).await;
            let filter = SignalHitFilter {
                signal: None,
                session_uid: Some(t.uid(name)),
                limit: 50,
            };
            let hits = t.store.list_signal_hits(&t.ann, filter).await.unwrap();
            let mut counts: Vec<i64> = hits
                .iter()
                .map(|h| h.detail_json["consecutive_errors"].as_i64().unwrap())
                .collect();
            counts.sort_unstable();
            assert_eq!(counts, expected, "{}: {name}", t.db);
            if name == "five" {
                assert_eq!(
                    hits[0].reason,
                    "Bash failed 5 times in a row with the same error: exit code 101"
                );
                assert_eq!(hits[0].event_uid, Some(t.uid("five-e001")));
                assert_eq!(hits[0].severity, "high");
            }
        }
    }
}

#[tokio::test]
async fn different_errors_are_no_loop_and_a_call_with_its_result_counts_once() {
    for t in teams().await {
        let mut other = t.call("errors", 2, "Bash", ToolStatus::Error);
        if let Some(tc) = &mut other.tool_call {
            tc.error_fingerprint = Some("another".into());
        }
        let events = vec![
            t.call("errors", 1, "Bash", ToolStatus::Error),
            other,
            t.call("errors", 3, "Bash", ToolStatus::Error),
        ];
        let ses = t.session("errors", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], events).await;
        assert!(t.hits(&t.ann, "retry-loop").await.is_empty(), "{}", t.db);

        let mut events = Vec::new();
        for n in 1..=2 {
            let mut asked = t.call("pairs", n * 2, "Bash", ToolStatus::Unknown);
            asked.event_kind = EventKind::ToolCall;
            asked.role = Some("assistant".into());
            let mut told = t.call("pairs", n * 2 + 1, "Bash", ToolStatus::Error);
            for ev in [&mut asked, &mut told] {
                if let Some(tc) = &mut ev.tool_call {
                    tc.call_id = Some(format!("pair-{n}"));
                    tc.status = ToolStatus::Error;
                    tc.error_fingerprint = Some("fp".into());
                }
            }
            events.extend([asked, told]);
        }
        let ses = t.session("pairs", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], events).await;
        assert!(t.hits(&t.ann, "retry-loop").await.is_empty(), "{}", t.db);
    }
}

#[tokio::test]
async fn hits_come_out_the_same_in_any_order_of_arrival() {
    for t in teams().await {
        let make = |name: &str| -> Vec<EventRecord> {
            let mut events: Vec<EventRecord> = (1..=8)
                .map(|n| {
                    let status = if n == 5 {
                        ToolStatus::Ok
                    } else {
                        ToolStatus::Error
                    };
                    t.call(name, n, "Bash", status)
                })
                .collect();
            events[2].files_touched = vec![FileTouchRecord {
                path_rel: "src/auth/login.rs".into(),
                op: FileOp::Edit,
            }];
            events[6].duration_ms = Some(61_000);
            events[1].duration_ms = Some(90_000);
            events[3].redaction_count = 2;
            events[7].redaction_count = 1;
            events
        };
        let mut outcomes = BTreeSet::new();
        for (name, order) in [
            ("forward", [0, 1, 2, 3, 4, 5, 6, 7]),
            ("back", [7, 6, 5, 4, 3, 2, 1, 0]),
            ("mixed", [4, 0, 7, 2, 5, 1, 6, 3]),
        ] {
            let events = make(name);
            t.upload(&t.ann, vec![t.session(name, API, Visibility::Team)], vec![])
                .await;
            for n in order {
                t.upload(&t.ann, vec![], vec![events[n].clone()]).await;
            }
            t.upload(&t.ann, vec![], events).await;
            let filter = SignalHitFilter {
                signal: None,
                session_uid: Some(t.uid(name)),
                limit: 50,
            };
            let hits = t.store.list_signal_hits(&t.ann, filter).await.unwrap();
            let mut told: Vec<String> = hits
                .iter()
                .map(|h| {
                    format!("{} {} {:?}", h.signal_name, h.reason, h.event_uid)
                        .replace(&t.uid(name), "")
                })
                .collect();
            told.sort();
            assert_eq!(told.len(), 5, "{}: {told:#?}", t.db);
            outcomes.insert(told);
        }
        assert_eq!(outcomes.len(), 1, "{}: {outcomes:#?}", t.db);
    }
}

#[tokio::test]
async fn cache_thrash_needs_many_tokens_and_few_cached_ones() {
    for t in teams().await {
        for (name, fresh, cached, is_hit) in [
            ("at-the-limit", 80_000, 0, false),
            ("over", 80_001, 0, true),
            ("a-quarter", 75_000, 25_000, false),
            ("less", 75_001, 24_999, true),
            ("cached", 10_000, 900_000, false),
        ] {
            let ses = t.session(name, API, Visibility::Team);
            t.upload(&t.ann, vec![ses], vec![t.tokens(name, 1, fresh, cached)])
                .await;
            let hits = t.hits(&t.ann, "cache-thrash").await;
            let found = hits.iter().any(|h| h.session_uid == t.uid(name));
            assert_eq!(found, is_hit, "{}: {name}", t.db);
        }
        t.upload(&t.ann, vec![], vec![t.tokens("over", 2, 0, 500_000)])
            .await;
        let hits = t.hits(&t.ann, "cache-thrash").await;
        assert!(
            hits.iter().all(|h| h.session_uid != t.uid("over")),
            "{}: a session that caches well by now is still listed",
            t.db
        );
    }
}

#[tokio::test]
async fn hidden_secrets_sensitive_paths_and_slow_steps_are_found() {
    for t in teams().await {
        let mut secret = t.event("secret", 1);
        secret.redaction_count = 3;
        let mut drift = t.event("drift", 1);
        drift.files_touched = ["db/migrations/7.sql", "src/lib.rs", "src/security/keys.rs"]
            .map(|p| FileTouchRecord {
                path_rel: p.into(),
                op: FileOp::Edit,
            })
            .to_vec();
        let mut slow = t.event("slow", 1);
        slow.ttft_ms = Some(5001);
        let mut slowest = t.call("slow", 2, "Bash", ToolStatus::Ok);
        if let Some(tc) = &mut slowest.tool_call {
            tc.duration_ms = Some(75_500);
        }
        let mut quick = t.event("quick", 1);
        quick.ttft_ms = Some(5000);
        quick.duration_ms = Some(60_000);
        quick.files_touched = vec![FileTouchRecord {
            path_rel: "src/main.rs".into(),
            op: FileOp::Read,
        }];
        let sessions = ["secret", "drift", "slow", "quick"]
            .map(|s| t.session(s, API, Visibility::Team))
            .to_vec();
        t.upload(&t.ann, sessions, vec![secret, drift, slow, slowest, quick])
            .await;

        let hits = t.hits(&t.ann, "secret-in-prompt").await;
        assert_eq!(hits.len(), 1, "{}", t.db);
        assert_eq!(hits[0].reason, "3 secrets hidden in 1 entry");
        assert_eq!(
            (hits[0].severity.as_str(), &hits[0].event_uid),
            ("high", &Some(t.uid("secret-e001")))
        );
        let hits = t.hits(&t.ann, "scope-drift").await;
        assert_eq!(hits.len(), 1, "{}", t.db);
        assert_eq!(
            hits[0].reason,
            "Touched db/migrations/7.sql, src/security/keys.rs"
        );
        assert_eq!(hits[0].detail_json["count"], 2);
        assert_eq!(
            hits[0].detail_json["event_uids"],
            json!([t.uid("drift-e001")])
        );
        let hits = t.hits(&t.ann, "latency-spike").await;
        assert_eq!(hits.len(), 1, "{}", t.db);
        assert_eq!(hits[0].reason, "Bash took 75.5 s (2 slow steps in all)");
        assert_eq!(hits[0].event_uid, Some(t.uid("slow-e002")));
        assert_eq!(
            hits[0].detail_json["event_uids"],
            json!([t.uid("slow-e001"), t.uid("slow-e002")])
        );
        assert_eq!(hits[0].severity, "medium");
    }
}

#[tokio::test]
async fn a_hit_happened_when_the_session_did() {
    for t in teams().await {
        let old = Utc::now() - Duration::days(3);
        let events: Vec<EventRecord> = (1..=4)
            .map(|n| EventRecord {
                occurred_at: old + Duration::minutes(n),
                ..t.call("old", n, "Bash", ToolStatus::Error)
            })
            .collect();
        let mut future = t.event("future", 1);
        future.occurred_at = Utc::now() + Duration::days(900);
        future.redaction_count = 1;
        let mut ses = t.session("old", API, Visibility::Team);
        ses.started_at = old;
        let next = t.session("future", API, Visibility::Team);
        t.upload(&t.ann, vec![ses, next], [events, vec![future]].concat())
            .await;
        let hits = t.hits(&t.ann, "retry-loop").await;
        let at = DateTime::parse_from_rfc3339(&hits[0].created_at).unwrap();
        assert_eq!((at.with_timezone(&Utc) - old).num_minutes(), 3, "{}", t.db);
        let hits = t.hits(&t.ann, "secret-in-prompt").await;
        assert!(hits[0].created_at <= Utc::now().to_rfc3339(), "{}", t.db);

        let rules = t.store.list_signal_rules(&t.ann).await.unwrap();
        let named = |name: &str| rules.iter().find(|r| r.rule.name == name).unwrap();
        let old = named("retry-loop");
        assert_eq!((old.hits_24h, old.hits_7d), (0, 1), "{}", t.db);
        assert_eq!(
            old.daily_7d.iter().position(|n| *n == 1),
            Some(4),
            "{}",
            t.db
        );
        assert_eq!(
            named("secret-in-prompt").daily_7d,
            [0, 0, 0, 0, 0, 0, 1],
            "{}",
            t.db
        );
    }
}

fn custom(name: &str, rule_json: Value) -> NewSignalRule {
    NewSignalRule {
        name: name.into(),
        description: "made for a test".into(),
        mode: SignalMode::Deterministic,
        rule_json,
        severity: Some("high".into()),
        enabled: None,
        webhook_url: Some("https://hooks.example.com/x".into()),
    }
}

#[tokio::test]
async fn owners_and_admins_change_rules_and_nobody_else_does() {
    for t in teams().await {
        let names = |rules: Vec<tapekeep_schema::observability::SignalRuleWithStats>| {
            rules.into_iter().map(|r| r.rule.name).collect::<Vec<_>>()
        };
        let built_in = [
            "retry-loop",
            "cache-thrash",
            "secret-in-prompt",
            "scope-drift",
            "latency-spike",
        ];
        assert_eq!(
            names(t.store.list_signal_rules(&t.ann).await.unwrap()),
            built_in,
            "{}",
            t.db
        );

        let two = json!({"kind": "retry_loop", "min_consecutive": 2});
        for by in [&t.ann, &t.auditor, &limited(&t.owner, &[API])] {
            let made = t
                .store
                .create_signal_rule(by, custom("mine", two.clone()))
                .await;
            assert!(matches!(made, Err(StoreError::Forbidden(_))), "{}", t.db);
            let off = SignalRulePatch {
                enabled: Some(false),
                ..SignalRulePatch::default()
            };
            let changed = t.store.update_signal_rule(by, "retry-loop", off).await;
            assert!(matches!(changed, Err(StoreError::Forbidden(_))), "{}", t.db);
            let deleted = t.store.delete_signal_rule(by, "retry-loop").await;
            assert!(matches!(deleted, Err(StoreError::Forbidden(_))), "{}", t.db);
        }

        let made = t
            .store
            .create_signal_rule(&t.owner, custom("two-in-a-row", two.clone()))
            .await
            .unwrap();
        assert!(made.rule.enabled && made.rule.signal_id.starts_with("sig_"));
        assert_eq!(
            made.rule.webhook_url.as_deref(),
            Some("https://hooks.example.com/x")
        );
        let seen = t.store.list_signal_rules(&t.ann).await.unwrap();
        assert_eq!(seen.len(), 6);
        assert_eq!(
            seen[5].rule.webhook_url, None,
            "{}: a member sees the webhook",
            t.db
        );
        let again = t
            .store
            .create_signal_rule(&t.owner, custom("two-in-a-row", two.clone()))
            .await;
        assert!(matches!(again, Err(StoreError::Conflict(_))), "{}", t.db);

        for (name, rule) in [
            ("bad", json!({"kind": "retry_loop", "min_consecutive": 1})),
            ("bad", json!({"kind": "sleep"})),
            ("bad", json!({"kind": "scope_drift", "paths": "("})),
            (
                "bad",
                json!({"kind": "scope_drift", "paths": "a{1000}{1000}{1000}"}),
            ),
            ("bad", json!({"kind": "latency_spike"})),
            ("bad", json!({"kind": "retry_loop", "typo": 3})),
            ("bad", json!(null)),
            ("Bad Name", two.clone()),
            ("", two.clone()),
        ] {
            let made = t
                .store
                .create_signal_rule(&t.owner, custom(name, rule.clone()))
                .await;
            assert!(
                matches!(made, Err(StoreError::InvalidInput(_))),
                "{}: {name} {rule}: {made:?}",
                t.db
            );
        }

        let ses = t.session("loops", API, Visibility::Team);
        let calls = |from: i64| {
            (from..from + 2)
                .map(|n| t.call("loops", n, "Bash", ToolStatus::Error))
                .collect()
        };
        t.upload(&t.ann, vec![ses], calls(1)).await;
        assert_eq!(t.hits(&t.ann, "two-in-a-row").await.len(), 1, "{}", t.db);
        assert_eq!(t.hits(&t.ann, "retry-loop").await.len(), 0, "{}", t.db);

        let patch = SignalRulePatch {
            enabled: Some(false),
            severity: Some("info".into()),
            webhook_url: Some(None),
            ..SignalRulePatch::default()
        };
        let id = made.rule.signal_id.clone();
        let changed = t
            .store
            .update_signal_rule(&t.owner, &id, patch.clone())
            .await
            .unwrap();
        assert_eq!(
            (changed.rule.enabled, changed.rule.severity.as_str()),
            (false, "info")
        );
        assert_eq!(
            (changed.rule.webhook_url, changed.rule.rule_json),
            (None, two)
        );
        t.store
            .update_signal_rule(&t.owner, "retry-loop", patch)
            .await
            .unwrap();
        t.upload(&t.ann, vec![], calls(3)).await;
        assert_eq!(
            t.hits(&t.ann, "retry-loop").await.len(),
            0,
            "{}: it was off",
            t.db
        );

        let kept = t.store.delete_signal_rule(&t.owner, "retry-loop").await;
        assert!(matches!(kept, Err(StoreError::Conflict(_))), "{}", t.db);
        assert_eq!(
            t.store
                .delete_signal_rule(&t.owner, "two-in-a-row")
                .await
                .unwrap(),
            id
        );
        assert_eq!(t.hits(&t.ann, "two-in-a-row").await.len(), 0, "{}", t.db);

        let mut llm = custom("tone-check", json!({"prompt": "Was it polite?"}));
        (llm.mode, llm.enabled) = (SignalMode::Llm, Some(true));
        let made = t.store.create_signal_rule(&t.owner, llm).await.unwrap();
        assert!(!made.rule.enabled, "{}", t.db);
        let on = SignalRulePatch {
            enabled: Some(true),
            ..SignalRulePatch::default()
        };
        let turned_on = t.store.update_signal_rule(&t.owner, "tone-check", on).await;
        assert!(
            matches!(turned_on, Err(StoreError::InvalidInput(_))),
            "{}",
            t.db
        );
    }
}

#[tokio::test]
async fn rules_of_one_team_mean_nothing_to_another() {
    for t in teams().await {
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        let rule = json!({"kind": "secret_in_prompt"});
        let made = t
            .store
            .create_signal_rule(&t.owner, custom("only-ours", rule))
            .await
            .unwrap();
        let off = SignalRulePatch {
            enabled: Some(false),
            ..SignalRulePatch::default()
        };
        t.store
            .update_signal_rule(&t.owner, "retry-loop", off.clone())
            .await
            .unwrap();
        let theirs = t.store.list_signal_rules(&other.owner).await.unwrap();
        assert_eq!(theirs.len(), 5, "{}", t.db);
        assert!(theirs.iter().all(|r| r.rule.enabled), "{}", t.db);
        for id in [made.rule.signal_id.as_str(), "only-ours"] {
            let changed = t
                .store
                .update_signal_rule(&other.owner, id, off.clone())
                .await;
            assert!(matches!(changed, Err(StoreError::NotFound(_))), "{}", t.db);
        }
        let calls = (1..=3)
            .map(|n| other.call("x", n, "Bash", ToolStatus::Error))
            .collect();
        other
            .upload(
                &other.ann,
                vec![other.session("x", API, Visibility::Team)],
                calls,
            )
            .await;
        assert_eq!(
            other.hits(&other.ann, "retry-loop").await.len(),
            1,
            "{}",
            t.db
        );
        assert_eq!(t.hits(&t.owner, "retry-loop").await.len(), 0, "{}", t.db);
    }
}

#[tokio::test]
async fn a_dry_run_reads_what_the_caller_may_read_and_stores_nothing() {
    for t in teams().await {
        let off = SignalRulePatch {
            enabled: Some(false),
            ..SignalRulePatch::default()
        };
        t.store
            .update_signal_rule(&t.owner, "retry-loop", off)
            .await
            .unwrap();
        t.fill().await;
        for (who, by, visible) in t.viewers() {
            let told = t.store.test_signal_rule(&by, "retry-loop").await.unwrap();
            let mut found: Vec<&str> = told
                .matches
                .iter()
                .map(|m| {
                    m.session_uid
                        .strip_prefix(&format!("{}-", t.prefix))
                        .unwrap()
                })
                .collect();
            found.sort_unstable();
            assert_eq!(found, visible, "{}: {who}", t.db);
            assert_eq!(told.sessions_scanned, i64::try_from(visible.len()).unwrap());
            assert_eq!(told.matched_count, told.sessions_scanned);
        }
        assert!(t.hits(&t.owner, "retry-loop").await.is_empty(), "{}", t.db);
    }
}

#[tokio::test]
async fn hits_and_scores_are_seen_with_their_session_only() {
    for t in teams().await {
        t.fill().await;
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        assert!(
            t.hits(&other.owner, "retry-loop").await.is_empty(),
            "{}",
            t.db
        );
        for (who, by, visible) in t.viewers() {
            let expected: Vec<String> = visible.iter().map(|s| t.uid(s)).collect();
            let mut found: Vec<String> = t
                .hits(&by, "retry-loop")
                .await
                .into_iter()
                .map(|h| h.session_uid)
                .collect();
            found.sort();
            assert_eq!(found, expected, "{}: {who}", t.db);
            let rules = t.store.list_signal_rules(&by).await.unwrap();
            assert_eq!(
                rules[0].hits_7d,
                i64::try_from(visible.len()).unwrap(),
                "{}: {who}",
                t.db
            );
            for name in ["ann-team", "ann-private", "bob-team", "bob-private"] {
                let scores = t.store.session_scores(&by, &t.uid(name)).await;
                if visible.contains(&name) {
                    let scores = scores.unwrap();
                    assert_eq!(
                        scores[0].comment,
                        Some(format!("about {name}")),
                        "{}: {who}",
                        t.db
                    );
                } else {
                    assert!(
                        matches!(scores, Err(StoreError::NotFound(_))),
                        "{}: {who} {name}",
                        t.db
                    );
                    let new = NewScore {
                        session_uid: t.uid(name),
                        event_uid: None,
                        name: "x".into(),
                        value_num: Some(1.0),
                        label: None,
                        source: ScoreSource::Api,
                        comment: None,
                    };
                    let made = t.store.create_score(&by, new).await;
                    assert!(
                        matches!(made, Err(StoreError::NotFound(_))),
                        "{}: {who} {name}",
                        t.db
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn scores_are_checked_and_deleted_by_the_right_people() {
    for t in teams().await {
        t.fill().await;
        let new = NewScore {
            session_uid: t.uid("ann-team"),
            event_uid: Some(t.uid("ann-team-e001")),
            name: " helpfulness ".into(),
            value_num: Some(0.9),
            label: Some("pass".into()),
            source: ScoreSource::Eval,
            comment: Some("  good  ".into()),
        };
        let made = t.store.create_score(&t.bob, new.clone()).await.unwrap();
        assert!(made.score_uid.starts_with("scr_"));
        assert_eq!(
            (made.name.as_str(), made.comment.as_deref()),
            ("helpfulness", Some("good"))
        );
        assert_eq!(made.actor_handle, t.bob.actor_handle);
        let stored = t
            .store
            .session_scores(&t.ann, &t.uid("ann-team"))
            .await
            .unwrap();
        assert_eq!(stored[0], made, "{}", t.db);

        let with = |change: fn(&mut NewScore)| {
            let mut score = new.clone();
            change(&mut score);
            score
        };
        for bad in [
            with(|s| s.name = "  ".into()),
            with(|s| s.name = "two\nlines".into()),
            with(|s| (s.value_num, s.label) = (None, None)),
            with(|s| (s.value_num, s.label) = (None, Some(" ".into()))),
            with(|s| s.value_num = Some(f64::NAN)),
            with(|s| s.comment = Some("x".repeat(10_001))),
        ] {
            let refused = t.store.create_score(&t.bob, bad.clone()).await;
            assert!(
                matches!(refused, Err(StoreError::InvalidInput(_))),
                "{}: {bad:?}",
                t.db
            );
        }
        let elsewhere = NewScore {
            event_uid: Some(t.uid("bob-team-e001")),
            ..new.clone()
        };
        let refused = t.store.create_score(&t.bob, elsewhere).await;
        assert!(matches!(refused, Err(StoreError::NotFound(_))), "{}", t.db);
        let secret = NewScore {
            comment: Some(format!("the key is {}{}", "github_pat_", "a1B2".repeat(9))),
            ..new.clone()
        };
        let refused = t.store.create_score(&t.bob, secret).await;
        assert!(
            matches!(refused, Err(StoreError::RedactionCanaryRejected(_))),
            "{}: {refused:?}",
            t.db
        );

        let deleted = t.store.delete_score(&t.ann, &made.score_uid).await;
        assert!(matches!(deleted, Err(StoreError::Forbidden(_))), "{}", t.db);
        let deleted = t
            .store
            .delete_score(&limited(&t.bob, &[WEB]), &made.score_uid)
            .await;
        assert!(matches!(deleted, Err(StoreError::NotFound(_))), "{}", t.db);
        t.store.delete_score(&t.bob, &made.score_uid).await.unwrap();
        let deleted = t.store.delete_score(&t.bob, &made.score_uid).await;
        assert!(matches!(deleted, Err(StoreError::NotFound(_))), "{}", t.db);
        t.store.create_score(&t.owner, new).await.unwrap();
        let private = t
            .store
            .session_scores(&t.owner, &t.uid("ann-private"))
            .await
            .unwrap();
        t.store
            .delete_score(&t.owner, &private[0].score_uid)
            .await
            .unwrap();

        let log = t.store.list_audit(&t.owner, 50).await.unwrap();
        for action in ["score.create", "score.delete", "session.audit_read_private"] {
            assert!(log.iter().any(|e| e.action == action), "{}: {action}", t.db);
        }
    }
}

fn direct(title: &str) -> NewDatasetItem {
    NewDatasetItem {
        title: Some(title.into()),
        input_json: Some(json!({"q": title})),
        expected_json: Some(json!({"equals": title})),
        ..NewDatasetItem::default()
    }
}

fn from_trace(session: String, event: Option<String>) -> NewDatasetItem {
    NewDatasetItem {
        source_session_uid: Some(session),
        source_event_uid: event,
        ..NewDatasetItem::default()
    }
}

fn dataset(name: &str) -> NewDataset {
    NewDataset {
        name: name.into(),
        description: Some("cases".into()),
    }
}

#[tokio::test]
async fn a_trace_becomes_a_case_with_its_question_and_answer() {
    for t in teams().await {
        let said = |n: i64, kind: EventKind, text: &str| EventRecord {
            event_kind: kind,
            text_body: text.into(),
            ..t.event("chat", n)
        };
        let mut ran = t.call("chat", 4, "Bash", ToolStatus::Error);
        ran.text_body = "exit code 101".into();
        let events = vec![
            said(1, EventKind::UserMsg, "Fix the login"),
            said(2, EventKind::AssistantMsg, "Which one?"),
            said(3, EventKind::UserMsg, "The one of the API"),
            ran,
            said(5, EventKind::AssistantMsg, "Done"),
        ];
        t.upload(
            &t.ann,
            vec![t.session("chat", API, Visibility::Team)],
            events,
        )
        .await;
        let set = t
            .store
            .create_dataset(&t.ann, dataset("fixes"))
            .await
            .unwrap();
        assert!(set.dataset_id.starts_with("ds_"));

        let whole = t
            .store
            .add_dataset_item(&t.ann, "fixes", from_trace(t.uid("chat"), None))
            .await
            .unwrap();
        assert_eq!(whole.title, "title of chat");
        assert_eq!(whole.input_json["text"], "Fix the login", "{}", t.db);
        assert_eq!(whole.expected_json["text"], "Done", "{}", t.db);
        assert_eq!(whole.metadata_json["harness"], "claude-code", "{}", t.db);
        assert_eq!(whole.metadata_json["repo_slug"], API);
        for (n, input, expected) in [
            (3, "The one of the API", "Done"),
            (4, "The one of the API", "exit code 101"),
            (2, "Fix the login", "Which one?"),
        ] {
            let event = Some(t.uid(&format!("chat-e{n:03}")));
            let item = t
                .store
                .add_dataset_item(&t.ann, &set.dataset_id, from_trace(t.uid("chat"), event))
                .await
                .unwrap();
            assert_eq!(item.input_json["text"], input, "{}: {n}", t.db);
            assert_eq!(item.expected_json["text"], expected, "{}: {n}", t.db);
        }
        let own = NewDatasetItem {
            input_json: Some(json!("my own input")),
            title: Some("Mine".into()),
            ..from_trace(t.uid("chat"), None)
        };
        let item = t
            .store
            .add_dataset_item(&t.ann, "fixes", own)
            .await
            .unwrap();
        assert_eq!(
            (item.input_json, item.expected_json),
            (json!("my own input"), Value::Null)
        );

        let sender = CallerContext {
            actor_type: "token".into(),
            token_scope: Some(TokenScope::Ingest),
            ..t.ann.clone()
        };
        let blind = t
            .store
            .add_dataset_item(&sender, "fixes", from_trace(t.uid("chat"), None))
            .await
            .unwrap();
        assert_eq!(
            (&blind.input_json, &blind.expected_json),
            (&Value::Null, &Value::Null)
        );
        let stored = t
            .store
            .list_dataset_items(&t.ann, "fixes", 100, None)
            .await
            .unwrap();
        assert_eq!(stored.len(), 6, "{}", t.db);
        assert!(stored.contains(&whole), "{}", t.db);
        let kept = stored
            .iter()
            .find(|i| i.item_uid == blind.item_uid)
            .unwrap();
        assert_eq!(kept.input_json["text"], "Fix the login", "{}", t.db);

        for bad in [
            NewDatasetItem::default(),
            from_trace(String::new(), Some(t.uid("chat-e001"))),
            NewDatasetItem {
                input_json: Some(json!("x".repeat(1_100_000))),
                ..direct("big")
            },
        ] {
            let refused = t.store.add_dataset_item(&t.ann, "fixes", bad).await;
            assert!(
                matches!(refused, Err(StoreError::InvalidInput(_))),
                "{}",
                t.db
            );
        }
        for missing in [
            from_trace(t.uid("nothing"), None),
            from_trace(t.uid("chat"), Some(t.uid("nothing"))),
        ] {
            let refused = t.store.add_dataset_item(&t.ann, "fixes", missing).await;
            assert!(matches!(refused, Err(StoreError::NotFound(_))), "{}", t.db);
        }
    }
}

#[tokio::test]
async fn cases_from_a_hidden_session_stay_hidden() {
    for t in teams().await {
        t.fill().await;
        t.store
            .create_dataset(&t.ann, dataset("shared"))
            .await
            .unwrap();
        for name in ["ann-team", "ann-private"] {
            let item = NewDatasetItem {
                input_json: Some(json!(name)),
                ..from_trace(t.uid(name), None)
            };
            t.store
                .add_dataset_item(&t.ann, "shared", item)
                .await
                .unwrap();
        }
        let hidden = t
            .store
            .add_dataset_item(&t.bob, "shared", from_trace(t.uid("ann-private"), None))
            .await;
        assert!(matches!(hidden, Err(StoreError::NotFound(_))), "{}", t.db);
        t.store
            .add_dataset_item(&t.bob, "shared", direct("open"))
            .await
            .unwrap();
        t.store
            .add_dataset_item(&limited(&t.bob, &[API]), "shared", direct("in api"))
            .await
            .unwrap();

        let results = |items: &[&str], all: &[tapekeep_schema::observability::DatasetItem]| {
            all.iter()
                .filter(|i| {
                    items.contains(
                        &i.input_json
                            .as_str()
                            .or(i.input_json["q"].as_str())
                            .unwrap(),
                    )
                })
                .map(|i| result(&i.item_uid, true))
                .collect::<Vec<_>>()
        };
        let all = t
            .store
            .list_dataset_items(&t.ann, "shared", 100, None)
            .await
            .unwrap();
        assert_eq!(all.len(), 4, "{}", t.db);
        let run = |results| NewEvalRun {
            dataset: "shared".into(),
            name: Some("run".into()),
            git_sha: None,
            model: None,
            baseline_run_uid: None,
            results,
        };
        let whole = run(results(
            &["ann-team", "ann-private", "open", "in api"],
            &all,
        ));
        let whole = t
            .store
            .create_eval_run(&t.ann, whole)
            .await
            .unwrap()
            .run
            .run_uid;
        let of_api = run(results(&["ann-team", "in api"], &all));
        let of_api = t
            .store
            .create_eval_run(&t.ann, of_api)
            .await
            .unwrap()
            .run
            .run_uid;

        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        for (who, by, cases, runs) in [
            ("ann", t.ann.clone(), 4, 2),
            ("bob", t.bob.clone(), 3, 2),
            ("auditor", t.auditor.clone(), 4, 2),
            ("bob in api", limited(&t.bob, &[API]), 2, 1),
            ("bob in both", limited(&t.bob, &[API, WEB]), 2, 1),
        ] {
            let items = t
                .store
                .list_dataset_items(&by, "shared", 100, None)
                .await
                .unwrap();
            assert_eq!(items.len(), cases, "{}: {who}", t.db);
            let sets = t.store.list_datasets(&by).await.unwrap();
            assert_eq!(sets.len(), 1, "{}: {who}", t.db);
            assert_eq!(
                sets[0].item_count,
                i64::try_from(cases).unwrap(),
                "{}: {who}",
                t.db
            );
            assert_eq!(sets[0].run_count, runs, "{}: {who}", t.db);
            assert_eq!(sets[0].latest_pass_rate, Some(1.0), "{}: {who}", t.db);
            let seen = t.store.eval_run(&by, &whole).await;
            if runs == 2 {
                assert_eq!(seen.unwrap().results.len(), cases, "{}: {who}", t.db);
            } else {
                assert!(
                    matches!(seen, Err(StoreError::NotFound(_))),
                    "{}: {who}",
                    t.db
                );
            }
            assert_eq!(
                t.store.eval_run(&by, &of_api).await.unwrap().results.len(),
                2,
                "{}: {who}",
                t.db
            );
        }
        for by in [
            &other.owner,
            &limited(&t.bob, &[WEB]),
            &limited(&t.bob, &[]),
        ] {
            assert!(
                t.store.list_datasets(by).await.unwrap().is_empty(),
                "{}",
                t.db
            );
            assert!(
                t.store
                    .list_eval_runs(by, None, 50)
                    .await
                    .unwrap()
                    .is_empty(),
                "{}",
                t.db
            );
            let items = t.store.list_dataset_items(by, "shared", 10, None).await;
            assert!(matches!(items, Err(StoreError::NotFound(_))), "{}", t.db);
            let run = t.store.eval_run(by, &of_api).await;
            assert!(matches!(run, Err(StoreError::NotFound(_))), "{}", t.db);
            let both = t.store.compare_eval_runs(by, &of_api, &whole).await;
            assert!(matches!(both, Err(StoreError::NotFound(_))), "{}", t.db);
        }
    }
}

fn result(item: &str, passed: bool) -> EvalCaseResult {
    EvalCaseResult {
        item_uid: item.into(),
        output_json: json!({"passed": passed}),
        passed,
        score_num: Some(if passed { 1.0 } else { 0.0 }),
        latency_ms: Some(1000),
        cost_usd: Some(0.1),
        error_text: None,
    }
}

#[tokio::test]
async fn two_runs_are_compared_case_by_case() {
    for t in teams().await {
        t.store
            .create_dataset(&t.ann, dataset("cases"))
            .await
            .unwrap();
        let mut ids = Vec::new();
        for n in 0..6 {
            let item = t
                .store
                .add_dataset_item(&t.ann, "cases", direct(&format!("case {n}")))
                .await
                .unwrap();
            ids.push(item.item_uid);
            next_millisecond().await;
        }
        let run = |results: Vec<EvalCaseResult>, baseline: Option<String>| NewEvalRun {
            dataset: "cases".into(),
            name: None,
            git_sha: Some("4f1c2ab".into()),
            model: Some("model-1".into()),
            baseline_run_uid: baseline,
            results,
        };
        let slow = |mut r: EvalCaseResult, ms| {
            (r.latency_ms, r.cost_usd) = (Some(ms), Some(0.3));
            r
        };
        let before = vec![
            result(&ids[0], true),
            result(&ids[1], false),
            slow(result(&ids[2], true), 9000),
            result(&ids[3], false),
            result(&ids[4], true),
        ];
        let after = vec![
            result(&ids[0], true),
            result(&ids[1], true),
            result(&ids[2], false),
            result(&ids[3], false),
            result(&ids[5], true),
        ];
        let base = t
            .store
            .create_eval_run(&t.ann, run(before, None))
            .await
            .unwrap();
        assert_eq!((base.run.total_cases, base.run.passed_cases), (5, 3));
        assert_eq!(
            (base.run.pass_rate, base.run.p95_ms),
            (0.6, Some(9000)),
            "{}",
            t.db
        );
        assert_eq!(base.run.total_cost_usd, Some(0.7), "{}", t.db);
        assert!(base.run.name.starts_with("cases 2"));
        let uid = Some(base.run.run_uid.clone());
        next_millisecond().await;
        let next = t
            .store
            .create_eval_run(&t.bob, run(after.clone(), uid.clone()))
            .await
            .unwrap();
        assert_eq!(next.run.baseline_run_uid, uid);
        assert_eq!(
            t.store.eval_run(&t.ann, &next.run.run_uid).await.unwrap(),
            next,
            "{}",
            t.db
        );

        let both = t
            .store
            .compare_eval_runs(&t.ann, &base.run.run_uid, &next.run.run_uid)
            .await
            .unwrap();
        use EvalCaseStatus::{Improved, New, Regressed, Removed, SameFail, SamePass};
        let statuses: Vec<EvalCaseStatus> = both.cases.iter().map(|c| c.status).collect();
        assert_eq!(
            statuses,
            [SamePass, Improved, Regressed, SameFail, Removed, New],
            "{}",
            t.db
        );
        assert_eq!(
            (both.pass_rate_delta, both.p95_ms_delta),
            (0.0, Some(-8000)),
            "{}",
            t.db
        );
        assert_eq!(both.cost_usd_delta, Some(-0.2), "{}", t.db);
        assert_eq!(both.cases[1].title, "case 1");
        assert_eq!(both.cases[1].input_json, json!({"q": "case 1"}));
        assert_eq!(both.cases[4].candidate, None);

        let runs = t
            .store
            .list_eval_runs(&t.ann, Some("cases"), 50)
            .await
            .unwrap();
        assert_eq!(runs, [next.run.clone(), base.run.clone()], "{}", t.db);
        assert_eq!(
            t.store.list_eval_runs(&t.ann, None, 1).await.unwrap().len(),
            1,
            "{}",
            t.db
        );

        let deleted = t.store.delete_dataset_item(&t.bob, "cases", &ids[0]).await;
        assert!(matches!(deleted, Err(StoreError::Forbidden(_))), "{}", t.db);
        t.store
            .delete_dataset_item(&t.owner, "cases", &ids[0])
            .await
            .unwrap();
        let left = t
            .store
            .list_dataset_items(&t.ann, "cases", 100, None)
            .await
            .unwrap();
        assert_eq!(left.len(), 5, "{}", t.db);
        let both = t
            .store
            .compare_eval_runs(&t.ann, &base.run.run_uid, &next.run.run_uid)
            .await
            .unwrap();
        assert_eq!(
            (both.cases.len(), &both.cases[0].input_json),
            (6, &Value::Null),
            "{}",
            t.db
        );

        for (bad, why) in [
            (run(vec![], None), "no results"),
            (
                run(vec![result(&ids[1], true), result(&ids[1], true)], None),
                "twice",
            ),
        ] {
            let refused = t.store.create_eval_run(&t.ann, bad).await;
            assert!(
                matches!(refused, Err(StoreError::InvalidInput(_))),
                "{}: {why}",
                t.db
            );
        }
        for (bad, why) in [
            (run(vec![result(&ids[0], true)], None), "a deleted case"),
            (run(vec![result("dsi_none", true)], None), "an unknown case"),
            (
                run(vec![result(&ids[1], true)], Some("evr_none".into())),
                "an unknown baseline",
            ),
        ] {
            let refused = t.store.create_eval_run(&t.ann, bad).await;
            assert!(
                matches!(refused, Err(StoreError::NotFound(_))),
                "{}: {why}",
                t.db
            );
        }
        assert_eq!(
            t.store
                .list_eval_runs(&t.ann, None, 50)
                .await
                .unwrap()
                .len(),
            2,
            "{}",
            t.db
        );
    }
}

#[tokio::test]
async fn datasets_have_unique_names_and_their_items_come_in_pages() {
    for t in teams().await {
        t.store
            .create_dataset(&t.ann, dataset("pages"))
            .await
            .unwrap();
        let again = t.store.create_dataset(&t.bob, dataset("pages")).await;
        assert!(matches!(again, Err(StoreError::Conflict(_))), "{}", t.db);
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        t.store
            .create_dataset(&other.ann, dataset("pages"))
            .await
            .unwrap();
        for bad in ["", "a/b", "ds_x", "two\nlines"] {
            let refused = t.store.create_dataset(&t.ann, dataset(bad)).await;
            assert!(
                matches!(refused, Err(StoreError::InvalidInput(_))),
                "{}: {bad}",
                t.db
            );
        }
        for n in 0..5 {
            t.store
                .add_dataset_item(&t.ann, "pages", direct(&format!("{n}")))
                .await
                .unwrap();
        }
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = t
                .store
                .list_dataset_items(&t.ann, "pages", 2, after.as_deref())
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            after = Some(last.item_uid.clone());
            seen.extend(page.into_iter().map(|i| i.item_uid));
        }
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!((seen.len(), &unique), (5, &seen), "{}", t.db);
    }
}

const COLUMNS_OF_VIEWS: [(&str, &str); 7] = [
    (
        "v_traces",
        "trace_uid, harness, actor_handle, repo_slug, git_branch, primary_model, title, started_at, event_count, error_count, input_tokens, output_tokens, cache_read_tokens, cache_hit_ratio, cost_usd, cost_estimated, duration_ms, redaction_count",
    ),
    (
        "v_spans",
        "span_uid, trace_uid, parent_span_uid, seq_num, event_kind, span_kind, role, model, tool_name, tool_status, occurred_at, duration_ms, ttft_ms, cost_usd, cost_estimated, input_tokens, output_tokens, cache_read_tokens, redaction_count",
    ),
    (
        "v_scores",
        "score_uid, trace_uid, span_uid, name, value_num, label, source, comment, actor_handle, created_at",
    ),
    (
        "v_signals",
        "signal_id, name, description, mode, severity, enabled, created_at",
    ),
    (
        "v_signal_hits",
        "hit_uid, signal_id, signal_name, trace_uid, span_uid, severity, reason, created_at",
    ),
    ("v_datasets", "dataset_id, name, description, created_at"),
    (
        "v_eval_runs",
        "run_uid, dataset_id, dataset_name, name, git_sha, model, total_cases, passed_cases, pass_rate, p95_ms, total_cost_usd, created_at",
    ),
];

#[tokio::test]
async fn the_views_have_the_columns_of_the_contract() {
    for t in teams().await {
        for (view, columns) in COLUMNS_OF_VIEWS {
            let found = t
                .store
                .query_sql(&t.ann, &format!("SELECT * FROM {view}"), 10)
                .await
                .unwrap();
            assert_eq!(found.columns.join(", "), columns, "{}: {view}", t.db);
            assert_eq!(found.backend, t.db.split(' ').next().unwrap());
            for column in columns.split(", ") {
                t.sql(&t.ann, &format!("SELECT {column}, a.{column} FROM {view} a WHERE {column} IS NOT NULL ORDER BY {column}")).await;
            }
        }
    }
}

#[tokio::test]
async fn sql_measures_traces_and_spans() {
    for t in teams().await {
        let mut asked = t.tokens("sql", 1, 300, 100);
        (asked.cost_usd, asked.ttft_ms) = (Some(0.125), Some(80));
        let mut ran = t.call("sql", 2, "Bash", ToolStatus::Ok);
        (ran.cost_usd, ran.duration_ms) = (Some(0.25), Some(7_200_000));
        ran.redaction_count = 2;
        ran.parent_event_uid = Some(t.uid("sql-e001"));
        let ses = t.session("sql", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], vec![asked, ran]).await;
        let rows = t
            .sql(
                &t.ann,
                "SELECT harness, repo_slug, event_count, ROUND(cost_usd, 2), cache_hit_ratio,
                        duration_ms, redaction_count
                 FROM v_traces WHERE started_at >= '2020-01-01'",
            )
            .await;
        assert_eq!(rows.len(), 1, "{}", t.db);
        assert_eq!(rows[0][0], "claude-code");
        assert_eq!(rows[0][2], 2);
        assert_eq!(rows[0][3].as_f64(), Some(0.38), "{}", t.db);
        assert_eq!(rows[0][4].as_f64(), Some(0.25), "{}", t.db);
        assert_eq!(
            (&rows[0][5], &rows[0][6]),
            (&json!(7_200_000), &json!(2)),
            "{}",
            t.db
        );
        let rows = t
            .sql(
                &t.ann,
                "SELECT p.span_uid, c.tool_name, c.span_kind, p.span_kind, p.input_tokens, c.duration_ms
                 FROM v_spans c JOIN v_spans p ON p.span_uid = c.parent_span_uid",
            )
            .await;
        let expected = json!([[t.uid("sql-e001"), "Bash", "tool", "llm", 300, 7_200_000]]);
        assert_eq!(json!(rows), expected, "{}", t.db);
        let rows = t
            .sql(
                &t.ann,
                "WITH per_tool AS (SELECT tool_name, COUNT(*) AS n FROM v_spans GROUP BY tool_name)
                 SELECT tool_name, n FROM per_tool WHERE tool_name IS NOT NULL ORDER BY n DESC",
            )
            .await;
        assert_eq!(json!(rows), json!([["Bash", 1]]), "{}", t.db);
        let rows = t
            .sql(
                &t.ann,
                "WITH Mine AS (SELECT * FROM v_spans) SELECT COUNT(*) FROM mine",
            )
            .await;
        assert_eq!(json!(rows), json!([[2]]), "{}", t.db);
    }
}

#[tokio::test]
async fn sql_shows_each_person_only_what_they_may_read() {
    for t in teams().await {
        t.fill().await;
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        other.fill().await;
        for (who, by, visible) in t.viewers() {
            let expected: Vec<String> = visible.iter().map(|s| t.uid(s)).collect();
            for sql in [
                "SELECT trace_uid FROM v_traces",
                "SELECT DISTINCT trace_uid FROM v_spans",
                "SELECT trace_uid FROM v_scores",
                "SELECT trace_uid FROM v_signal_hits",
                "SELECT DISTINCT trace_uid FROM (SELECT * FROM v_spans) AS s WHERE seq_num > 0 OR 1 = 1",
                "SELECT s.trace_uid FROM v_signal_hits h RIGHT JOIN v_scores s ON s.trace_uid = h.trace_uid",
                "WITH a AS (SELECT trace_uid FROM v_spans) SELECT trace_uid FROM a UNION SELECT trace_uid FROM v_traces",
            ] {
                let rows = t.sql(&by, sql).await;
                assert_eq!(texts(&rows), expected, "{}: {who}: {sql}", t.db);
            }
            let rows = t.sql(&by, "SELECT signal_id FROM v_signals").await;
            assert_eq!(rows.len(), 5, "{}: {who}", t.db);
            for name in ["ann-private", "bob-private", "ann-team", "bob-team"] {
                for view in ["v_traces", "v_spans", "v_scores", "v_signal_hits"] {
                    let sql = format!(
                        "SELECT COUNT(*) FROM {view} WHERE trace_uid = '{}'",
                        t.uid(name)
                    );
                    let count = t.sql(&by, &sql).await[0][0].as_i64().unwrap();
                    assert_eq!(
                        count > 0,
                        visible.contains(&name),
                        "{}: {who}: {view}",
                        t.db
                    );
                }
            }
        }
        let nobody = CallerContext {
            team_ids: vec![],
            ..t.owner.clone()
        };
        for (view, _) in COLUMNS_OF_VIEWS {
            let sql = format!("SELECT COUNT(*) FROM {view}");
            assert_eq!(t.sql(&nobody, &sql).await[0][0], 0, "{}: {view}", t.db);
        }
    }
}

// why: a condition that fails only on a certain text would tell, row by row, what a hidden session is called
#[tokio::test]
async fn an_error_in_a_condition_never_comes_from_a_hidden_row() {
    for t in teams().await {
        t.fill().await;
        let hidden = t.uid("bob-private");
        let span = format!("{hidden}-e001");
        for sql in [
            format!("SELECT COUNT(*) FROM v_traces WHERE FAIL_IF(trace_uid = '{hidden}')"),
            format!(
                "SELECT COUNT(*) FROM v_traces t JOIN v_spans s ON FAIL_IF(s.trace_uid = '{hidden}')"
            ),
            format!("SELECT COUNT(*) FROM v_spans WHERE FAIL_IF(trace_uid = '{hidden}')"),
            format!("SELECT COUNT(*) FROM v_spans WHERE FAIL_IF(span_uid = '{span}')"),
            format!(
                "SELECT COUNT(*) FROM v_spans WHERE span_uid = '{span}' AND FAIL_IF(tool_name = 'Bash' AND span_uid = '{span}')"
            ),
            format!(
                "SELECT COUNT(*) FROM v_spans WHERE trace_uid = '{hidden}' AND FAIL_IF(tool_name = 'Bash' AND trace_uid = '{hidden}')"
            ),
            format!(
                "SELECT COUNT(*) FROM v_spans WHERE span_uid IN ('{span}') AND FAIL_IF(seq_num = 1 AND span_uid = '{span}')"
            ),
            format!(
                "SELECT COUNT(*) FROM v_spans a JOIN v_spans b ON b.span_uid = '{span}' AND FAIL_IF(b.seq_num = 1 AND b.span_uid = '{span}')"
            ),
            format!(
                "SELECT COUNT(*) FROM v_traces t LEFT JOIN v_spans s ON s.trace_uid = '{hidden}' AND FAIL_IF(s.trace_uid = '{hidden}')"
            ),
            format!(
                "SELECT MAX(CASE WHEN FAIL_IF(s.trace_uid = '{hidden}') THEN 1 END) FROM v_spans s"
            ),
            format!("SELECT COUNT(*) FROM v_scores WHERE FAIL_IF(trace_uid = '{hidden}')"),
            "SELECT COUNT(*) FROM v_scores WHERE FAIL_IF(comment = 'about bob-private')".into(),
            format!("SELECT COUNT(*) FROM v_signal_hits WHERE FAIL_IF(trace_uid = '{hidden}')"),
        ] {
            let sql = with_failures(&sql, t.db);
            t.sql(&t.ann, &sql).await;
            t.sql_error(&t.bob, &sql).await;
        }
    }
}

// why: a division by zero is an error in PostgreSQL and nothing in SQLite, which has an overflow instead
fn with_failures(sql: &str, db: &str) -> String {
    let mut out = String::new();
    let mut rest = sql;
    while let Some(at) = rest.find("FAIL_IF(") {
        out.push_str(&rest[..at]);
        let inner = &rest[at + "FAIL_IF(".len()..];
        let end = inner.find(')').unwrap();
        out.push_str(&if db == "postgres" {
            format!("1 / (CASE WHEN {} THEN 0 ELSE 1 END) = 1", &inner[..end])
        } else {
            format!(
                "abs(CASE WHEN {} THEN -9223372036854775807 - 1 ELSE 1 END) = 1",
                &inner[..end]
            )
        });
        rest = &inner[end + 1..];
    }
    out + rest
}

#[tokio::test]
async fn sql_reads_nothing_but_the_views() {
    for t in teams().await {
        t.fill().await;
        for sql in [
            "SELECT * FROM operators",
            "SELECT password_hash FROM operators",
            "SELECT * FROM tokens",
            "SELECT * FROM operator_sessions",
            "SELECT * FROM audit_log",
            "SELECT * FROM sessions",
            "SELECT * FROM events",
            "SELECT text_body FROM v_spans",
            "SELECT raw_zstd FROM v_spans",
            "SELECT * FROM sqlite_master",
            "SELECT * FROM main.operators",
            "SELECT * FROM public.operators",
            "SELECT * FROM pg_authid",
            "SELECT * FROM information_schema.tables",
            "SELECT * FROM v_traces, operators",
            "SELECT 1 FROM v_traces WHERE 'x' IN operators",
            "SELECT * FROM (WITH tokens AS (SELECT 1 AS a) SELECT * FROM tokens) x",
            "INSERT INTO scores VALUES (1)",
            "UPDATE sessions SET title = 'x'",
            "DELETE FROM sessions",
            "WITH a AS (DELETE FROM sessions RETURNING *) SELECT * FROM a",
            "SELECT 1; DROP TABLE sessions",
            "PRAGMA query_only = OFF",
            "ATTACH DATABASE '/tmp/x' AS x",
            "SELECT load_extension('/tmp/x')",
            "SELECT pg_read_file('/etc/passwd')",
            "COPY sessions TO '/tmp/x'",
            "SELECT 1 FROM v_traces FOR UPDATE",
        ] {
            t.sql_error(&t.owner, sql).await;
        }
        assert_eq!(
            t.sql(&t.owner, "SELECT COUNT(*) FROM v_traces").await[0][0],
            4,
            "{}",
            t.db
        );
    }
}

#[tokio::test]
async fn sql_answers_have_limits() {
    for t in teams().await {
        t.fill().await;
        let ten = "SELECT s.span_uid FROM v_spans s";
        let few = t.store.query_sql(&t.owner, ten, 5).await.unwrap();
        assert_eq!(
            (few.rows.len(), few.row_count, few.truncated),
            (5, 5, true),
            "{}",
            t.db
        );
        let all = t.store.query_sql(&t.owner, ten, 12).await.unwrap();
        assert_eq!((all.row_count, all.truncated), (12, false), "{}", t.db);
        let many = "SELECT 1 FROM v_spans a, v_spans b, v_spans c";
        let most = t.store.query_sql(&t.owner, many, 5_000_000).await.unwrap();
        assert_eq!((most.row_count, most.truncated), (1000, true), "{}", t.db);
        let wrong = t
            .sql_error(&t.owner, "SELECT nothing_like_this FROM v_traces")
            .await;
        assert!(wrong.contains("nothing_like_this"), "{}: {wrong}", t.db);
        let log = t.store.list_audit(&t.owner, 5).await.unwrap();
        assert!(
            log[0].action == "sql.query" && log[0].outcome == "error",
            "{}",
            t.db
        );
        assert!(
            log[1].detail_json.contains("v_spans a"),
            "{}: {}",
            t.db,
            log[1].detail_json
        );
        let pat_query = format!("SELECT {}{} FROM v_traces", "github_pat_", "a1B2".repeat(9));
        t.sql_error(&t.owner, &pat_query).await;
        let log = t.store.list_audit(&t.owner, 1).await.unwrap();
        assert_eq!(log[0].outcome, "error", "{}", t.db);
        assert!(!log[0].detail_json.contains("github_pat_"), "{}", t.db);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_that_never_ends_is_stopped_and_others_go_on() {
    for t in teams().await {
        t.fill().await;
        let endless = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x > 0)
                       SELECT COUNT(*) FROM n";
        let start = std::time::Instant::now();
        let (stopped, listed) = tokio::join!(t.sql_error(&t.owner, endless), async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            t.store.list_datasets(&t.owner).await
        });
        assert!(stopped.contains("5 seconds"), "{}: {stopped}", t.db);
        assert!(
            start.elapsed().as_secs() < 30,
            "{}: {:?}",
            t.db,
            start.elapsed()
        );
        listed.unwrap();
        assert_eq!(
            t.sql(&t.owner, "SELECT COUNT(*) FROM v_traces").await[0][0],
            4,
            "{}",
            t.db
        );
    }
}

#[tokio::test]
async fn live_events_carry_what_happened_to_the_people_who_may_know() {
    for t in teams().await {
        let mut live = t.store.live_events().unwrap();
        t.fill().await;
        let mut seen: Vec<(String, &'static str, Value)> = Vec::new();
        while let Ok(event) = live.try_recv() {
            let body = serde_json::to_value(&event.body).unwrap();
            for (who, by, _) in t.viewers() {
                if event.is_visible_to(&by) {
                    seen.push((who.to_string(), event.name(), body.clone()));
                }
            }
        }
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        for (who, _, visible) in t.viewers() {
            for name in ["trace_ingested", "signal_hit", "score_created"] {
                let mut uids: Vec<String> = seen
                    .iter()
                    .filter(|(w, n, _)| w == who && *n == name)
                    .map(|(_, _, body)| body["session_uid"].as_str().unwrap().to_string())
                    .collect();
                uids.sort();
                let expected: Vec<String> = visible.iter().map(|s| t.uid(s)).collect();
                assert_eq!(uids, expected, "{}: {who}: {name}", t.db);
            }
        }
        let (_, _, trace) = seen
            .iter()
            .find(|(_, n, _)| *n == "trace_ingested")
            .unwrap();
        assert_eq!(trace["error_count"], 3, "{}", t.db);
        assert_eq!(
            trace["signals"][0]["name"], "retry-loop",
            "{}: {trace}",
            t.db
        );

        other.fill().await;
        while let Ok(event) = live.try_recv() {
            assert!(!event.is_visible_to(&t.owner), "{}", t.db);
        }
        t.upload(
            &t.ann,
            vec![],
            vec![t.call("ann-team", 1, "Bash", ToolStatus::Error)],
        )
        .await;
        assert!(live.try_recv().is_err(), "{}: a repeat is no news", t.db);
        t.store.end_live_events();
        assert!(t.store.live_events().is_none(), "{}", t.db);
    }
}

const PRICED: &str = "claude-opus-5-6";

impl Team {
    fn priced(&self, session: &str, n: i64, fresh: i64) -> EventRecord {
        EventRecord {
            model: Some(PRICED.into()),
            ..self.tokens(session, n, fresh, 0)
        }
    }

    async fn costs(&self, session: &str) -> (Vec<(Option<f64>, bool)>, (Option<f64>, bool)) {
        let start = PageStart::Offset(0);
        let uid = self.uid(session);
        let page = self
            .store
            .get_session_page(&self.ann, &uid, false, 50, start)
            .await
            .unwrap();
        let micros = |usd: Option<f64>| usd.map(|c| (c * 1e7).round() / 1e7);
        let events = page.events.iter();
        let events = events.map(|e| (micros(e.cost_usd), e.cost_estimated));
        let all = (micros(page.session.cost_usd), page.session.cost_estimated);
        (events.collect(), all)
    }

    async fn backfill(&self, by: &CallerContext, asked: BackfillRequest) -> [i64; 4] {
        let done = self.store.backfill_signals(by, asked).await;
        let done = done.unwrap_or_else(|e| panic!("{}: {e}", self.db));
        assert_eq!(done.prices_as_of, PRICES_AS_OF);
        [
            done.sessions_scanned,
            done.rules_evaluated,
            done.hits_added,
            done.costs_estimated,
        ]
    }
}

#[tokio::test]
async fn a_missing_cost_is_estimated_once_and_marked() {
    for t in teams().await {
        let first = t.priced("cost", 1, 1000);
        let mut same_reply = t.priced("cost", 2, 1000);
        same_reply.usage.clone_from(&first.usage);
        let unknown = t.tokens("cost", 3, 1000, 0);
        let mut empty = t.priced("cost", 4, 0);
        empty.usage.as_mut().unwrap().output_tokens = 0;
        let mut charged = t.priced("cost", 5, 1000);
        charged.cost_usd = Some(0.5);
        let ses = t.session("cost", API, Visibility::Team);
        let batch = vec![first.clone(), same_reply, unknown, empty, charged];
        t.upload(&t.ann, vec![ses], batch).await;
        let none = (None, false);
        let (events, all) = t.costs("cost").await;
        let expected = [(Some(0.0042), true), none, none, none, (Some(0.5), false)];
        assert_eq!(events, expected, "{}", t.db);
        assert_eq!(all, (Some(0.5042), true), "{}", t.db);
        let filter = SessionFilter {
            limit: 5,
            ..SessionFilter::default()
        };
        let list = t.store.list_sessions(&t.ann, &filter).await.unwrap();
        assert!(list[0].cost_estimated, "{}", t.db);
        let is_true = |v: &Value| *v == json!(true) || *v == json!(1);
        let traces = t.sql(&t.ann, "SELECT cost_estimated FROM v_traces").await;
        assert!(is_true(&traces[0][0]), "{}: {traces:?}", t.db);
        let spans = t
            .sql(
                &t.ann,
                "SELECT cost_estimated FROM v_spans ORDER BY seq_num",
            )
            .await;
        let marked: Vec<bool> = spans.iter().map(|row| is_true(&row[0])).collect();
        assert_eq!(marked, [true, false, false, false, false], "{}", t.db);

        let mut longer = first.clone();
        longer.usage.as_mut().unwrap().output_tokens = 1010;
        for again in [longer, first.clone()] {
            t.upload(&t.ann, vec![], vec![again]).await;
            let (events, _) = t.costs("cost").await;
            assert_eq!(events[0], (Some(0.0242), true), "{}", t.db);
        }

        let mut told = first.clone();
        told.cost_usd = Some(0.01);
        for again in [told, first] {
            t.upload(&t.ann, vec![], vec![again]).await;
            let (events, all) = t.costs("cost").await;
            assert_eq!(events[0], (Some(0.01), false), "{}", t.db);
            assert_eq!(all, (Some(0.51), false), "{}", t.db);
        }
    }
}

#[tokio::test]
async fn an_estimate_of_the_collector_stays_one_until_a_real_cost_arrives() {
    for t in teams().await {
        let mut guess = t.event("guess", 1);
        (guess.cost_usd, guess.cost_estimated) = (Some(0.3), Some(true));
        let mut flag_only = t.event("guess", 2);
        flag_only.cost_estimated = Some(true);
        let mut real = guess.clone();
        (real.cost_usd, real.cost_estimated) = (Some(0.2), None);
        let ses = t.session("guess", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], vec![guess.clone(), flag_only])
            .await;
        let (events, all) = t.costs("guess").await;
        assert_eq!(events, [(Some(0.3), true), (None, false)], "{}", t.db);
        assert_eq!(all, (Some(0.3), true), "{}", t.db);
        for again in [real, guess] {
            t.upload(&t.ann, vec![], vec![again]).await;
            let (events, _) = t.costs("guess").await;
            assert_eq!(events[0], (Some(0.2), false), "{}", t.db);
        }
    }
}

#[tokio::test]
async fn a_backfill_finds_what_a_new_rule_missed_and_adds_it_once() {
    for t in teams().await {
        t.fill().await;
        let rule = json!({"kind": "retry_loop", "min_consecutive": 2});
        let made = t
            .store
            .create_signal_rule(&t.owner, custom("two-failures", rule))
            .await;
        let signal_id = made.unwrap().rule.signal_id;
        assert!(t.hits(&t.owner, "two-failures").await.is_empty());
        let only = |rule: &str| BackfillRequest {
            rule_id: Some(rule.into()),
            ..BackfillRequest::default()
        };
        let mut live = t.store.live_events().unwrap();
        assert_eq!(
            t.backfill(&t.ann, only("retry-loop")).await,
            [3, 1, 0, 0],
            "{}",
            t.db
        );
        assert_eq!(
            t.backfill(&t.ann, only("two-failures")).await,
            [3, 1, 3, 0],
            "{}",
            t.db
        );
        assert_eq!(
            t.backfill(&t.ann, only(&signal_id)).await,
            [3, 1, 0, 0],
            "{}",
            t.db
        );
        let in_web = limited(&t.owner, &[WEB]);
        assert_eq!(
            t.backfill(&in_web, BackfillRequest::default()).await,
            [2, 6, 1, 0],
            "{}: what a person cannot see stays as it was",
            t.db
        );
        let all = BackfillRequest::default;
        assert_eq!(t.backfill(&t.owner, all()).await, [4, 6, 0, 0], "{}", t.db);
        assert_eq!(t.hits(&t.owner, "two-failures").await.len(), 4, "{}", t.db);
        assert!(live.try_recv().is_err(), "{}: old news", t.db);
        let one = BackfillRequest {
            limit: Some(1),
            ..all()
        };
        assert_eq!(t.backfill(&t.owner, one).await, [1, 6, 0, 0], "{}", t.db);

        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        assert_eq!(
            other.backfill(&other.owner, all()).await,
            [0, 5, 0, 0],
            "{}",
            t.db
        );
        let theirs = other
            .store
            .backfill_signals(&other.owner, only(&signal_id))
            .await;
        assert!(matches!(theirs, Err(StoreError::NotFound(_))), "{}", t.db);
        let off = SignalRulePatch {
            enabled: Some(false),
            ..SignalRulePatch::default()
        };
        t.store
            .update_signal_rule(&t.owner, "two-failures", off)
            .await
            .unwrap();
        assert_eq!(t.backfill(&t.owner, all()).await, [4, 5, 0, 0], "{}", t.db);
        let limit = |n| BackfillRequest {
            limit: Some(n),
            ..all()
        };
        for bad in [only("two-failures"), only(" "), limit(0), limit(5001)] {
            let refused = t.store.backfill_signals(&t.owner, bad.clone()).await;
            assert!(
                matches!(refused, Err(StoreError::InvalidInput(_))),
                "{}: {bad:?}",
                t.db
            );
        }
        let audit = t.store.list_audit(&t.owner, 50).await.unwrap();
        let noted = audit.iter().filter(|e| e.action == "signals.backfill");
        assert_eq!(noted.count(), 4, "{}", t.db);
    }
}

#[tokio::test]
async fn a_backfill_of_many_sessions_reaches_all_of_them() {
    for t in teams().await {
        let names: Vec<String> = (0..60).map(|n| format!("many{n:02}")).collect();
        let sessions = names.iter().map(|n| t.session(n, API, Visibility::Team));
        let events = names.iter().flat_map(|name| {
            (1..=2)
                .map(|n| t.call(name, n, "Bash", ToolStatus::Error))
                .collect::<Vec<_>>()
        });
        t.upload(&t.ann, sessions.collect(), events.collect()).await;
        let rule = json!({"kind": "retry_loop", "min_consecutive": 2});
        t.store
            .create_signal_rule(&t.owner, custom("two-failures", rule))
            .await
            .unwrap();
        let all = BackfillRequest::default;
        assert_eq!(
            t.backfill(&t.owner, all()).await,
            [60, 6, 60, 0],
            "{}",
            t.db
        );
        assert_eq!(t.backfill(&t.owner, all()).await, [60, 6, 0, 0], "{}", t.db);
    }
}

fn beat(client: &str, status: CollectorStatus) -> NewHeartbeat {
    NewHeartbeat {
        client_id: Some(client.into()),
        status,
        collector_version: Some("1.1.1".into()),
    }
}

impl Team {
    async fn states(&self, by: &CallerContext) -> Vec<(String, RecordingState, i64)> {
        let found = self.store.collectors_status(by).await.unwrap();
        assert_eq!(found.stale_after_secs, 180);
        assert_eq!(found.self_handle, by.actor_handle);
        assert!(found.developers[0].is_self, "{}", self.db);
        assert_eq!(found.developers.iter().filter(|d| d.is_self).count(), 1);
        let short = &self.prefix[self.prefix.len() - 12..];
        let mut states: Vec<_> = found
            .developers
            .iter()
            .map(|d| {
                let name = d.actor_handle.trim_end_matches(short);
                (name.to_string(), d.state, d.active_collectors)
            })
            .collect();
        states.sort_by(|a, b| a.0.cmp(&b.0));
        states
    }
}

#[tokio::test]
async fn each_person_shows_whether_they_record() {
    use RecordingState::{Never, Recording, Stopped};
    let is = |name: &str, state, active| (name.to_string(), state, active);
    for t in teams().await {
        assert_eq!(
            t.states(&t.ann).await,
            [is("ann", Never, 0), is("own", Never, 0)],
            "{}",
            t.db
        );
        for client in ["laptop", "desktop"] {
            let told = beat(client, CollectorStatus::Active);
            t.store.note_heartbeat(&t.ann, told).await.unwrap();
        }
        let ses = t.session("up", WEB, Visibility::Private);
        t.upload(&t.bob, vec![ses], vec![t.event("up", 1)]).await;
        let expected = [
            is("ann", Recording, 2),
            is("bob", Recording, 1),
            is("own", Never, 0),
        ];
        assert_eq!(t.states(&t.owner).await, expected, "{}", t.db);
        let found = t.store.collectors_status(&t.bob).await.unwrap();
        assert!(found.developers[0].last_upload_at.is_some(), "{}", t.db);
        let ann = found
            .developers
            .iter()
            .find(|d| d.actor_handle == t.ann.actor_handle);
        assert!(ann.unwrap().last_upload_at.is_none(), "{}", t.db);

        for client in ["laptop", "desktop"] {
            let told = beat(client, CollectorStatus::Stopped);
            t.store.note_heartbeat(&t.ann, told).await.unwrap();
        }
        assert_eq!(t.states(&t.ann).await[0], is("ann", Stopped, 0), "{}", t.db);

        let in_api = limited(&t.ann, &[API]);
        assert_eq!(
            t.states(&in_api).await,
            [is("ann", Stopped, 0)],
            "{}: only people of these repos",
            t.db
        );
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        let theirs = t.store.collectors_status(&other.owner).await.unwrap();
        assert_eq!(theirs.developers.len(), 1, "{}", t.db);
        for bad in ["a\nb", &"x".repeat(129)] {
            let told = beat(bad, CollectorStatus::Active);
            let refused = t.store.note_heartbeat(&t.ann, told).await;
            assert!(
                matches!(refused, Err(StoreError::InvalidInput(_))),
                "{}",
                t.db
            );
        }
        for n in 0..60 {
            let told = beat(&format!("c{n}"), CollectorStatus::Active);
            t.store.note_heartbeat(&t.ann, told).await.unwrap();
        }
        assert_eq!(
            t.states(&t.ann).await[0],
            is("ann", Recording, 50),
            "{}",
            t.db
        );
    }
}

const TO_VERSION_1_0_8: &str = "
DROP TABLE eval_results; DROP TABLE eval_runs; DROP TABLE dataset_items; DROP TABLE datasets;
DROP TABLE signal_hits; DROP TABLE signal_rules; DROP TABLE scores; DROP TABLE signal_proposals;
DROP INDEX idx_events_session_spans;
ALTER TABLE events DROP COLUMN duration_ms; ALTER TABLE events DROP COLUMN ttft_ms;
ALTER TABLE events DROP COLUMN cost_usd; ALTER TABLE events DROP COLUMN span_kind;
ALTER TABLE events DROP COLUMN cost_estimated; DROP TABLE collector_heartbeats;
";

async fn check_upgraded(t: &Team, before: &tapekeep_store::SessionDetail) {
    let rules = t.store.list_signal_rules(&t.owner).await.unwrap();
    assert_eq!(rules.len(), 5, "{}", t.db);
    let uid = t.uid("old");
    let start = PageStart::Offset(0);
    let after = t
        .store
        .get_session_page(&t.ann, &uid, true, 50, start)
        .await
        .unwrap();
    assert_eq!(after.events.len(), 3, "{}", t.db);
    let texts = |p: &tapekeep_store::SessionDetail| {
        p.events
            .iter()
            .map(|e| {
                (
                    e.event_uid.clone(),
                    e.text_body.clone(),
                    e.raw_verbatim_json.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(texts(&after), texts(before), "{}", t.db);
    assert_eq!(after.session.title, before.session.title, "{}", t.db);
    let mut slow = t.call("old", 4, "Bash", ToolStatus::Error);
    slow.duration_ms = Some(61_000);
    t.upload(&t.ann, vec![], vec![slow]).await;
    assert_eq!(t.hits(&t.ann, "latency-spike").await.len(), 1, "{}", t.db);
    let hits = t.hits(&t.ann, "retry-loop").await;
    assert_eq!(hits[0].detail_json["consecutive_errors"], 4, "{}", t.db);
    let rows = t
        .sql(&t.ann, "SELECT COUNT(*), MAX(duration_ms) FROM v_spans")
        .await;
    assert_eq!(json!(rows), json!([[4, 61_000]]), "{}", t.db);
}

async fn old_session(t: &Team) -> tapekeep_store::SessionDetail {
    let events = (1..=3)
        .map(|n| t.call("old", n, "Bash", ToolStatus::Error))
        .collect();
    t.upload(
        &t.ann,
        vec![t.session("old", API, Visibility::Private)],
        events,
    )
    .await;
    let start = PageStart::Offset(0);
    t.store
        .get_session_page(&t.ann, &t.uid("old"), true, 50, start)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_archive_of_version_1_0_8_keeps_everything_and_gets_the_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let open = || Arc::new(SqliteStore::open(&path).unwrap());
    let mut t = Team::new("sqlite file", open()).await;
    let before = old_session(&t).await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("{TO_VERSION_1_0_8} PRAGMA user_version = 6;"))
        .unwrap();
    t.store = open();
    t.store = open();
    check_upgraded(&t, &before).await;
    let off = SignalRulePatch {
        enabled: Some(false),
        severity: Some("info".into()),
        ..SignalRulePatch::default()
    };
    t.store
        .update_signal_rule(&t.owner, "retry-loop", off)
        .await
        .unwrap();
    t.store = open();
    let rules = t.store.list_signal_rules(&t.owner).await.unwrap();
    assert_eq!(
        (rules.len(), rules[0].rule.enabled),
        (5, false),
        "a start undid a change"
    );
}

#[tokio::test]
async fn a_postgres_archive_of_version_1_0_8_keeps_everything_and_gets_the_rules() {
    let Ok(shared) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        return;
    };
    let run = async |url: &str, sql: &[&str]| {
        let (db, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        for sql in sql {
            db.batch_execute(sql).await.unwrap();
        }
    };
    let make = [
        "DROP DATABASE IF EXISTS upgrade_v2_test",
        "CREATE DATABASE upgrade_v2_test",
    ];
    run(&shared, &make).await;
    let url = shared.replace("/postgres", "/upgrade_v2_test");
    assert_ne!(url, shared, "the address must end in /postgres");
    let open = async || Arc::new(PostgresStore::connect(&url).await.unwrap());
    let mut t = Team::new("postgres", open().await).await;
    let before = old_session(&t).await;
    let views = "DROP VIEW tk_sql_traces, tk_sql_spans, tk_sql_scores, tk_sql_signals,
                           tk_sql_signal_hits, tk_sql_datasets, tk_sql_eval_runs";
    let version = "DELETE FROM tapekeep_schema_migrations WHERE version >= 10";
    run(&url, &[views, TO_VERSION_1_0_8, version]).await;
    // why: several servers may start on one database at once
    let (first, second) = tokio::join!(open(), open());
    t.store = second;
    drop(first);
    check_upgraded(&t, &before).await;
    let off = SignalRulePatch {
        enabled: Some(false),
        ..SignalRulePatch::default()
    };
    t.store
        .update_signal_rule(&t.owner, "retry-loop", off)
        .await
        .unwrap();
    t.store = open().await;
    let rules = t.store.list_signal_rules(&t.owner).await.unwrap();
    assert_eq!(
        (rules.len(), rules[0].rule.enabled),
        (5, false),
        "a start undid a change"
    );
}

const TO_VERSION_1_1_0: &str = "
DROP INDEX idx_events_session_spans;
UPDATE events SET cost_usd = NULL;
ALTER TABLE events DROP COLUMN cost_estimated; DROP TABLE collector_heartbeats;
DROP TABLE signal_proposals;
CREATE INDEX idx_events_session_spans
    ON events(session_uid, redaction_count, duration_ms, ttft_ms, cost_usd);
DELETE FROM signal_hits;
";

async fn check_upgraded_from_1_1_0(t: &Team) {
    let none = (None, false);
    assert_eq!(t.costs("old").await.0, [none; 4], "{}", t.db);
    assert!(t.hits(&t.ann, "retry-loop").await.is_empty());
    let without_costs = BackfillRequest {
        include_costs: Some(false),
        ..BackfillRequest::default()
    };
    let all = BackfillRequest::default;
    let first = t.backfill(&t.ann, without_costs).await;
    assert_eq!(first, [1, 5, 1, 0], "{}", t.db);
    assert_eq!(t.backfill(&t.ann, all()).await, [1, 5, 0, 1], "{}", t.db);
    assert_eq!(t.backfill(&t.ann, all()).await, [1, 5, 0, 0], "{}", t.db);
    let (events, all) = t.costs("old").await;
    assert_eq!(events[3], (Some(0.0042), true), "{}", t.db);
    assert_eq!(all, (Some(0.0042), true), "{}", t.db);
    let told = beat("laptop", CollectorStatus::Active);
    t.store.note_heartbeat(&t.ann, told).await.unwrap();
    let views = "SELECT t.cost_estimated, s.cost_estimated FROM v_traces t
                 JOIN v_spans s ON s.trace_uid = t.trace_uid WHERE s.cost_usd > 0";
    assert_eq!(t.sql(&t.ann, views).await.len(), 1, "{}", t.db);
}

async fn session_of_1_1_0(t: &Team) {
    old_session(t).await;
    t.upload(&t.ann, vec![], vec![t.priced("old", 4, 1000)])
        .await;
}

#[tokio::test]
async fn an_archive_of_version_1_1_0_learns_of_estimates_and_collectors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let open = || Arc::new(SqliteStore::open(&path).unwrap());
    let mut t = Team::new("sqlite file", open()).await;
    session_of_1_1_0(&t).await;
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(&format!("{TO_VERSION_1_1_0} PRAGMA user_version = 7;"))
        .unwrap();
    t.store = open();
    t.store = open();
    check_upgraded_from_1_1_0(&t).await;
    let index = "SELECT sql FROM sqlite_master WHERE name = 'idx_events_session_spans'";
    let index: String = db.query_row(index, [], |row| row.get(0)).unwrap();
    assert!(index.contains("cost_estimated"), "{index}");
}

#[tokio::test]
async fn a_postgres_archive_of_version_1_1_0_learns_of_estimates_and_collectors() {
    let Ok(shared) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        return;
    };
    let connect = async |url: &str| {
        let (db, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        db
    };
    let admin = connect(&shared).await;
    for sql in [
        "DROP DATABASE IF EXISTS upgrade_v11_test",
        "CREATE DATABASE upgrade_v11_test",
    ] {
        admin.batch_execute(sql).await.unwrap();
    }
    let url = shared.replace("/postgres", "/upgrade_v11_test");
    assert_ne!(url, shared, "the address must end in /postgres");
    let open = async || Arc::new(PostgresStore::connect(&url).await.unwrap());
    let mut t = Team::new("postgres", open().await).await;
    session_of_1_1_0(&t).await;
    let db = connect(&url).await;
    for sql in [
        "DROP VIEW tk_sql_traces, tk_sql_spans",
        TO_VERSION_1_1_0,
        "CREATE VIEW tk_sql_traces AS SELECT cost_usd, duration_ms FROM events",
        "CREATE VIEW tk_sql_spans AS SELECT cost_usd, duration_ms FROM events",
        "DELETE FROM tapekeep_schema_migrations WHERE version >= 11",
    ] {
        db.batch_execute(sql).await.unwrap();
    }
    let (first, second) = tokio::join!(open(), open());
    t.store = second;
    drop(first);
    check_upgraded_from_1_1_0(&t).await;
    let index = "SELECT indexdef FROM pg_indexes WHERE indexname = 'idx_events_session_spans'";
    let index: String = db.query_one(index, &[]).await.unwrap().get(0);
    assert!(index.contains("cost_estimated"), "{index}");
}

#[tokio::test]
async fn one_secret_in_many_places_is_counted_once() {
    for t in teams().await {
        let key = "[REDACTED:openai_key:0a1b2c3d]";
        let mut events: Vec<EventRecord> = (1..=4).map(|n| t.event("keys", n)).collect();
        for (n, text, count) in [
            (1, format!("use {key} here"), 2),
            (
                2,
                format!("{key} and [REDACTED:aws_access_key:99887766]"),
                4,
            ),
            (3, "nothing left to see".into(), 1),
            (4, format!("somebody quotes {key}"), 0),
        ] {
            events[n - 1].text_body = text;
            events[n - 1].redaction_count = count;
        }
        let ses = t.session("keys", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], events).await;
        let hits = t.hits(&t.ann, "secret-in-prompt").await;
        assert_eq!(hits.len(), 1, "{}", t.db);
        assert_eq!(
            hits[0].reason, "3 secrets hidden in 3 entries, masked 7 times",
            "{}",
            t.db
        );
        assert_eq!(hits[0].event_uid, Some(t.uid("keys-e001")), "{}", t.db);
        let uids = [1, 2, 3].map(|n| t.uid(&format!("keys-e00{n}")));
        assert_eq!(
            hits[0].detail_json,
            json!({
                "distinct_secrets": 3, "redaction_count": 7, "events": 3, "event_uids": uids,
                "secret_kinds": { "openai_key": 1, "aws_access_key": 1 },
            }),
            "{}",
            t.db
        );
    }
}

impl Team {
    async fn preview(&self, by: &CallerContext, rule_json: Value) -> SignalPreview {
        let asked = SignalPreviewRequest {
            rule_json: rule_json.clone(),
            ..SignalPreviewRequest::default()
        };
        let found = self.store.preview_signal(by, asked).await;
        found.unwrap_or_else(|e| panic!("{}: {rule_json}: {e}", self.db))
    }

    // why: the audit log of a team names only people who have an account in it
    async fn register(&mut self) {
        for who in [&mut self.ann, &mut self.bob, &mut self.auditor] {
            let made = self
                .store
                .create_operator(&who.actor_handle, "phc", who.role, &who.team_ids[0])
                .await;
            who.actor_id = made.unwrap().operator_id;
        }
    }

    async fn audited(&self, action: &str) -> usize {
        let log = self.store.list_audit(&self.owner, 1000).await.unwrap();
        let of_team = |e: &&tapekeep_store::AuditEntry| {
            e.action == action
                && e.actor_handle
                    .ends_with(&self.prefix[self.prefix.len() - 12..])
        };
        log.iter().filter(of_team).count()
    }
}

#[tokio::test]
async fn an_event_rule_finds_kinds_tools_statuses_and_text() {
    for t in teams().await {
        let mut call = t.call("ev", 1, "bash", ToolStatus::Unknown);
        call.event_kind = EventKind::ToolCall;
        call.role = Some("assistant".into());
        call.text_body = "first line\nrm   -rf build/\nlast line".into();
        // why: the archive stores a failed result as kind `error`
        let mut failed = t.call("ev", 2, "bash", ToolStatus::Error);
        failed.event_kind = EventKind::Error;
        failed.text_body = "no".into();
        let fine = t.call("ev", 3, "Read", ToolStatus::Ok);
        let mut note = t.event("ev", 4);
        note.event_kind = EventKind::Meta;
        note.text_body = "RM -RF is only mentioned".into();
        let ses = t.session("ev", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], vec![call, failed, fine, note])
            .await;
        let rules = [
            (
                json!({"text_pattern": "rm\\s+-rf"}),
                vec![1],
                "Matched 1 tool_call span (bash): rm -rf build/",
            ),
            (
                json!({"text_pattern": "(?i)rm\\s+-rf"}),
                vec![1, 4],
                "Matched 2 spans: rm -rf build/",
            ),
            (
                json!({"text_pattern": "exit code \\d+"}),
                vec![2],
                "Matched 1 error span (bash): exit code 101",
            ),
            (
                json!({"tool_name": "^(bash|shell)$"}),
                vec![1, 2],
                "Matched 2 spans (bash): first line rm -rf build/ last line",
            ),
            (
                json!({"tool_status": "error"}),
                vec![2],
                "Matched 1 error span (bash): no",
            ),
            (
                json!({"tool_status": "ok"}),
                vec![3],
                "Matched 1 tool_result span (Read): text 3",
            ),
            (
                json!({"event_kinds": ["tool_result"], "tool_status": "error"}),
                vec![2],
                "Matched 1 error span (bash): no",
            ),
            (
                json!({"event_kinds": ["tool_result"]}),
                vec![2, 3],
                "Matched 2 spans: no",
            ),
            (
                json!({"event_kinds": ["tool_call"]}),
                vec![1],
                "Matched 1 tool_call span (bash): first line rm -rf build/ last line",
            ),
            (
                json!({"event_kinds": ["error"]}),
                vec![2],
                "Matched 1 error span (bash): no",
            ),
            (
                json!({"event_kinds": ["summary"]}),
                vec![4],
                "Matched 1 meta span: RM -RF is only mentioned",
            ),
            (
                json!({"event_kinds": [], "tool_name": "Read", "min_matches": 1}),
                vec![3],
                "Matched 1 tool_result span (Read): text 3",
            ),
            (json!({"tool_name": "bash", "min_matches": 3}), vec![], ""),
            (json!({"event_kinds": ["thinking"]}), vec![], ""),
        ];
        for (mut rule, found, reason) in rules {
            rule["kind"] = json!("event_match");
            let told = t.preview(&t.ann, rule.clone()).await;
            assert_eq!(told.sessions_scanned, 1, "{}: {rule}", t.db);
            let uid = found.first().map(|n| t.uid(&format!("ev-e00{n}")));
            let reasons: Vec<_> = told
                .matches
                .iter()
                .map(|m| (m.reason.as_str(), &m.event_uid))
                .collect();
            let expected = if found.is_empty() {
                vec![]
            } else {
                vec![(reason, &uid)]
            };
            assert_eq!(reasons, expected, "{}: {rule}", t.db);
        }
    }
}

#[tokio::test]
async fn an_event_rule_finds_the_same_in_any_order_of_arrival() {
    for t in teams().await {
        for (name, rule) in [
            (
                "force-push",
                json!({"kind": "event_match", "tool_name": "^bash$", "text_pattern": "push.*--force", "min_matches": 2}),
            ),
            (
                "says-force",
                json!({"kind": "event_match", "text_pattern": "--force"}),
            ),
        ] {
            t.store
                .create_signal_rule(&t.owner, custom(name, rule))
                .await
                .unwrap();
        }
        let make = |name: &str| -> Vec<EventRecord> {
            // why: a result does not know its tool, and gets the name from the call that belongs to it
            let mut events = vec![
                t.call(name, 1, "bash", ToolStatus::Unknown),
                t.call(name, 2, "unknown", ToolStatus::Ok),
                t.call(name, 3, "bash", ToolStatus::Unknown),
            ];
            for n in [0, 2] {
                events[n].event_kind = EventKind::ToolCall;
                events[n].role = Some("assistant".into());
            }
            for (n, call) in [(0, "a"), (1, "a"), (2, "b")] {
                events[n].text_body = format!("git push {n} --force");
                events[n].tool_call.as_mut().unwrap().call_id = Some(call.into());
            }
            events
        };
        let mut outcomes = BTreeSet::new();
        for (name, order) in [("fwd", [0, 1, 2]), ("rev", [2, 1, 0]), ("mix", [1, 2, 0])] {
            let events = make(name);
            t.upload(&t.ann, vec![t.session(name, API, Visibility::Team)], vec![])
                .await;
            for n in order {
                t.upload(&t.ann, vec![], vec![events[n].clone()]).await;
            }
            t.upload(&t.ann, vec![], events).await;
            let mut told = Vec::new();
            for signal in ["force-push", "says-force"] {
                let hits = t.hits(&t.ann, signal).await;
                let hits: Vec<_> = hits
                    .iter()
                    .filter(|h| h.session_uid == t.uid(name))
                    .collect();
                assert_eq!(hits.len(), 1, "{}: {name} {signal}", t.db);
                told.push(
                    format!(
                        "{} {:?} {}",
                        hits[0].reason, hits[0].event_uid, hits[0].detail_json
                    )
                    .replace(&t.uid(name), ""),
                );
            }
            outcomes.insert(told);
        }
        assert_eq!(outcomes.len(), 1, "{}: {outcomes:#?}", t.db);
        let first = &outcomes.first().unwrap()[0];
        assert!(first.contains("\"matched_count\":3"), "{}: {first}", t.db);
    }
}

#[tokio::test]
async fn a_hit_of_an_event_rule_follows_the_text_of_its_entry() {
    for t in teams().await {
        let rule = json!({"kind": "event_match", "text_pattern": "key \\S+$"});
        t.store
            .create_signal_rule(&t.owner, custom("ends-in-key", rule))
            .await
            .unwrap();
        let mut cut = t.event("grows", 1);
        cut.text_body = "my key sk-ant-ab".into();
        let ses = t.session("grows", API, Visibility::Team);
        t.upload(&t.ann, vec![ses], vec![cut.clone()]).await;
        assert!(
            t.hits(&t.ann, "ends-in-key").await[0]
                .reason
                .contains("sk-ant-ab")
        );
        cut.text_body = "my key [REDACTED:anthropic_key:0123abcd] works".into();
        cut.raw_verbatim_json = r#"{"longer":true}"#.into();
        t.upload(&t.ann, vec![], vec![cut]).await;
        let left = t.hits(&t.ann, "ends-in-key").await;
        assert!(left.is_empty(), "{}: {left:?}", t.db);
    }
}

#[tokio::test]
async fn an_event_rule_keeps_its_evidence_short() {
    for t in teams().await {
        let rule = json!({"kind": "event_match", "text_pattern": "needle"});
        t.store
            .create_signal_rule(&t.owner, custom("needle", rule))
            .await
            .unwrap();
        let events = (1..=25)
            .map(|n| EventRecord {
                text_body: format!("{}needle{}", "é ".repeat(300), "漢".repeat(500)),
                ..t.event("long", n)
            })
            .collect();
        t.upload(
            &t.ann,
            vec![t.session("long", API, Visibility::Team)],
            events,
        )
        .await;
        let hits = t.hits(&t.ann, "needle").await;
        let detail = &hits[0].detail_json;
        assert_eq!(detail["matched_count"], 25, "{}", t.db);
        assert_eq!(
            detail["event_uids"].as_array().unwrap().len(),
            20,
            "{}",
            t.db
        );
        assert_eq!(detail["sample_tool"], Value::Null, "{}", t.db);
        let excerpt = detail["sample_excerpt"].as_str().unwrap();
        assert!(
            excerpt.chars().count() <= 160 && excerpt.contains("needle"),
            "{excerpt}"
        );
    }
}

#[tokio::test]
async fn a_trace_rule_compares_one_number_or_text_of_a_session() {
    for t in teams().await {
        let mut first = t.tokens("m", 1, 120_000, 400);
        first.cost_usd = Some(3.0);
        first.duration_ms = Some(75_000_000);
        let mut second = t.call("m", 2, "Bash", ToolStatus::Error);
        second.cost_usd = Some(0.42);
        let quiet = t.event("quiet", 1);
        let mut nameless = t.session("quiet", WEB, Visibility::Team);
        nameless.primary_model = None;
        let sessions = vec![t.session("m", API, Visibility::Team), nameless];
        t.upload(
            &t.ann,
            sessions,
            vec![
                first,
                second,
                EventRecord {
                    model: None,
                    ..quiet
                },
            ],
        )
        .await;
        for (metric, op, value, reason) in [
            (
                "cost_usd",
                "gt",
                json!(2.5),
                "cost_usd was $3.42 (rule: > $2.50)",
            ),
            (
                "cost_usd",
                "gte",
                json!(3.42),
                "cost_usd was $3.42 (rule: >= $3.42)",
            ),
            (
                "cost_usd",
                "eq",
                json!(3.42),
                "cost_usd was $3.42 (rule: = $3.42)",
            ),
            ("cost_usd", "gt", json!(3.42), ""),
            (
                "cost_usd",
                "gt",
                json!(3.419),
                "cost_usd was $3.4200 (rule: > $3.419)",
            ),
            (
                "cost_usd",
                "lt",
                json!(100),
                "cost_usd was $3.42 (rule: < $100.00)",
            ),
            (
                "input_tokens",
                "gt",
                json!(80_000),
                "input_tokens was 120000 (rule: > 80000)",
            ),
            (
                "output_tokens",
                "eq",
                json!(10),
                "output_tokens was 10 (rule: = 10)",
            ),
            (
                "cache_read_tokens",
                "gte",
                json!(400),
                "cache_read_tokens was 400 (rule: >= 400)",
            ),
            (
                "tool_call_count",
                "eq",
                json!(1),
                "tool_call_count was 1 (rule: = 1)",
            ),
            (
                "error_count",
                "gte",
                json!(1),
                "error_count was 1 (rule: >= 1)",
            ),
            (
                "duration_ms",
                "gt",
                json!(60_000_000),
                "duration_ms was 75000000 (rule: > 60000000)",
            ),
            (
                "primary_model",
                "neq",
                json!("model-2"),
                "primary_model was model-1 (rule: != model-2)",
            ),
            ("primary_model", "neq", json!("model-1"), ""),
            (
                "primary_model",
                "contains",
                json!("del-"),
                "primary_model was model-1 (rule: contains del-)",
            ),
            (
                "primary_model",
                "matches",
                json!("^model-\\d$"),
                "primary_model was model-1 (rule: matches ^model-\\d$)",
            ),
            (
                "harness",
                "eq",
                json!("claude-code"),
                "harness was claude-code (rule: = claude-code)",
            ),
        ] {
            let rule = json!({"kind": "trace_metric", "metric": metric, "op": op, "value": value, "repo_pattern": "acme/api$"});
            let told = t.preview(&t.ann, rule.clone()).await;
            let reasons: Vec<&str> = told.matches.iter().map(|m| m.reason.as_str()).collect();
            let expected: Vec<&str> = Some(reason).filter(|r| !r.is_empty()).into_iter().collect();
            assert_eq!(reasons, expected, "{}: {rule}", t.db);
        }
        let quiet = |metric: &str, op: &str, value: Value| json!({"kind": "trace_metric", "metric": metric, "op": op, "value": value, "repo_pattern": "web"});
        for rule in [
            quiet("cost_usd", "lt", json!(1)),
            quiet("primary_model", "neq", json!("x")),
        ] {
            let told = t.preview(&t.ann, rule.clone()).await;
            assert_eq!(
                told.matched_count, 0,
                "{}: unknown is no value: {rule}",
                t.db
            );
        }
        for (harness, count) in [("claude-code", 2), ("codex", 0)] {
            let rule = json!({"kind": "trace_metric", "metric": "error_count", "op": "gte", "value": 0, "harness": harness});
            assert_eq!(
                t.preview(&t.ann, rule).await.matched_count,
                count,
                "{}",
                t.db
            );
        }

        let rule =
            json!({"kind": "trace_metric", "metric": "tool_call_count", "op": "lt", "value": 2});
        t.store
            .create_signal_rule(&t.owner, custom("few-calls", rule))
            .await
            .unwrap();
        t.upload(&t.ann, vec![], vec![t.call("m", 3, "Bash", ToolStatus::Ok)])
            .await;
        assert!(t.hits(&t.ann, "few-calls").await.is_empty(), "{}", t.db);
        t.upload(
            &t.ann,
            vec![t.session("new", API, Visibility::Team)],
            vec![t.call("new", 1, "Bash", ToolStatus::Ok)],
        )
        .await;
        let hits = t.hits(&t.ann, "few-calls").await;
        assert_eq!((hits.len(), &hits[0].event_uid), (1, &None), "{}", t.db);
        assert_eq!(
            hits[0].detail_json,
            json!({"metric": "tool_call_count", "op": "lt", "threshold": 2, "actual": 1}),
            "{}",
            t.db
        );
        t.upload(
            &t.ann,
            vec![],
            vec![t.call("new", 2, "Bash", ToolStatus::Ok)],
        )
        .await;
        assert!(
            t.hits(&t.ann, "few-calls").await.is_empty(),
            "{}: it grew",
            t.db
        );
    }
}

#[tokio::test]
async fn a_backfill_estimates_a_cost_before_it_asks_the_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let t = Team::new("sqlite file", store).await;
    let ses = t.session("p", API, Visibility::Team);
    t.upload(&t.ann, vec![ses], vec![t.priced("p", 1, 1000)])
        .await;
    let costs = json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": 0});
    assert_eq!(t.preview(&t.ann, costs.clone()).await.matched_count, 1);
    // why: this is how a session looks that was stored before there were estimates
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE events SET cost_usd = NULL", [])
        .unwrap();
    assert_eq!(t.preview(&t.ann, costs.clone()).await.matched_count, 0);
    let made = t.store.create_signal_rule(&t.owner, custom("costs", costs));
    made.await.unwrap();
    let done = t.backfill(&t.ann, BackfillRequest::default()).await;
    assert_eq!(done, [1, 6, 1, 1]);
    let hits = t.hits(&t.ann, "costs").await;
    assert!(hits[0].reason.ends_with("(rule: > $0.00)"), "{hits:?}");
}

#[tokio::test]
async fn a_rule_that_cannot_work_is_refused_with_the_reason() {
    let t = &teams().await[0];
    let long = "a".repeat(257);
    for (rule, why) in [
        (json!({"kind": "event_match"}), "at least one of"),
        (
            json!({"kind": "event_match", "event_kinds": [], "min_matches": 2}),
            "at least one of",
        ),
        (
            json!({"kind": "event_match", "event_kinds": ["tool_use"]}),
            "unknown kind 'tool_use'",
        ),
        (
            json!({"kind": "event_match", "tool_name": "("}),
            "tool_name is not a valid",
        ),
        (
            json!({"kind": "event_match", "tool_name": long}),
            "tool_name must be",
        ),
        (
            json!({"kind": "event_match", "tool_name": ""}),
            "tool_name must be",
        ),
        (
            json!({"kind": "event_match", "text_pattern": "a".repeat(1001)}),
            "text_pattern must be",
        ),
        (
            json!({"kind": "event_match", "text_pattern": "a{1000}{1000}{1000}"}),
            "text_pattern is not a valid",
        ),
        (
            json!({"kind": "event_match", "tool_status": "bad"}),
            "unknown variant",
        ),
        (
            json!({"kind": "event_match", "text_pattern": "x", "min_matches": 0}),
            "min_matches",
        ),
        (
            json!({"kind": "event_match", "text_pattern": "x", "min_matches": 1001}),
            "min_matches",
        ),
        (
            json!({"kind": "event_match", "text_pattern": "x", "typo": 1}),
            "typo",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt"}),
            "value",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost", "op": "gt", "value": 1}),
            "unknown variant",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": "1"}),
            "must be a number for cost_usd",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": true}),
            "must be a number, or text",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": -1}),
            "0 or more",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "contains", "value": 1}),
            "op for cost_usd",
        ),
        (
            json!({"kind": "trace_metric", "metric": "harness", "op": "eq", "value": 1}),
            "must be text for harness",
        ),
        (
            json!({"kind": "trace_metric", "metric": "harness", "op": "gt", "value": "x"}),
            "op for harness",
        ),
        (
            json!({"kind": "trace_metric", "metric": "harness", "op": "eq", "value": ""}),
            "1 to 256",
        ),
        (
            json!({"kind": "trace_metric", "metric": "harness", "op": "eq", "value": long}),
            "1 to 256",
        ),
        (
            json!({"kind": "trace_metric", "metric": "harness", "op": "matches", "value": "["}),
            "value is not a valid",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": 1, "repo_pattern": "["}),
            "repo_pattern",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": 1, "harness": " "}),
            "harness must have",
        ),
        (
            json!({"kind": "trace_metric", "metric": "cost_usd", "op": "gt", "value": 1, "typo": 1}),
            "typo",
        ),
    ] {
        let made = t
            .store
            .create_signal_rule(&t.owner, custom("bad", rule.clone()))
            .await;
        let Err(StoreError::InvalidInput(said)) = made else {
            panic!("{rule}: {made:?}");
        };
        assert!(said.contains(why), "{rule}: {said}");
    }
    let rule = json!({"kind": "event_match", "event_kinds": ["tool_call"], "text_pattern": "x"});
    let made = t
        .store
        .create_signal_rule(&t.owner, custom("good", rule))
        .await
        .unwrap();
    assert_eq!(
        made.rule.rule_json,
        json!({"kind": "event_match", "event_kinds": ["tool_call"], "text_pattern": "x", "min_matches": 1})
    );
    let rule = json!({"kind": "trace_metric", "metric": "harness", "op": "matches", "value": "^c", "repo_pattern": "acme"});
    let made = t
        .store
        .create_signal_rule(&t.owner, custom("good-too", rule.clone()))
        .await
        .unwrap();
    assert_eq!(made.rule.rule_json, rule);
}

fn sends_only(caller: &CallerContext) -> CallerContext {
    CallerContext {
        token_scope: Some(TokenScope::Ingest),
        ..caller.clone()
    }
}

#[tokio::test]
async fn a_preview_reads_what_the_caller_may_read_and_stores_nothing() {
    for mut t in teams().await {
        t.register().await;
        t.fill().await;
        let rule = json!({"kind": "event_match", "text_pattern": "text 2"});
        for (who, by, visible) in t.viewers() {
            let before = t.audited("session.audit_read_private").await;
            let told = t.preview(&by, rule.clone()).await;
            let mut found: Vec<String> =
                told.matches.iter().map(|m| m.session_uid.clone()).collect();
            found.sort();
            let expected: Vec<String> = visible.iter().map(|s| t.uid(s)).collect();
            assert_eq!(found, expected, "{}: {who}", t.db);
            assert_eq!(told.sessions_scanned, i64::try_from(visible.len()).unwrap());
            let noted = t.audited("session.audit_read_private").await - before;
            assert_eq!(noted, usize::from(visible.len() == 4), "{}: {who}", t.db);
        }
        let told = t.preview(&sends_only(&t.owner), rule.clone()).await;
        assert_eq!(
            told,
            SignalPreview::default(),
            "{}: an upload token read",
            t.db
        );
        let one = SignalPreviewRequest {
            rule_json: rule.clone(),
            limit: Some(0),
            ..SignalPreviewRequest::default()
        };
        let told = t.store.preview_signal(&t.ann, one).await.unwrap();
        assert_eq!(told.sessions_scanned, 1, "{}", t.db);
        let llm = SignalPreviewRequest {
            mode: SignalMode::Llm,
            rule_json: json!({"prompt": "x"}),
            limit: None,
        };
        let refused = t.store.preview_signal(&t.ann, llm).await;
        assert!(
            matches!(refused, Err(StoreError::InvalidInput(_))),
            "{}",
            t.db
        );
        assert_eq!(
            t.store.list_signal_rules(&t.owner).await.unwrap().len(),
            5,
            "{}",
            t.db
        );
    }
}

fn proposal(name: &str) -> NewSignalProposal {
    NewSignalProposal {
        name: name.into(),
        description: "made for a test".into(),
        mode: SignalMode::Deterministic,
        rule_json: json!({"kind": "retry_loop", "min_consecutive": 2}),
        severity: Some("high".into()),
        rationale: "Seen three times today.".into(),
        sample_session_uids: Vec::new(),
        proposed_by_source: ProposalSource::Mcp,
    }
}

#[tokio::test]
async fn a_proposal_becomes_a_rule_only_when_a_manager_approves_it() {
    for mut t in teams().await {
        t.register().await;
        t.fill().await;
        let samples = ["ann-private", "bob-private", "bob-team", "none", "bob-team"];
        let new = NewSignalProposal {
            sample_session_uids: samples.iter().map(|s| t.uid(s)).collect(),
            ..proposal("two-in-a-row")
        };
        let made = t.store.propose_signal(&t.ann, new).await.unwrap();
        assert!(made.proposal_id.starts_with("sigp_"));
        assert_eq!(
            (made.preview_matched_count, made.preview_scanned_count),
            (3, 3),
            "{}",
            t.db
        );
        assert_eq!(
            made.sample_session_uids,
            [t.uid("ann-private"), t.uid("bob-team")],
            "{}",
            t.db
        );
        assert_eq!(
            (made.status, made.proposed_by_source),
            (ProposalStatus::Pending, ProposalSource::Mcp)
        );
        assert_eq!(made.proposed_by_actor, t.ann.actor_handle);
        assert_eq!(made.created_signal_id, None);
        assert_eq!(
            t.store.list_signal_rules(&t.ann).await.unwrap().len(),
            5,
            "{}",
            t.db
        );

        let pending = Some(ProposalStatus::Pending);
        for (by, samples) in [
            (&t.bob, vec!["bob-team"]),
            (&t.owner, vec!["ann-private", "bob-team"]),
            (&limited(&t.ann, &[API]), vec!["ann-private"]),
        ] {
            let seen = t
                .store
                .list_signal_proposals(by, pending, 50)
                .await
                .unwrap();
            let expected: Vec<String> = samples.iter().map(|s| t.uid(s)).collect();
            assert_eq!(seen[0].sample_session_uids, expected, "{}", t.db);
        }
        let other = Team::new(t.db, Arc::clone(&t.store)).await;
        assert!(
            t.store
                .list_signal_proposals(&other.owner, None, 50)
                .await
                .unwrap()
                .is_empty()
        );
        let id = made.proposal_id.as_str();
        let edits = ApproveSignalProposal::default;
        let foreign = t
            .store
            .approve_signal_proposal(&other.owner, id, edits())
            .await;
        assert!(matches!(foreign, Err(StoreError::NotFound(_))), "{}", t.db);
        for by in [&t.ann, &t.auditor, &limited(&t.owner, &[API])] {
            let approved = t.store.approve_signal_proposal(by, id, edits()).await;
            assert!(
                matches!(approved, Err(StoreError::Forbidden(_))),
                "{}",
                t.db
            );
            let gone = t
                .store
                .dismiss_signal_proposal(by, id, DismissSignalProposal::default())
                .await;
            assert!(matches!(gone, Err(StoreError::Forbidden(_))), "{}", t.db);
        }

        let taken = ApproveSignalProposal {
            name: Some("retry-loop".into()),
            ..edits()
        };
        let refused = t.store.approve_signal_proposal(&t.owner, id, taken).await;
        assert!(matches!(refused, Err(StoreError::Conflict(_))), "{}", t.db);
        let bad = ApproveSignalProposal {
            rule_json: Some(json!({"kind": "sleep"})),
            ..edits()
        };
        let refused = t.store.approve_signal_proposal(&t.owner, id, bad).await;
        assert!(
            matches!(refused, Err(StoreError::InvalidInput(_))),
            "{}",
            t.db
        );
        let changed = ApproveSignalProposal {
            name: Some("three-in-a-row".into()),
            rule_json: Some(json!({"kind": "retry_loop", "min_consecutive": 3})),
            severity: Some("info".into()),
            review_note: Some("Two is too few".into()),
            ..edits()
        };
        let done = t
            .store
            .approve_signal_proposal(&t.owner, id, changed)
            .await
            .unwrap();
        assert_eq!(done.proposal.status, ProposalStatus::Approved, "{}", t.db);
        assert_eq!(
            done.proposal.created_signal_id.as_ref(),
            Some(&done.signal.rule.signal_id)
        );
        assert_eq!(
            done.proposal.reviewed_by_actor.as_ref(),
            Some(&t.owner.actor_handle)
        );
        assert_eq!(done.proposal.review_note.as_deref(), Some("Two is too few"));
        assert!(done.proposal.reviewed_at.is_some());
        assert_eq!(
            done.proposal.name, "two-in-a-row",
            "{}: what was asked for stays",
            t.db
        );
        let rule = done.signal.rule;
        assert_eq!(
            (rule.name.as_str(), rule.severity.as_str(), rule.enabled),
            ("three-in-a-row", "info", true)
        );
        assert_eq!(rule.rule_json["min_consecutive"], 3);
        let again = t.store.approve_signal_proposal(&t.owner, id, edits()).await;
        assert!(matches!(again, Err(StoreError::Conflict(_))), "{}", t.db);
        let again = t
            .store
            .dismiss_signal_proposal(&t.owner, id, DismissSignalProposal::default())
            .await;
        assert!(matches!(again, Err(StoreError::Conflict(_))), "{}", t.db);
        assert_eq!(
            t.store.list_signal_rules(&t.ann).await.unwrap().len(),
            6,
            "{}",
            t.db
        );

        let made = t
            .store
            .propose_signal(&t.bob, proposal("two-in-a-row"))
            .await
            .unwrap();
        let why = DismissSignalProposal {
            review_note: Some("We have three-in-a-row".into()),
        };
        let gone = t
            .store
            .dismiss_signal_proposal(&t.owner, &made.proposal_id, why)
            .await
            .unwrap();
        assert_eq!(
            (gone.status, gone.created_signal_id),
            (ProposalStatus::Dismissed, None),
            "{}",
            t.db
        );
        for (status, count) in [
            (pending, 0),
            (Some(ProposalStatus::Approved), 1),
            (Some(ProposalStatus::Dismissed), 1),
            (None, 2),
        ] {
            let seen = t
                .store
                .list_signal_proposals(&t.ann, status, 50)
                .await
                .unwrap();
            assert_eq!(seen.len(), count, "{}: {status:?}", t.db);
        }
        let newest = t
            .store
            .list_signal_proposals(&t.ann, None, 1)
            .await
            .unwrap();
        assert_eq!(newest[0].proposal_id, made.proposal_id, "{}", t.db);
        for (action, count) in [
            ("signal_proposal.create", 2),
            ("signal_proposal.approve", 1),
            ("signal_proposal.dismiss", 1),
            ("signal.create", 1),
        ] {
            assert_eq!(t.audited(action).await, count, "{}: {action}", t.db);
        }
    }
}

#[tokio::test]
async fn a_proposal_is_checked_before_it_waits_for_somebody() {
    for t in teams().await {
        let bad = |change: &dyn Fn(&mut NewSignalProposal)| {
            let mut new = proposal("fine");
            change(&mut new);
            new
        };
        for new in [
            bad(&|p| p.name = "Not A Name".into()),
            bad(&|p| p.rationale = "  ".into()),
            bad(&|p| p.rationale = "x".repeat(1001)),
            bad(&|p| p.severity = Some("urgent".into())),
            bad(&|p| p.rule_json = json!({"kind": "event_match"})),
            bad(&|p| p.sample_session_uids = (0..11).map(|n| n.to_string()).collect()),
        ] {
            let made = t.store.propose_signal(&t.ann, new.clone()).await;
            assert!(
                matches!(made, Err(StoreError::InvalidInput(_))),
                "{}: {new:?} {made:?}",
                t.db
            );
        }
        let secret = format!("the key is {}{}", "github_pat_", "a1B2".repeat(9));
        let made = t
            .store
            .propose_signal(&t.ann, bad(&|p| p.rationale.clone_from(&secret)))
            .await;
        assert!(
            matches!(made, Err(StoreError::RedactionCanaryRejected(_))),
            "{}: {made:?}",
            t.db
        );
        let made = t.store.propose_signal(&t.ann, proposal("retry-loop")).await;
        assert!(
            matches!(made, Err(StoreError::Conflict(_))),
            "{}: a rule has the name",
            t.db
        );

        let by_upload = t
            .store
            .propose_signal(&sends_only(&t.ann), proposal("p0"))
            .await
            .unwrap();
        assert_eq!(by_upload.preview_scanned_count, 0, "{}", t.db);
        let llm = bad(&|p| {
            p.mode = SignalMode::Llm;
            p.rule_json = json!({"prompt": "Was it polite?"});
            p.name = "polite".into();
        });
        let llm = t.store.propose_signal(&t.ann, llm).await.unwrap();
        let on = ApproveSignalProposal {
            enabled: Some(true),
            ..ApproveSignalProposal::default()
        };
        let done = t
            .store
            .approve_signal_proposal(&t.owner, &llm.proposal_id, on)
            .await
            .unwrap();
        assert!(!done.signal.rule.enabled, "{}: nothing runs it yet", t.db);

        for n in 1..49 {
            t.store
                .propose_signal(&t.ann, proposal(&format!("p{n}")))
                .await
                .unwrap();
        }
        let twice = t.store.propose_signal(&t.bob, proposal("p7")).await;
        assert!(
            matches!(&twice, Err(StoreError::Conflict(why)) if why.contains("sigp_")),
            "{}: {twice:?}",
            t.db
        );
        // why: at 49 of 50, only one of two that arrive together may still get in
        let (x, y) = tokio::join!(
            t.store.propose_signal(&t.ann, proposal("last-x")),
            t.store.propose_signal(&t.bob, proposal("last-y")),
        );
        assert_eq!(
            [x.is_ok(), y.is_ok()].iter().filter(|ok| **ok).count(),
            1,
            "{}: {x:?} {y:?}",
            t.db
        );
        let full = t.store.propose_signal(&t.ann, proposal("one-more")).await;
        assert!(
            matches!(&full, Err(StoreError::Conflict(why)) if why.contains("dismiss")),
            "{}: {full:?}",
            t.db
        );
        let id = by_upload.proposal_id.as_str();
        let none = DismissSignalProposal::default;
        let (x, y) = tokio::join!(
            t.store
                .approve_signal_proposal(&t.owner, id, ApproveSignalProposal::default()),
            t.store.dismiss_signal_proposal(&t.owner, id, none()),
        );
        assert_ne!(x.is_ok(), y.is_ok(), "{}: {x:?} {y:?}", t.db);
        let rules = t.store.list_signal_rules(&t.owner).await.unwrap();
        assert_eq!(
            rules.iter().any(|r| r.rule.name == "p0"),
            x.is_ok(),
            "{}",
            t.db
        );
        t.store
            .propose_signal(&t.ann, proposal("one-more"))
            .await
            .unwrap();
    }
}

const TO_VERSION_1_1_1: &str = "
DROP TABLE signal_proposals;
UPDATE signal_rules SET severity = 'info' WHERE name = 'secret-in-prompt';
";

async fn check_upgraded_from_1_1_1(t: &Team, others: &[(&Team, &str)]) {
    for (team, severity) in std::iter::once(&(t, "high")).chain(others) {
        let rules = t.store.list_signal_rules(&team.owner).await.unwrap();
        let rule = rules.iter().find(|r| r.rule.name == "secret-in-prompt");
        assert_eq!(rule.unwrap().rule.severity, *severity, "{}", t.db);
    }
    let made = t
        .store
        .propose_signal(&t.ann, proposal("after-upgrade"))
        .await;
    made.unwrap();
}

async fn touches_the_rule(team: &Team) {
    let same = SignalRulePatch {
        description: Some("ours".into()),
        ..SignalRulePatch::default()
    };
    let changed = team
        .store
        .update_signal_rule(&team.owner, "secret-in-prompt", same);
    changed.await.unwrap();
}

#[tokio::test]
async fn an_archive_of_version_1_1_1_rates_hidden_secrets_high_unless_somebody_chose() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let open = || Arc::new(SqliteStore::open(&path).unwrap());
    let mut t = Team::new("sqlite file", open()).await;
    let edited = Team::new("sqlite file", Arc::clone(&t.store)).await;
    touches_the_rule(&edited).await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("{TO_VERSION_1_1_1} PRAGMA user_version = 8;"))
        .unwrap();
    t.store = open();
    check_upgraded_from_1_1_1(&t, &[(&edited, "info")]).await;
    let info = SignalRulePatch {
        severity: Some("info".into()),
        ..SignalRulePatch::default()
    };
    t.store
        .update_signal_rule(&t.owner, "secret-in-prompt", info)
        .await
        .unwrap();
    t.store = open();
    let rules = t.store.list_signal_rules(&t.owner).await.unwrap();
    assert_eq!(rules[2].rule.severity, "info", "a start undid a change");
}

#[tokio::test]
async fn a_postgres_archive_of_version_1_1_1_rates_hidden_secrets_high_unless_somebody_chose() {
    let Ok(shared) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        return;
    };
    let run = async |url: &str, sql: &[&str]| {
        let (db, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        for sql in sql {
            db.batch_execute(sql).await.unwrap();
        }
    };
    let make = [
        "DROP DATABASE IF EXISTS upgrade_v12_test",
        "CREATE DATABASE upgrade_v12_test",
    ];
    run(&shared, &make).await;
    let url = shared.replace("/postgres", "/upgrade_v12_test");
    assert_ne!(url, shared, "the address must end in /postgres");
    let open = async || Arc::new(PostgresStore::connect(&url).await.unwrap());
    let mut t = Team::new("postgres", open().await).await;
    let edited = Team::new("postgres", Arc::clone(&t.store)).await;
    touches_the_rule(&edited).await;
    let version = "DELETE FROM tapekeep_schema_migrations WHERE version >= 12";
    run(&url, &[TO_VERSION_1_1_1, version]).await;
    let (first, second) = tokio::join!(open(), open());
    t.store = second;
    drop(first);
    check_upgraded_from_1_1_1(&t, &[(&edited, "info")]).await;
}

#[tokio::test]
#[ignore = "timing run with 2,000 sessions"]
async fn time_of_lists_and_queries_with_2_000_sessions() {
    for t in teams().await {
        for chunk in 0..10i64 {
            let names: Vec<String> = (0..200)
                .map(|n| format!("s{:05}", chunk * 200 + n))
                .collect();
            let sessions = names
                .iter()
                .map(|s| t.session(s, API, Visibility::Team))
                .collect();
            let events = names
                .iter()
                .flat_map(|s| {
                    (1..=40).map(|n| match n % 4 {
                        0 => t.tokens(s, n, 100, 900),
                        1 => t.call(s, n, "Bash", ToolStatus::Error),
                        _ => t.event(s, n),
                    })
                })
                .collect();
            let start = std::time::Instant::now();
            t.upload(&t.ann, sessions, events).await;
            if chunk % 3 == 0 {
                println!("{}: upload {chunk}: {:?}", t.db, start.elapsed());
            }
        }
        let start = std::time::Instant::now();
        let filter = SessionFilter {
            limit: 200,
            ..SessionFilter::default()
        };
        t.store.list_sessions(&t.ann, &filter).await.unwrap();
        println!("{}: a list of 200 sessions: {:?}", t.db, start.elapsed());
        let start = std::time::Instant::now();
        t.store.list_signal_rules(&t.ann).await.unwrap();
        println!(
            "{}: the rules with their numbers: {:?}",
            t.db,
            start.elapsed()
        );
        let start = std::time::Instant::now();
        t.store
            .test_signal_rule(&t.ann, "retry-loop")
            .await
            .unwrap();
        println!("{}: a dry run: {:?}", t.db, start.elapsed());
        let one = t.uid("s00100");
        for sql in [
            "SELECT * FROM v_traces ORDER BY started_at DESC LIMIT 20".to_string(),
            format!("SELECT * FROM v_spans WHERE trace_uid = '{one}'"),
            "SELECT tool_name, COUNT(*), AVG(duration_ms) FROM v_spans GROUP BY tool_name".into(),
            "SELECT t.repo_slug, SUM(s.input_tokens) FROM v_traces t JOIN v_spans s ON s.trace_uid = t.trace_uid GROUP BY t.repo_slug".into(),
            "SELECT signal_name, COUNT(*) FROM v_signal_hits GROUP BY signal_name".into(),
        ] {
            let start = std::time::Instant::now();
            t.sql(&t.ann, &sql).await;
            println!("{}: {:?}", t.db, start.elapsed());
        }
    }
}
