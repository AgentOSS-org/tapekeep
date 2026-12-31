import test from "node:test";
import assert from "node:assert/strict";
import {
  caseStatus,
  defaultRunPair,
  delta,
  deltaTone,
  evalCliCommand,
  formatMsDelta,
  formatUsdDelta,
  resultLabel,
  runLabel,
  sortCases,
  statusBadge,
  summarizeCompare,
} from "../src/evals.ts";

function result(passed: boolean, over: Record<string, unknown> = {}) {
  return {
    item_uid: "itm",
    output_json: null,
    passed,
    score_num: passed ? 1 : 0,
    latency_ms: 4200,
    cost_usd: 0.14,
    error_text: null,
    ...over,
  };
}

function run(uid: string, over: Record<string, unknown> = {}) {
  return {
    run_uid: uid,
    dataset_id: "ds_1",
    dataset_name: "golden-auth-refactors",
    name: uid,
    git_sha: null,
    model: null,
    baseline_run_uid: null,
    total_cases: 24,
    passed_cases: 19,
    pass_rate: 19 / 24,
    p95_ms: 14200,
    total_cost_usd: 1.84,
    created_at: "2026-12-30T10:00:00Z",
    ...over,
  };
}

function oneCase(title: string, baseline: ReturnType<typeof result> | null, candidate: ReturnType<typeof result> | null, status = "") {
  return {
    item_uid: `itm_${title}`,
    title,
    source_session_uid: null,
    input_json: {},
    expected_json: {},
    baseline,
    candidate,
    status,
  };
}

const cases = [
  oneCase("jwt-expiry", result(true), result(true, { cost_usd: 0.09 })),
  oneCase("locked-migration", result(false), result(true)),
  oneCase("pgvector-index", result(true), result(false)),
  oneCase("csrf-rotation", result(false), result(false)),
  oneCase("oauth-pkce", null, result(true)),
  oneCase("legacy-cookie", result(true), null),
];

test("a case is named by what changed between the baseline and the candidate", () => {
  assert.deepEqual(cases.map(caseStatus), ["same_pass", "improved", "regressed", "same_fail", "new", "removed"]);
});

test("the status the server sends wins, and one this console does not know is worked out again", () => {
  assert.equal(caseStatus(oneCase("x", result(true), result(true), "regressed")), "regressed");
  assert.equal(caseStatus(oneCase("x", result(false), result(true), "flaky")), "improved");
});

test("each case gets a badge that says what to look at", () => {
  assert.deepEqual(cases.map((c) => statusBadge(c)), [
    { label: "SAME · CHEAPER", tone: "cobalt" },
    { label: "IMPROVED", tone: "ok" },
    { label: "REGRESSED", tone: "danger" },
    { label: "STILL FAILING", tone: "warn" },
    { label: "NEW CASE", tone: "cobalt" },
    { label: "REMOVED", tone: "plain" },
  ]);
  assert.equal(statusBadge(oneCase("x", result(true), result(true, { latency_ms: 3100 }))).label, "SAME · FASTER");
  assert.equal(statusBadge(oneCase("x", result(true), result(true))).label, "SAME");
  assert.equal(statusBadge(oneCase("x", result(true, { cost_usd: null }), result(true, { latency_ms: null }))).label, "SAME");
});

test("a result reads as a verdict with its score", () => {
  assert.equal(resultLabel(result(true)), "PASS (1.00)");
  assert.equal(resultLabel(result(false, { score_num: 0.4 })), "FAIL (0.40)");
  assert.equal(resultLabel(result(false, { score_num: null, error_text: "timeout" })), "ERROR");
  assert.equal(resultLabel(result(true, { score_num: null })), "PASS");
  assert.equal(resultLabel(null), "—");
});

test("deltas are the candidate minus the baseline, and missing numbers stay missing", () => {
  assert.equal(delta(4200, 3100), -1100);
  assert.equal(delta(null, 3100), null);
  assert.equal(delta(4200, undefined), null);
  assert.equal(delta("4200", 3100), null);
  assert.equal(formatMsDelta(-1100), "-1.1s");
  assert.equal(formatMsDelta(340), "+340ms");
  assert.equal(formatMsDelta(0.2), "0ms");
  assert.equal(formatMsDelta(null), "—");
  assert.equal(formatUsdDelta(-0.05), "-$0.05");
  assert.equal(formatUsdDelta(1.5), "+$1.50");
  assert.equal(formatUsdDelta(0.0042), "+$0.0042");
  assert.equal(formatUsdDelta(0), "$0.00");
  assert.equal(formatUsdDelta(null), "—");
});

test("lower is better for latency and cost, higher is better for pass rate", () => {
  assert.equal(deltaTone(-1100, true), "good");
  assert.equal(deltaTone(340, true), "bad");
  assert.equal(deltaTone(0.125, false), "good");
  assert.equal(deltaTone(-0.04, false), "bad");
  assert.equal(deltaTone(0, true), "flat");
  assert.equal(deltaTone(null, false), "flat");
});

