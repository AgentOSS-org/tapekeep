import type { SessionSignalBadge, SignalRule } from "./api";
import type { Tone } from "./format";

export const BUILT_IN_SIGNALS: ReadonlyArray<string> = [
  "retry-loop",
  "cache-thrash",
  "secret-in-prompt",
  "scope-drift",
  "latency-spike",
];

export function isBuiltInSignal(name: string): boolean {
  return BUILT_IN_SIGNALS.includes(name);
}

// why: the server stores a judge rule but nothing runs it yet, so it answers 400 to turning one on or testing it
export const JUDGE_NOT_RUN = "LLM-judge rules are stored, but no part of Tapekeep runs them yet, so they stay off.";

export function isJudgeRule(rule: { readonly mode: string }): boolean {
  return rule.mode === "llm";
}

// why: daily_7d is seven windows of 24 hours that end now, oldest first, and not calendar days
export function sparkDayLabel(at: number, of: number): string {
  const back = of - 1 - at;
  if (back <= 0) return "last 24 hours";
  return back === 1 ? "1 day earlier" : `${back} days earlier`;
}

export function severityTone(severity: string): Tone {
  if (severity === "high" || severity === "critical") return "danger";
  if (severity === "medium") return "warn";
  return severity === "info" || severity === "low" ? "cobalt" : "plain";
}

function severityRank(severity: string): number {
  const tone = severityTone(severity);
  return tone === "danger" ? 0 : tone === "warn" ? 1 : tone === "cobalt" ? 2 : 3;
}

interface Flagged {
  readonly session_uid: string;
  readonly signals?: ReadonlyArray<SessionSignalBadge>;
}

interface Scored {
  readonly avg_score?: number | null;
}

// why: an older server ignores the signal filter, and the hits list knows sessions whose badges were not sent
export function filterBySignal<T extends Flagged>(
  sessions: ReadonlyArray<T>,
  name: string,
  hitSessions?: ReadonlySet<string>,
): ReadonlyArray<T> {
  if (!name) return sessions;
  return sessions.filter(
    (s) =>
      (s.signals ?? []).some((badge) => badge.name === name) ||
      (hitSessions?.has(s.session_uid) ?? false),
  );
}

export const LOW_SCORE_BELOW = 0.7;

export function filterByLowScore<T extends Scored>(
  sessions: ReadonlyArray<T>,
  below = LOW_SCORE_BELOW,
): ReadonlyArray<T> {
  return sessions.filter((s) => typeof s.avg_score === "number" && s.avg_score < below);
}

export function sortedBadges(
  badges: ReadonlyArray<SessionSignalBadge> | undefined,
): ReadonlyArray<SessionSignalBadge> {
  return [...(badges ?? [])].sort(
    (a, b) => severityRank(a.severity) - severityRank(b.severity) || a.name.localeCompare(b.name),
  );
}

export interface SignalFacet {
  readonly name: string;
  readonly severity: string;
  readonly count: number;
  readonly window: "24h" | "shown";
}

// why: without the signals API the badges on the rows already shown still say which signals fired
export function signalFacets(
  rules: ReadonlyArray<SignalRule> | null,
  sessions: ReadonlyArray<Flagged>,
): ReadonlyArray<SignalFacet> {
  if (rules) {
    return rules
      .filter((r) => r.enabled || r.hits_24h > 0)
      .map((r) => ({ name: r.name, severity: r.severity, count: r.hits_24h, window: "24h" as const }))
      .sort((a, b) => severityRank(a.severity) - severityRank(b.severity) || b.count - a.count);
  }
  const seen = new Map<string, SignalFacet>();
  for (const s of sessions) {
    for (const badge of s.signals ?? []) {
      const known = seen.get(badge.name);
      seen.set(badge.name, {
        name: badge.name,
        severity: badge.severity,
        count: (known?.count ?? 0) + 1,
        window: "shown",
      });
    }
  }
  return [...seen.values()].sort(
    (a, b) => severityRank(a.severity) - severityRank(b.severity) || b.count - a.count,
  );
}

export interface SparkBar {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  readonly value: number;
  readonly hot: boolean;
}

export const SPARK_W = 100;
export const SPARK_H = 26;
const SPARK_GAP = 2;

