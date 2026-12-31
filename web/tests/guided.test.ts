import test from "node:test";
import assert from "node:assert/strict";
import type { SignalHit, SignalRule, StoredEvent } from "../src/api.ts";
import { initial, patternTest, sameRule, summary, thresholdTest, validateRule } from "../src/ruleData.ts";
import { secretMarkers, traceFindings } from "../src/signals.ts";
import { datasetNameProblem, datasetSnapshot } from "../src/evals.ts";

test("all guided defaults are valid and apply server defaults when checking for duplicates", () => {
  for (const rule of Object.values(initial)) {
    assert.deepEqual(validateRule(rule), {});
    assert.doesNotMatch(summary(rule), /undefined|NaN/);
  }
  assert.ok(sameRule({ kind: "retry_loop" }, initial.retry_loop));
  assert.ok(sameRule({ kind: "cache_thrash" }, initial.cache_thrash));
  assert.ok(!sameRule({ kind: "retry_loop", min_consecutive: 4 }, initial.retry_loop));
});

test("rule errors cover missing conditions, wrong types, unknown keys and boundaries", () => {
  const invalid = [
    { kind: "retry_loop", min_consecutive: 1 },
    { kind: "retry_loop", min_consecutive: 2.1 },
    { kind: "secret_in_prompt", min_redactions: 0 },
    { kind: "cache_thrash", max_cache_ratio: 1.1 },
    { kind: "latency_spike" },
    { kind: "latency_spike", max_duration_ms: -1 },
    { kind: "scope_drift", paths: "[" },
    { kind: "scope_drift", paths: "a".repeat(1001) },
    { kind: "event_match", min_matches: 2 },
    { kind: "event_match", event_kinds: [] },
    { kind: "event_match", event_kinds: ["unknown"] },
    { kind: "event_match", tool_name: "a".repeat(257) },
    { kind: "event_match", tool_status: "unknown" },
    { kind: "event_match", text_pattern: "test", min_matches: 1001 },
    { kind: "trace_metric", metric: "cost_usd", op: "matches", value: 1 },
    { kind: "trace_metric", metric: "cost_usd", op: "gt", value: "1" },
    { kind: "trace_metric", metric: "primary_model", op: "gt", value: "abc" },
    { kind: "trace_metric", metric: "harness", op: "eq", value: 1 },
    { kind: "trace_metric", metric: "error_count", op: "gte", value: -1 },
    { kind: "trace_metric", metric: "error_count", op: "gte", value: 0, unknown: 2 },
    { kind: "__proto__" },
    { kind: "constructor" },
    { prompt: " " },
  ];
  for (const r of invalid) assert.ok(Object.keys(validateRule(r)).length, JSON.stringify(r));
  assert.deepEqual(validateRule({ kind: "latency_spike", max_ttft_ms: 0 }), {});
  assert.deepEqual(validateRule({ kind: "event_match", tool_name: "(?i)bash", min_matches: 1000 }), {});
});

test("local tests handle Rust-style flags and both numeric and string metrics", () => {
  assert.equal(patternTest("(?i)auth/", "src/AUTH/file"), true);
  assert.equal(patternTest("auth/", "src/AUTH/file"), false);
  assert.equal(patternTest("[", "xx"), null);
  for (const [op, want] of Object.entries({
    gt: false,
    gte: true,
    lt: false,
    lte: true,
    eq: true,
    neq: false,
  })) {
    assert.equal(thresholdTest({ metric: "duration_ms", op, value: 10 }, "10"), want);
  }
  assert.equal(thresholdTest({ metric: "harness", op: "matches", value: "^claude" }, "claude-code"), true);
  assert.equal(thresholdTest({ metric: "primary_model", op: "contains", value: "abc" }, "xyz"), false);
});

function ev(n: number, fields: Partial<StoredEvent> = {}): StoredEvent {
  return {
    event_uid: "e" + n,
    seq_num: n,
    event_kind: "user_msg",
    text_body: "",
    redaction_count: 0,
    ...fields,
  } as StoredEvent;
}
function hit(kind: string, detail_json: unknown, event_uid: string | null = null): SignalHit {
  return {
    hit_uid: kind,
    signal_id: kind,
    signal_name: kind.replaceAll("_", "-"),
    severity: "medium",
    session_uid: "s",
    reason: "hit",
    created_at: "",
    detail_json,
    event_uid,
  };
}

