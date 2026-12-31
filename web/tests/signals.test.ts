import test from "node:test";
import assert from "node:assert/strict";
import {
  SPARK_H,
  SPARK_W,
  filterByLowScore,
  filterBySignal,
  hitsBadge,
  isBuiltInSignal,
  isJudgeRule,
  parseRuleJson,
  ruleExpression,
  severityTone,
  signalFacets,
  signalNameProblem,
  sortedBadges,
  sparkBars,
  sparkDayLabel,
} from "../src/signals.ts";

const badge = (name: string, severity: string, count = 1) => ({ signal_id: `sig_${name}`, name, severity, count });

const sessions = [
  { session_uid: "s1", signals: [badge("retry-loop", "high", 3), badge("secret-in-prompt", "info")], avg_score: 0.42 },
  { session_uid: "s2", signals: [badge("cache-thrash", "medium")], avg_score: 0.78 },
  { session_uid: "s3", signals: [], avg_score: 0.96 },
  { session_uid: "s4", avg_score: null },
  { session_uid: "s5" },
];

function rule(over: Record<string, unknown> = {}) {
  return {
    signal_id: "sig_1",
    name: "retry-loop",
    description: "",
    mode: "deterministic",
    rule_json: {},
    severity: "high",
    enabled: true,
    webhook_url: null,
    hits_24h: 0,
    hits_7d: 0,
    daily_7d: [0, 0, 0, 0, 0, 0, 0],
    created_at: "2026-12-01T00:00:00Z",
    updated_at: "2026-12-01T00:00:00Z",
    ...over,
  };
}

test("filtering by a signal keeps the sessions that carry its badge", () => {
  assert.deepEqual(filterBySignal(sessions, "retry-loop").map((s) => s.session_uid), ["s1"]);
  assert.deepEqual(filterBySignal(sessions, "cache-thrash").map((s) => s.session_uid), ["s2"]);
  assert.deepEqual(filterBySignal(sessions, "scope-drift"), []);
  assert.equal(filterBySignal(sessions, ""), sessions);
});

test("a session known only from the hits list still matches its signal", () => {
  const hits = new Set(["s5", "s3"]);
  assert.deepEqual(filterBySignal(sessions, "retry-loop", hits).map((s) => s.session_uid), ["s1", "s3", "s5"]);
  assert.deepEqual(filterBySignal(sessions, "retry-loop", new Set()).map((s) => s.session_uid), ["s1"]);
});

test("the low-score filter leaves out sessions nobody scored", () => {
  assert.deepEqual(filterByLowScore(sessions).map((s) => s.session_uid), ["s1"]);
  assert.deepEqual(filterByLowScore(sessions, 0.8).map((s) => s.session_uid), ["s1", "s2"]);
});

test("badges and tones follow the severity", () => {
  assert.equal(severityTone("high"), "danger");
  assert.equal(severityTone("medium"), "warn");
  assert.equal(severityTone("info"), "cobalt");
  assert.equal(severityTone("???"), "plain");
  assert.deepEqual(
    sortedBadges([badge("secret-in-prompt", "info"), badge("scope-drift", "medium"), badge("retry-loop", "high"), badge("cache-thrash", "medium")]).map((b) => b.name),
    ["retry-loop", "cache-thrash", "scope-drift", "secret-in-prompt"],
  );
  assert.deepEqual(sortedBadges(undefined), []);
});

test("the facet list comes from the rules, worst first, and leaves out rules that are off and silent", () => {
  const facets = signalFacets(
    [
      rule({ name: "secret-in-prompt", severity: "info", hits_24h: 11 }),
      rule({ name: "cache-thrash", severity: "medium", hits_24h: 2 }),
      rule({ name: "retry-loop", severity: "high", hits_24h: 4 }),
      rule({ name: "judge", severity: "info", enabled: false, mode: "llm" }),
      rule({ name: "old-rule", severity: "medium", enabled: false, hits_24h: 5 }),
    ],
    sessions,
  );
  assert.deepEqual(facets.map((f) => [f.name, f.count, f.window]), [
    ["retry-loop", 4, "24h"],
    ["old-rule", 5, "24h"],
    ["cache-thrash", 2, "24h"],
    ["secret-in-prompt", 11, "24h"],
  ]);
});

test("without the signals API the facets are counted from the badges on the rows shown", () => {
  assert.deepEqual(signalFacets(null, sessions).map((f) => [f.name, f.count, f.window]), [
    ["retry-loop", 1, "shown"],
    ["cache-thrash", 1, "shown"],
    ["secret-in-prompt", 1, "shown"],
  ]);
  assert.deepEqual(signalFacets(null, [{ session_uid: "old" }]), []);
});

test("the sparkline fills its box, keeps empty days visible and marks the worst days", () => {
  const bars = sparkBars([1, 2, 0, 3, 1, 9, 10], "high");
  assert.equal(bars.length, 7);
  assert.equal(bars[0]!.x, 0);
  assert.ok(Math.abs(bars[6]!.x + bars[6]!.width - SPARK_W) < 1e-9);
  assert.ok(bars.every((b) => Math.abs(b.y + b.height - SPARK_H) < 1e-9));
  assert.equal(bars[2]!.height, 2);
  assert.equal(bars[6]!.height, SPARK_H - 2);
  assert.deepEqual(bars.map((b) => b.hot), [false, false, false, false, false, true, true]);
  assert.ok(sparkBars([1, 9, 10], "info").every((b) => !b.hot));
  assert.ok(sparkBars([0, 0, 0], "high").every((b) => b.height === 2 && !b.hot));
  assert.deepEqual(sparkBars([], "high"), []);
  assert.equal(sparkBars([Number.NaN, -4, 2], "medium")[0]!.value, 0);
});