test("the comparison headline shows both runs and the difference between them", () => {
  const summary = summarizeCompare({
    baseline: run("run_base"),
    candidate: run("run_cand", { passed_cases: 22, pass_rate: 22 / 24, p95_ms: 11800, total_cost_usd: 1.31 }),
    pass_rate_delta: 0.125,
    p95_ms_delta: -2400,
    cost_usd_delta: -0.53,
    cases,
  });
  assert.deepEqual(summary.passRate, { text: "Pass rate 79.2% → 91.7% (+12.5 pts)", tone: "good" });
  assert.deepEqual(summary.cost, { text: "Cost/run $1.84 → $1.31 (-28.8%)", tone: "good" });
  assert.deepEqual(summary.p95, { text: "P95 latency 14.2s → 11.8s", tone: "good" });
  assert.deepEqual(summary.counts, { improved: 1, regressed: 1, same_pass: 1, same_fail: 1, new: 1, removed: 1 });
});

test("the headline works out the deltas itself when the server leaves them out, and says so when a run has no numbers", () => {
  const worse = summarizeCompare({
    baseline: run("a", { pass_rate: 0.9, p95_ms: 800, total_cost_usd: 1 }),
    candidate: run("b", { pass_rate: 0.8, p95_ms: 950, total_cost_usd: 1.25 }),
    pass_rate_delta: null,
    p95_ms_delta: null,
    cost_usd_delta: null,
    cases: [],
  });
  assert.deepEqual(worse.passRate, { text: "Pass rate 90.0% → 80.0% (-10.0 pts)", tone: "bad" });
  assert.deepEqual(worse.cost, { text: "Cost/run $1.00 → $1.25 (+25.0%)", tone: "bad" });
  assert.deepEqual(worse.p95, { text: "P95 latency 800ms → 950ms", tone: "bad" });

  const empty = summarizeCompare({
    baseline: run("a", { pass_rate: null, p95_ms: null, total_cost_usd: null }),
    candidate: run("b", { pass_rate: 1, p95_ms: 500, total_cost_usd: 0 }),
    pass_rate_delta: null,
    p95_ms_delta: null,
    cost_usd_delta: null,
    cases: [],
  });
  assert.deepEqual(empty.passRate, { text: "Pass rate — → 100.0%", tone: "flat" });
  assert.deepEqual(empty.cost, { text: "Cost/run — → $0.00", tone: "flat" });
  assert.deepEqual(empty.p95, { text: "P95 latency — → 500ms", tone: "flat" });
});

test("the cases that changed come first and the rest keep the order they came in", () => {
  assert.deepEqual(sortCases(cases).map((c) => c.title), [
    "pgvector-index",
    "locked-migration",
    "oauth-pkce",
    "legacy-cookie",
    "csrf-rotation",
    "jwt-expiry",
  ]);
  const same = [oneCase("b", result(true), result(true)), oneCase("a", result(true), result(true))];
  assert.deepEqual(sortCases(same).map((c) => c.title), ["b", "a"]);
  assert.deepEqual(cases.map((c) => c.title)[0], "jwt-expiry");
});

test("the comparison opens on the newest run against the baseline it named", () => {
  const runs = [
    run("run_old", { created_at: "2026-12-28T10:00:00Z" }),
    run("run_new", { created_at: "2026-12-30T10:00:00Z", baseline_run_uid: "run_old" }),
    run("run_mid", { created_at: "2026-12-29T10:00:00Z" }),
  ];
  assert.deepEqual(defaultRunPair(runs), { baseline: "run_old", candidate: "run_new" });
  assert.deepEqual(defaultRunPair(runs.map((r) => ({ ...r, baseline_run_uid: null }))), {
    baseline: "run_mid",
    candidate: "run_new",
  });
  assert.deepEqual(defaultRunPair([run("only", { baseline_run_uid: "only" })]), { baseline: null, candidate: "only" });
  assert.deepEqual(defaultRunPair([]), { baseline: null, candidate: null });
});

test("the command to copy runs the dataset against the baseline somebody is looking at", () => {
  assert.equal(
    evalCliCommand("golden-auth-refactors", "run_01HV7K"),
    'tapekeep eval run golden-auth-refactors --cmd "./scripts/eval-agent.sh" --baseline run_01HV7K',
  );
  assert.equal(evalCliCommand(null, null), 'tapekeep eval run <dataset> --cmd "./scripts/eval-agent.sh"');
  assert.equal(
    evalCliCommand("billing agent's set", null, 'node eval.js --tag "$TAG"'),
    `tapekeep eval run 'billing agent'\\''s set' --cmd "node eval.js --tag \\"\\$TAG\\""`,
  );
});

test("a run is labelled with what tells it apart", () => {
  assert.equal(runLabel(run("run_1", { name: "prompt-v7", git_sha: "9f3c2a1b77", model: "claude-opus-5-6" })), "prompt-v7 · 9f3c2a1 · claude-opus-5-6");
  assert.equal(runLabel(run("run_1", { name: "" })), "run_1");
});