export function sparkBars(daily: ReadonlyArray<number>, severity: string): ReadonlyArray<SparkBar> {
  const days = daily.map((v) => (Number.isFinite(v) && v > 0 ? v : 0));
  if (days.length === 0) return [];
  const max = Math.max(...days);
  const width = (SPARK_W - SPARK_GAP * (days.length - 1)) / days.length;
  const alarming = severityTone(severity) === "danger" || severityTone(severity) === "warn";
  return days.map((value, i) => {
    const height = max > 0 ? Math.max(2, (value / max) * (SPARK_H - 2)) : 2;
    return {
      x: i * (width + SPARK_GAP),
      y: SPARK_H - height,
      width,
      height,
      value,
      hot: alarming && value > 0 && value >= max * 0.8,
    };
  });
}

type Json = Readonly<Record<string, unknown>>;

function asObject(value: unknown): Json | null {
  if (typeof value === "string") {
    try {
      return asObject(JSON.parse(value) as unknown);
    } catch {
      return null;
    }
  }
  return typeof value === "object" && value !== null && !Array.isArray(value) ? (value as Json) : null;
}

function shown(value: unknown): string {
  if (typeof value === "string") return /^[\w.:/-]+$/.test(value) ? value : JSON.stringify(value);
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return JSON.stringify(value) ?? "null";
}

const EXPRESSION_KEYS = ["expr", "expression", "when", "condition"];
const NAME_KEYS = ["kind", "type", "detector", "check"];

// why: the server owns the rule format, so the card shows what is stored and never a rule this console made up
export function ruleExpression(rule: { readonly mode: string; readonly rule_json: unknown }): string {
  const json = asObject(rule.rule_json);
  if (!json) {
    if (typeof rule.rule_json === "string" && rule.rule_json.trim()) return rule.rule_json.trim();
    return rule.mode === "llm" ? "prompt: (not configured)" : "(no rule parameters)";
  }
  for (const key of EXPRESSION_KEYS) {
    const value = json[key];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  if (typeof json.prompt === "string" && json.prompt.trim()) {
    return `prompt: ${JSON.stringify(json.prompt.trim())}`;
  }
  const nameKey = NAME_KEYS.find((key) => typeof json[key] === "string" && json[key] !== "");
  const params = Object.entries(json).filter(([key]) => key !== nameKey);
  if (nameKey) {
    return `${String(json[nameKey])}(${params.map(([k, v]) => `${k}=${shown(v)}`).join(", ")})`;
  }
  if (params.length === 0) return "(no rule parameters)";
  return params.map(([k, v]) => `${k} = ${shown(v)}`).join(" AND ");
}

export function hitsBadge(rule: SignalRule): { readonly text: string; readonly tone: Tone } {
  if (!rule.enabled) return { text: isJudgeRule(rule) ? "Stored, not run" : "Disabled", tone: "plain" };
  if (rule.hits_24h > 0) {
    return {
      text: `${rule.hits_24h.toLocaleString("en-US")} hit${rule.hits_24h === 1 ? "" : "s"} / 24h`,
      tone: severityTone(rule.severity),
    };
  }
  if (rule.hits_7d > 0) {
    return { text: `${rule.hits_7d.toLocaleString("en-US")} / 7d`, tone: "plain" };
  }
  return { text: "Healthy", tone: "ok" };
}

export function signalNameProblem(name: string, taken: ReadonlyArray<string>): string | null {
  const trimmed = name.trim();
  if (!trimmed) return "Give the rule a name.";
  // why: the same check as the server, so a name it takes is never refused here
  if (!/^[a-z0-9][a-z0-9.-]*$/.test(trimmed)) {
    return "Use lowercase letters, digits, dashes and dots, starting with a letter or digit, like cost-spike.";
  }
  if (trimmed.length > 64) return "Keep the name to 64 characters or fewer.";
  return taken.includes(trimmed) ? `A rule named ${trimmed} already exists.` : null;
}

export type ParsedRule =
  | { readonly ok: true; readonly value: Json }
  | { readonly ok: false; readonly problem: string };

export function parseRuleJson(text: string): ParsedRule {
  if (!text.trim()) return { ok: false, problem: "The rule needs a JSON object." };
  try {
    const value = JSON.parse(text) as unknown;
    if (typeof value !== "object" || value === null || Array.isArray(value)) {
      return { ok: false, problem: "The rule must be a JSON object, like {\"key\": 1}." };
    }
    return { ok: true, value: value as Json };
  } catch (err) {
    return { ok: false, problem: `Not valid JSON: ${err instanceof Error ? err.message : "parse error"}` };
  }
}
