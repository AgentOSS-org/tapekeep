#![allow(clippy::unwrap_used)]

mod data;

use std::hint::black_box;

use chrono::DateTime;
use criterion::{
    BatchSize, BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use data::{KIB, MadeUp, redactor, size_name};
use serde_json::{Value, json};
use tapekeep_harnesses::parsers::{
    CodexRolloutState, ParsedBatchFragment, parse_claude_code_line, parse_codex_line,
    parse_pi_line, set_preview_redactor,
};

const TIME: &str = "2026-12-18T10:00:00.000Z";
const OUTPUT_SIZES: [usize; 2] = [4 * KIB, 256 * KIB];

fn lines(prompt: impl Fn(&str) -> Value, output: impl Fn(&str) -> Value) -> Vec<(String, String)> {
    let mut made_up = MadeUp::new();
    let mut lines = vec![(
        "prompt/128 B".to_string(),
        prompt(&made_up.text(128)).to_string(),
    )];
    for bytes in OUTPUT_SIZES {
        let line = output(&made_up.text(bytes)).to_string();
        lines.push((format!("tool output/{}", size_name(bytes)), line));
    }
    lines
}

fn measure(
    group: &mut BenchmarkGroup<'_, WallTime>,
    lines: Vec<(String, String)>,
    state: &CodexRolloutState,
    parse: impl Fn(&str, &mut CodexRolloutState) -> Option<ParsedBatchFragment>,
) {
    set_preview_redactor(redactor());
    for (name, line) in lines {
        let events = parse(&line, &mut state.clone()).unwrap().events;
        assert_eq!(events.len(), 1, "{name}");
        group.throughput(Throughput::Bytes(line.len() as u64));
        let id = BenchmarkId::from_parameter(name);
        group.bench_with_input(id, &line, |b, line| {
            // why: Codex says each message twice, so a line read again with the same state would be skipped
            b.iter_batched_ref(
                || state.clone(),
                |state| parse(black_box(line), state),
                BatchSize::SmallInput,
            );
        });
    }
}

fn claude_code(c: &mut Criterion) {
    let line = |content: Value| {
        json!({
            "type": "user", "uuid": "u2", "parentUuid": "u1", "sessionId": "s1", "timestamp": TIME,
            "cwd": "/home/tester/demo", "gitBranch": "main",
            "message": {"role": "user", "content": content},
        })
    };
    let lines = lines(
        |text| line(json!(text)),
        |text| line(json!([{"type": "tool_result", "tool_use_id": "toolu_1", "content": text}])),
    );
    let mut group = c.benchmark_group("parse/Claude Code");
    measure(
        &mut group,
        lines,
        &CodexRolloutState::default(),
        |line, _| parse_claude_code_line("bench", "s1", None, 1, line, DateTime::UNIX_EPOCH, None),
    );
    group.finish();
}

fn codex(c: &mut Criterion) {
    let parse = |line: &str, state: &mut CodexRolloutState| {
        parse_codex_line("bench", "s1", 1, line, DateTime::UNIX_EPOCH, state, |_| {
            None
        })
    };
    let mut state = CodexRolloutState::default();
    let opening = json!({
        "type": "session_meta", "timestamp": TIME,
        "payload": {"id": "s1", "timestamp": TIME, "cwd": "/home/tester/demo", "cli_version": "0.179.0"},
    });
    parse(&opening.to_string(), &mut state).unwrap();
    let line =
        |payload: Value| json!({"type": "response_item", "timestamp": TIME, "payload": payload});
    let lines = lines(
        |text| {
            let content = json!([{"type": "input_text", "text": text}]);
            line(json!({"type": "message", "id": "m1", "role": "user", "content": content}))
        },
        |text| line(json!({"type": "function_call_output", "call_id": "call_1", "output": text})),
    );
    let mut group = c.benchmark_group("parse/Codex");
    measure(&mut group, lines, &state, parse);
    group.finish();
}

fn pi(c: &mut Criterion) {
    let line = |message: Value| json!({"type": "message", "id": "m2", "parentId": "m1", "timestamp": TIME, "message": message});
    let lines = lines(
        |text| line(json!({"role": "user", "content": [{"type": "text", "text": text}]})),
        |text| {
            line(json!({
                "role": "toolResult", "toolCallId": "call_1", "toolName": "bash", "isError": false,
                "content": [{"type": "text", "text": text}],
            }))
        },
    );
    let mut group = c.benchmark_group("parse/Pi");
    measure(
        &mut group,
        lines,
        &CodexRolloutState::default(),
        |line, _| parse_pi_line("bench", "s1", 1, line, DateTime::UNIX_EPOCH, None),
    );
    group.finish();
}

criterion_group!(benches, claude_code, codex, pi);
criterion_main!(benches);
