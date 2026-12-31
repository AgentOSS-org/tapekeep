#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;

use chrono::DateTime;
use tapekeep_auth::{HashParams, OperatorRole, TokenScope, hash_password_sync, mint_scoped_token};
use tapekeep_schema::{
    BatchEnvelope, DEFAULT_WORKSPACE_ID, EventKind, EventRecord, HarnessKind, RedactionProof,
    SessionUpsert, Visibility, WIRE_SCHEMA_VERSION, new_ulid,
};
use tapekeep_store::{ArchiveStore, CallerContext, NewTokenParams, SqliteStore};

const ENTRIES: usize = 6_000;

fn passed_to_files() -> u64 {
    let io = fs::read_to_string("/proc/self/io").unwrap();
    let line = io.lines().find_map(|l| l.strip_prefix("wchar: "));
    line.unwrap().parse().unwrap()
}

fn entry(n: usize) -> EventRecord {
    let words: Vec<_> = (0..20)
        .map(|w| format!("word{}", n * 7919 % 9973 + w))
        .collect();
    let text = words.join(" ");
    EventRecord {
        event_uid: format!("ev_{:016x}", (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
        session_uid: "ses_small".into(),
        seq_num: n as i64,
        parent_event_uid: None,
        event_kind: EventKind::AssistantMsg,
        role: Some("assistant".into()),
        model: None,
        occurred_at: DateTime::from_timestamp(1_766_000_000 + n as i64, 0).unwrap(),
        raw_verbatim_json: format!("{{\"text\":\"{text}\"}}"),
        text_body: text,
        tool_call: None,
        usage: None,
        files_touched: Vec::new(),
        redaction_count: 0,
        duration_ms: None,
        ttft_ms: None,
        cost_usd: None,
        cost_estimated: None,
        span_kind: None,
    }
}

#[tokio::test]
async fn many_small_entries_pass_little_more_than_the_archive_to_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let store = SqliteStore::open(&path).unwrap();
    let team = store
        .ensure_team("local", "Local", Visibility::Team)
        .await
        .unwrap();
    let phc =
        hash_password_sync("made-up-password-42".into(), HashParams::fast_for_tests()).unwrap();
    let owner = store
        .create_operator("tester", &phc, OperatorRole::Owner, &team.team_id)
        .await
        .unwrap();
    let token = mint_scoped_token(TokenScope::Ingest);
    let caller = CallerContext {
        workspace_id: DEFAULT_WORKSPACE_ID.into(),
        actor_type: "operator".into(),
        actor_id: owner.operator_id.clone(),
        actor_handle: "tester".into(),
        role: OperatorRole::Owner,
        team_ids: vec![team.team_id.clone()],
        token_id: None,
        token_scope: None,
        allowed_repos: None,
    };
    let new = NewTokenParams {
        token_id: &token.token_id,
        token_hash: &token.token_hash,
        token_prefix: &token.prefix,
        owner_operator_id: &owner.operator_id,
        team_id: &team.team_id,
        actor_handle: "tester",
        scope: TokenScope::Ingest,
        allowed_repos: None,
        expires_at: None,
    };
    store.insert_token(new, &caller).await.unwrap();
    let session = SessionUpsert {
        session_uid: "ses_small".into(),
        harness: HarnessKind::ClaudeCode,
        external_session_id: "small".into(),
        parent_session_uid: None,
        parent_link: None,
        parent_call_id: None,
        title: None,
        title_from_tool: false,
        repo_slug: None,
        git_branch: None,
        cwd_hash: None,
        primary_model: None,
        visibility: Some(Visibility::Team),
        started_at: DateTime::from_timestamp(1_766_000_000, 0).unwrap(),
    };
    let before = passed_to_files();
    for part in (0..ENTRIES).collect::<Vec<_>>().chunks(2_000) {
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
            sessions: vec![session.clone()],
            events: part.iter().map(|n| entry(*n)).collect(),
        };
        store
            .ingest_batch(&token.token_hash, &new_ulid(), &batch)
            .await
            .unwrap();
    }
    let passed = passed_to_files() - before;
    let size = fs::metadata(&path).unwrap().len()
        + fs::metadata(dir.path().join("archive.db-wal"))
            .unwrap()
            .len();
    eprintln!("{passed} bytes passed to files for an archive of {size} bytes");
    assert!(
        passed < 5 * size,
        "{passed} bytes passed to files for {size}"
    );
}
