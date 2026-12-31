#![allow(clippy::unwrap_used)]

mod data;

use std::collections::BTreeMap;

use chrono::DateTime;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use data::{KIB, MadeUp};
use rusqlite::Connection;
use serde_json::json;
use tapekeep_schema::{BatchEnvelope, EventKind, EventRecord, RedactionProof, WIRE_SCHEMA_VERSION};
use tapekeep_spool::{Limits, Queue};
use tempfile::TempDir;

const SERVER: &str = "https://archive.example";
// why: (events, bytes of text in each, uploads it becomes); one upload holds at most 4 MiB
const BATCHES: [(usize, usize, i64); 3] = [(1, 256, 1), (200, KIB, 1), (600, 8 * KIB, 3)];

fn batch(events: usize, bytes: usize) -> BatchEnvelope {
    let mut made_up = MadeUp::new();
    let event = |n: usize| {
        let text = made_up.text(bytes);
        EventRecord {
            event_uid: format!("evt_{n}"),
            session_uid: "ses_1".into(),
            seq_num: i64::try_from(n).unwrap(),
            parent_event_uid: None,
            event_kind: EventKind::UserMsg,
            role: Some("user".into()),
            model: None,
            occurred_at: DateTime::UNIX_EPOCH,
            raw_verbatim_json: json!({"role": "user", "content": text}).to_string(),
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
    };
    BatchEnvelope {
        schema_version: WIRE_SCHEMA_VERSION,
        client_id: "cli_bench".into(),
        host_label: "bench".into(),
        redaction_proof: RedactionProof {
            checked: true,
            redactor_version: "bench".into(),
            ruleset_sha256: "a".repeat(64),
            counts: BTreeMap::new(),
        },
        sessions: Vec::new(),
        events: (0..events).map(event).collect(),
    }
}

fn empty_queue() -> (TempDir, Queue) {
    let folder = tempfile::tempdir().unwrap();
    let queue = Queue::open(folder.path(), Limits::default()).unwrap();
    (folder, queue)
}

fn uploads_of(batch: BatchEnvelope) -> i64 {
    let (folder, mut queue) = empty_queue();
    queue.add(batch, "bench", SERVER).unwrap();
    let db = Connection::open(folder.path().join("client.db")).unwrap();
    db.query_row("SELECT COUNT(*) FROM uploads", [], |r| r.get(0))
        .unwrap()
}

fn save_a_batch(c: &mut Criterion) {
    let mut group = c.benchmark_group("queue/save a batch");
    group.sample_size(20);
    for (events, bytes, uploads) in BATCHES {
        let batch = batch(events, bytes);
        assert_eq!(uploads_of(batch.clone()), uploads, "{events} events");
        group.throughput(Throughput::Elements(events as u64));
        let name = format!("events: {events}, uploads: {uploads}");
        group.bench_with_input(BenchmarkId::from_parameter(name), &batch, |b, batch| {
            // why: a queue that has the batch already skips it, so every run gets a new queue
            b.iter_batched(
                || (empty_queue(), batch.clone()),
                |((folder, mut queue), batch)| {
                    queue.add(batch, "bench", SERVER).unwrap();
                    (folder, queue)
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, save_a_batch);
criterion_main!(benches);