test("distinct marker counts never use raw redaction totals, and prefer explicit IDs", () => {
  const m = "[REDACTED:openai_key:7f2c91ab]";
  const list = [
    ev(1, { text_body: m + m, redaction_count: 4 }),
    ev(2, { text_body: m, redaction_count: 2 }),
    ev(3),
  ];
  assert.deepEqual(secretMarkers(m + m), [m]);
  const f = traceFindings([hit("secret_in_prompt", { events: 2, redaction_count: 6 })], [], list);
  assert.equal(f.findings[0]!.reason, "1 distinct secret in 2 spans");
  assert.deepEqual(f.findings[0]!.evidence, ["openai_key ×1"]);
  assert.equal(f.byEvent.size, 2);
  const precise = traceFindings(
    [
      hit(
        "secret_in_prompt",
        { distinct_secrets: 2, secret_kinds: { aws_key: 1 }, event_uids: ["e3"] },
        "e1",
      ),
    ],
    [],
    list,
  );
  assert.deepEqual([...precise.byEvent.keys()], ["e1", "e3"]);
  assert.ok(precise.findings[0]!.evidence.includes("aws_key ×1"));
});

test("older hits identify failed attempts, paths and measured slow spans without inferring whole-trace flags", () => {
  const bad = { tool_name: "bash", tool_status: "error" };
  const list = [
    ev(1, bad),
    ev(2, { ...bad, tool_name: "other" }),
    ev(3, { ...bad, text_body: "src/auth/file" }),
    ev(4, { duration_ms: 81 }),
    ev(5, bad),
  ];
  const hits = [
    hit("retry_loop", { tool_name: "bash", consecutive_errors: 3, last_event_uid: "e5" }, "e1"),
    hit("scope_drift", { paths: ["src/auth/file"] }),
    hit("latency_spike", { slow_events: 1 }),
    hit("cache_thrash", { input_tokens: 123, cache_read_tokens: 1 }),
    hit("trace_metric", { metric: "cost_usd", actual: 3, op: "gt", threshold: 2 }),
    hit("event_match", { event_uids: ["e3", "e4"], sample_tool: "bash", sample_excerpt: "abc" }, "e3"),
  ];
  const rules = [
    { signal_id: "latency_spike", rule_json: { kind: "latency_spike", max_duration_ms: 80 } } as SignalRule,
  ];
  const f = traceFindings(hits, rules, list);
  assert.deepEqual(
    f.findings.map((x) => x.events.map((e) => e.seq_num)),
    [[1, 3, 5], [3], [4], [], [], [3, 4]],
  );
  assert.equal(f.byEvent.get("e3")?.length, 3);
  assert.ok(f.findings.every((x) => x.evidence.length));
});

test("dataset snapshots mirror nearest user and assistant lookup and preserve redacted text", () => {
  const question = ev(1, { text_body: "[REDACTED:key:00000001]" });
  const messages = [
    question,
    ev(2, { event_kind: "assistant_msg", text_body: "answer" }),
    ev(3, { text_body: "next" }),
    ev(4, { event_kind: "tool_call", text_body: "tool" }),
    ev(5, { event_kind: "assistant_msg", text_body: "end" }),
  ].reverse();
  assert.equal(datasetSnapshot(messages, null).input?.text, question.text_body);
  assert.equal(datasetSnapshot(messages, null).expected?.text, "end");
  assert.equal(datasetSnapshot(messages, "e1").expected?.text, "answer");
  assert.equal(datasetSnapshot(messages, "e4").input?.text, "next");
  assert.equal(datasetSnapshot(messages, "e4").expected?.text, "tool");
  assert.equal(datasetSnapshot([ev(4, { event_kind: "tool_call" })], "e4").input, null);
  for (const n of ["", "ds_1", "a/b", "a\\b", "a".repeat(121), "taken"])
    assert.ok(datasetNameProblem(n, ["taken"]));
  assert.equal(datasetNameProblem("auth regressions"), null);
});
