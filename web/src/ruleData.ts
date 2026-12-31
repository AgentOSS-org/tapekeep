import { RE2JS } from "re2js";

export type Rule = Readonly<Record<string, unknown>>;
export const events = [
  "user_msg",
  "assistant_msg",
  "thinking",
  "tool_call",
  "tool_result",
  "error",
  "usage",
  "system",
  "summary",
];
export const numeric = [
  "cost_usd",
  "input_tokens",
  "output_tokens",
  "cache_read_tokens",
  "tool_call_count",
  "error_count",
  "duration_ms",
];
export const metrics = [...numeric, "primary_model", "harness"];
export const operations = (metric: string) =>
  numeric.includes(metric) ? ["gt", "gte", "lt", "lte", "eq", "neq"] : ["eq", "neq", "contains", "matches"];
export const operators: Record<string, string> = {
  gt: "is greater than",
  gte: "is at least",
  lt: "is below",
  lte: "is at most",
  eq: "equals",
  neq: "does not equal",
  contains: "contains",
  matches: "matches",
};
export function human(metric: string) {
  if (metric === "cost_usd") return "cost (USD)";
  if (metric === "duration_ms") return "duration (ms)";
  return metric.replaceAll("_", " ");
}

export const kinds = {
  retry_loop: [
    "Retry loop",
    "A tool keeps failing with the same error.",
    "bash failed 3 times in a row",
    "repeated-failures",
  ],
  cache_thrash: [
    "Cache thrash",
    "A large trace barely used the prompt cache.",
    "Only 6% of 184,340 tokens cached",
    "low-cache-share",
  ],
  secret_in_prompt: [
    "Secret in prompt",
    "The redactor masked a key or password.",
    "2 different secrets in 2 spans",
    "exposed-keys",
  ],
  scope_drift: [
    "Scope drift",
    "The agent touched files in a sensitive place.",
    "Touched src/auth/jwt.ts",
    "sensitive-paths",
  ],
  latency_spike: [
    "Latency spike",
    "A span ran too long or was slow to start.",
    "bash took 74.2 s",
    "slow-spans",
  ],
  event_match: [
    "Event / tool match",
    "Look for a pattern in spans, tools or errors.",
    "2 shell calls failed",
    "shell-failures",
  ],
  trace_metric: [
    "Trace threshold",
    "Check cost, tokens, errors, model or harness.",
    "Cost was $3.42, over $2.50",
    "cost-spike",
  ],
  llm: [
    "LLM judge",
    "Save a prompt for later. It stays off.",
    "Nothing runs this prompt yet.",
    "check-answer",
  ],
} as const;
export type Kind = keyof typeof kinds;
export const initial: Record<Kind, Rule> = {
  retry_loop: { kind: "retry_loop", min_consecutive: 3 },
  cache_thrash: { kind: "cache_thrash", min_input_tokens: 80000, max_cache_ratio: 0.25 },
  secret_in_prompt: { kind: "secret_in_prompt", min_redactions: 1 },
  scope_drift: { kind: "scope_drift", paths: "migrations/|auth/|security/" },
  latency_spike: { kind: "latency_spike", max_ttft_ms: 5000, max_duration_ms: 60000 },
  event_match: { kind: "event_match", event_kinds: ["tool_call"], min_matches: 1 },
  trace_metric: { kind: "trace_metric", metric: "cost_usd", op: "gt", value: 2.5 },
  llm: { prompt: "Flag if the agent invented a CLI flag or API field not seen in prior tool output." },
};
export const syntax: Record<Kind, Record<string, string>> = {
  retry_loop: { min_consecutive: "2–1,000 failures in a row · default 3" },
  cache_thrash: {
    min_input_tokens: "Integer ≥ 0 · default 80,000",
    max_cache_ratio: "Number 0–1 · default 0.25",
  },
  secret_in_prompt: { min_redactions: "Integer ≥ 1 · default 1" },
  scope_drift: { paths: "Required regex · 1–1,000 characters" },
  latency_spike: {
    max_duration_ms: "Integer ≥ 0 ms · optional if TTFT set",
    max_ttft_ms: "Integer ≥ 0 ms · optional if duration set",
  },
  event_match: {
    event_kinds: `Array · ${events.join(", ")} · default any`,
    tool_name: "Regex · 1–256 characters · default any",
    tool_status: "error or ok · default any",
    text_pattern: "Regex · 1–1,000 characters · default any",
    min_matches: "Integer 1–1,000 · default 1",
  },
  trace_metric: {
    metric: `Required · ${metrics.join(", ")}`,
    op: "Numbers use gt, gte, lt, lte, eq, neq. Strings use eq, neq, contains, matches.",
    value: "Number ≥ 0 or 1–256 characters for primary_model or harness. Use a regex for matches.",
    repo_pattern: "Optional regex · 1–256 characters",
    harness: "Optional harness name · 1–256 characters",
  },
  llm: { prompt: "Text · stored disabled" },
};
export function kindOf(rule: Rule): Kind | null {
  const k = rule.kind;
  if (typeof k === "string" && Object.hasOwn(kinds, k) && k !== "llm") return k as Kind;
  return k === undefined && typeof rule.prompt === "string" ? "llm" : null;
}