test("a sparkline bar is named after its window of 24 hours, the newest last", () => {
  assert.deepEqual(
    [0, 1, 2, 3, 4, 5, 6].map((at) => sparkDayLabel(at, 7)),
    [
      "6 days earlier",
      "5 days earlier",
      "4 days earlier",
      "3 days earlier",
      "2 days earlier",
      "1 day earlier",
      "last 24 hours",
    ],
  );
  assert.equal(sparkDayLabel(0, 1), "last 24 hours");
});

test("the five rules the server seeds read as one line each", () => {
  const seeded: ReadonlyArray<readonly [string, string]> = [
    ['{"kind":"retry_loop","min_consecutive":3}', "retry_loop(min_consecutive=3)"],
    [
      '{"kind":"cache_thrash","min_input_tokens":80000,"max_cache_ratio":0.25}',
      "cache_thrash(min_input_tokens=80000, max_cache_ratio=0.25)",
    ],
    ['{"kind":"secret_in_prompt","min_redactions":1}', "secret_in_prompt(min_redactions=1)"],
    [
      '{"kind":"scope_drift","paths":"migrations/|auth/|security/"}',
      'scope_drift(paths="migrations/|auth/|security/")',
    ],
    [
      '{"kind":"latency_spike","max_ttft_ms":5000,"max_duration_ms":60000}',
      "latency_spike(max_ttft_ms=5000, max_duration_ms=60000)",
    ],
  ];
  for (const [stored, line] of seeded) {
    assert.equal(ruleExpression(rule({ rule_json: JSON.parse(stored) as unknown })), line);
  }
});

test("the rule shown on a card is the rule that is stored", () => {
  assert.equal(
    ruleExpression(rule({ rule_json: { expr: "input_tokens > 80000 AND cache_hit_ratio < 0.25" } })),
    "input_tokens > 80000 AND cache_hit_ratio < 0.25",
  );
  assert.equal(
    ruleExpression(rule({ rule_json: { kind: "retry_loop", min_consecutive_errors: 3, same_tool: true } })),
    "retry_loop(min_consecutive_errors=3, same_tool=true)",
  );
  assert.equal(
    ruleExpression(rule({ rule_json: { min_input_tokens: 80000, max_cache_ratio: 0.25 } })),
    "min_input_tokens = 80000 AND max_cache_ratio = 0.25",
  );
  assert.equal(
    ruleExpression(rule({ rule_json: { type: "scope_drift", path_regex: "migrations/|auth/|security/" } })),
    'scope_drift(path_regex="migrations/|auth/|security/")',
  );
  assert.equal(ruleExpression(rule({ rule_json: '{"kind":"latency_spike","ttft_ms":5000}' })), "latency_spike(ttft_ms=5000)");
  assert.equal(
    ruleExpression(rule({ mode: "llm", rule_json: { prompt: "Flag invented CLI flags." } })),
    'prompt: "Flag invented CLI flags."',
  );
  assert.equal(ruleExpression(rule({ mode: "llm", rule_json: null })), "prompt: (not configured)");
  assert.equal(ruleExpression(rule({ rule_json: {} })), "(no rule parameters)");
  assert.equal(ruleExpression(rule({ rule_json: "redaction_count > 0" })), "redaction_count > 0");
});

test("the hits badge says what the last day looked like", () => {
  assert.deepEqual(hitsBadge(rule({ hits_24h: 4 })), { text: "4 hits / 24h", tone: "danger" });
  assert.deepEqual(hitsBadge(rule({ hits_24h: 1, severity: "medium" })), { text: "1 hit / 24h", tone: "warn" });
  assert.deepEqual(hitsBadge(rule({ hits_7d: 11 })), { text: "11 / 7d", tone: "plain" });
  assert.deepEqual(hitsBadge(rule()), { text: "Healthy", tone: "ok" });
  assert.deepEqual(hitsBadge(rule({ enabled: false, hits_24h: 9 })), { text: "Disabled", tone: "plain" });
  assert.deepEqual(hitsBadge(rule({ enabled: false, mode: "llm" })), { text: "Stored, not run", tone: "plain" });
  assert.equal(isJudgeRule(rule({ mode: "llm" })), true);
  assert.equal(isJudgeRule(rule()), false);
});

test("a new rule needs a name the server takes and that is not taken", () => {
  assert.equal(signalNameProblem("cost-spike", ["retry-loop"]), null);
  assert.equal(signalNameProblem("team.cost-spike.v2", []), null);
  assert.equal(signalNameProblem("9-lives", []), null);
  assert.equal(signalNameProblem("a".repeat(64), []), null);
  assert.match(signalNameProblem("a".repeat(65), [])!, /64/);
  assert.match(signalNameProblem("", [])!, /name/);
  assert.match(signalNameProblem("Cost Spike", [])!, /lowercase/);
  assert.match(signalNameProblem("cost_spike", [])!, /lowercase/);
  assert.match(signalNameProblem("-x", [])!, /lowercase/);
  assert.match(signalNameProblem(".x", [])!, /lowercase/);
  assert.match(signalNameProblem("retry-loop", ["retry-loop"])!, /already exists/);
  assert.equal(isBuiltInSignal("latency-spike"), true);
  assert.equal(isBuiltInSignal("cost-spike"), false);
});

test("a rule has to be a JSON object before it is sent", () => {
  assert.deepEqual(parseRuleJson('{"a": 1}'), { ok: true, value: { a: 1 } });
  assert.equal(parseRuleJson("[1]").ok, false);
  assert.equal(parseRuleJson("").ok, false);
  const bad = parseRuleJson("{a: 1}");
  assert.equal(bad.ok, false);
  assert.match(bad.ok ? "" : bad.problem, /Not valid JSON/);
});
