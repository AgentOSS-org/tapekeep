#![allow(clippy::unwrap_used)]

mod data;

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use data::{KIB, MadeUp, redactor, size_name};
use serde_json::json;

const SIZES: [usize; 3] = [256, 16 * KIB, 256 * KIB];
const JSON_SIZES: [usize; 3] = [4 * KIB, 256 * KIB, 2048 * KIB];

fn compile_rules(c: &mut Criterion) {
    c.bench_function("redact/compile the rules", |b| b.iter(redactor));
}

fn text(c: &mut Criterion) {
    let redactor = redactor();
    let mut made_up = MadeUp::new();
    let mut group = c.benchmark_group("redact/text");
    for bytes in SIZES {
        let inputs = [
            ("without secrets", made_up.text(bytes)),
            ("with secrets", made_up.text_with_secrets(bytes)),
        ];
        for (name, input) in inputs {
            let found = !redactor.scrub_text(&input, false).counts.is_empty();
            assert_eq!(found, name == "with secrets", "{name}, {bytes} bytes");
            group.throughput(Throughput::Bytes(input.len() as u64));
            let id = BenchmarkId::new(name, size_name(bytes));
            group.bench_with_input(id, &input, |b, input| {
                b.iter(|| redactor.scrub_text(black_box(input), false));
            });
        }
    }
    group.finish();
}

fn tool_output(bytes: usize) -> String {
    let mut made_up = MadeUp::new();
    let file = |made_up: &mut MadeUp, n: usize| {
        let text = made_up.text(2 * KIB);
        json!({"path": format!("src/part_{n}.rs"), "line": n, "matched": true, "text": text})
    };
    let files: Vec<_> = (0..bytes / (2 * KIB))
        .map(|n| file(&mut made_up, n))
        .collect();
    json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": files}).to_string()
}

fn json_tool_output(c: &mut Criterion) {
    let redactor = redactor();
    let mut group = c.benchmark_group("redact/JSON tool output");
    group.sample_size(20);
    for bytes in JSON_SIZES {
        let input = tool_output(bytes);
        assert_eq!(redactor.scrub_json_str(&input, false).unwrap().text, input);
        group.throughput(Throughput::Bytes(input.len() as u64));
        let id = BenchmarkId::from_parameter(size_name(bytes));
        group.bench_with_input(id, &input, |b, input| {
            b.iter(|| redactor.scrub_json_str(black_box(input), false).unwrap());
        });
    }
    group.finish();
}

criterion_group!(benches, compile_rules, text, json_tool_output);
criterion_main!(benches);