export function withDefaults(rule: Rule): Rule {
  const k = kindOf(rule);
  if (k === "retry_loop" || k === "secret_in_prompt" || k === "cache_thrash")
    return { ...initial[k], ...rule };
  if (k === "event_match") return { min_matches: 1, ...rule };
  return rule;
}

export function sameRule(a: Rule, b: Rule) {
  const normalize = (rule: Rule) =>
    JSON.stringify(
      Object.entries(withDefaults(rule))
        .filter(([, v]) => v != null)
        .sort(([x], [y]) => x.localeCompare(y)),
    );
  return normalize(a) === normalize(b);
}

// Use a linear-time matcher for the interactive tests, including rules proposed by agents.
// The server's Rust regex engine is authoritative for uncommon syntax.
export function patternTest(pattern: string, text: string): boolean | null {
  if (pattern.length > 2000) return null;
  try {
    return RE2JS.compile(pattern).test(text);
  } catch {
    return null;
  }
}

export function validateRule(rule: Rule): Record<string, string> {
  const k = kindOf(rule);
  if (!k) return { kind: "Choose a supported rule kind." };
  const r = withDefaults(rule);
  const errors: Record<string, string> = {};
  for (const key of Object.keys(rule)) {
    if (key !== "kind" && !Object.hasOwn(syntax[k], key)) errors.kind = `Unknown field “${key}” for ${k}.`;
  }
  function integer(key: string, min: number, max = Number.MAX_SAFE_INTEGER) {
    const v = r[key];
    if (typeof v !== "number" || !Number.isSafeInteger(v) || v < min || v > max)
      errors[key] =
        max === 1000 ? `Use a whole number from ${min} to 1,000.` : `Use a whole number of ${min} or more.`;
  }
  function pattern(key: string, limit: number) {
    const v = r[key];
    if (typeof v !== "string" || !v || [...v].length > limit)
      errors[key] = `Use a pattern of 1 to ${limit} characters.`;
    else if (patternTest(v, "") === null && !/\\[pP]|\\[uU]|\\x\{|\\z|\(\?[imsUxRu-]/.test(v))
      errors[key] = "Check the pattern. Rust regex does not support lookaround or backreferences.";
  }
  switch (k) {
    case "retry_loop":
      integer("min_consecutive", 2, 1000);
      break;
    case "cache_thrash":
      integer("min_input_tokens", 0);
      if (typeof r.max_cache_ratio !== "number" || !(r.max_cache_ratio >= 0 && r.max_cache_ratio <= 1))
        errors.max_cache_ratio = "Use a ratio between 0 and 1.";
      break;
    case "secret_in_prompt":
      integer("min_redactions", 1);
      break;
    case "scope_drift":
      pattern("paths", 1000);
      break;
    case "latency_spike":
      if (r.max_ttft_ms == null && r.max_duration_ms == null)
        errors.max_duration_ms = "Set at least one time limit.";
      for (const key of ["max_ttft_ms", "max_duration_ms"]) if (r[key] != null) integer(key, 0);
      break;
    case "event_match":
      if (
        !r.tool_name &&
        !r.tool_status &&
        !r.text_pattern &&
        !(Array.isArray(r.event_kinds) && r.event_kinds.length)
      )
        errors.event_kinds = "Pick an event kind or add a tool, status or text filter.";
      if (
        r.event_kinds !== undefined &&
        (!Array.isArray(r.event_kinds) || r.event_kinds.some((v) => !events.includes(v)))
      )
        errors.event_kinds = "Use an array of known event kinds.";
      if (r.tool_status != null && r.tool_status !== "ok" && r.tool_status !== "error")
        errors.tool_status = "Choose ok or error.";
      if (r.tool_name != null) pattern("tool_name", 256);
      if (r.text_pattern != null) pattern("text_pattern", 1000);
      integer("min_matches", 1, 1000);
      break;
    case "trace_metric":
      if (typeof r.metric !== "string" || !metrics.includes(r.metric))
        errors.metric = "Choose a trace metric.";
      if (
        typeof r.op !== "string" ||
        !operations(typeof r.metric === "string" ? r.metric : "").includes(r.op)
      )
        errors.op = "Choose a valid comparison for this metric.";
      if (typeof r.metric === "string" && numeric.includes(r.metric)) {
        if (typeof r.value !== "number" || !Number.isFinite(r.value) || r.value < 0)
          errors.value = "Use a number of 0 or more.";
      } else if (typeof r.value !== "string" || !r.value.trim() || [...r.value].length > 256)
        errors.value = "Enter 1 to 256 characters.";
      else if (r.op === "matches") pattern("value", 256);
      if (r.repo_pattern != null) pattern("repo_pattern", 256);
      if (
        r.harness != null &&
        (typeof r.harness !== "string" || !r.harness.trim() || [...r.harness].length > 256)
      )
        errors.harness = "Enter a harness name of 1 to 256 characters or leave it blank.";
      break;
    case "llm":
      if (!String(r.prompt).trim()) errors.prompt = "Give the judge a prompt.";
  }
  return errors;
}

export function thresholdTest(r: Rule, sample: string) {
  if (!sample) return null;
  const isNumber = typeof r.metric === "string" && numeric.includes(r.metric);
  const a = isNumber ? Number(sample) : sample;
  if (isNumber && (!Number.isFinite(a) || Number(a) < 0)) return null;
  const b = r.value as number | string;
  switch (r.op) {
    case "eq":
      return a === b;
    case "neq":
      return a !== b;
    case "lt":
      return a < b;
    case "lte":
      return a <= b;
    case "gt":
      return a > b;
    case "gte":
      return a >= b;
    case "contains":
      return sample.includes(String(b));
    case "matches":
      return patternTest(String(b), sample);
    default:
      return null;
  }
}

export function summary(rule: Rule): string {
  const r = withDefaults(rule);
  switch (kindOf(r)) {
    case "retry_loop":
      return `a tool fails ${r.min_consecutive} or more times in a row with the same error`;
    case "cache_thrash":
      return `more than ${r.min_input_tokens} input tokens are used and less than ${+(Number(r.max_cache_ratio) * 100).toFixed(6)}% come from cache`;
    case "secret_in_prompt":
      return `at least ${r.min_redactions} secret${r.min_redactions === 1 ? " is" : "s are"} masked`;
    case "scope_drift":
      return `a touched file path matches ${r.paths}`;
    case "latency_spike":
      return [
        r.max_ttft_ms != null && `the first token takes over ${r.max_ttft_ms} ms`,
        r.max_duration_ms != null && `a span lasts over ${r.max_duration_ms} ms`,
      ]
        .filter(Boolean)
        .join(" or ");
    case "event_match":
      return `at least ${r.min_matches} event${r.min_matches === 1 ? "" : "s"} match${r.min_matches === 1 ? "es" : ""} ${[
        Array.isArray(r.event_kinds) && r.event_kinds.length > 0 && `kind ${r.event_kinds.join(" or ")}`,
        r.tool_name && `tool name /${r.tool_name}/`,
        r.tool_status && `status ${r.tool_status}`,
        r.text_pattern && `text or error /${r.text_pattern}/`,
      ]
        .filter(Boolean)
        .join(" and ")}`;
    case "trace_metric":
      return [
        `${human(String(r.metric))} ${operators[String(r.op)]} ${r.value}`,
        r.repo_pattern && `in repos matching ${r.repo_pattern}`,
        r.harness && `on ${r.harness}`,
      ]
        .filter(Boolean)
        .join(" ");
    case "llm":
      return `Stored prompt “${r.prompt}” (disabled)`;
    default:
      return "unknown check";
  }
}
