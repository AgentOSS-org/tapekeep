import type { StoredEvent, EvalCaseResult, EvalCompare, EvalCompareCase, EvalRunSummary } from "./api";
import type { Tone } from "./format";

export type CaseStatus = "improved" | "regressed" | "same_pass" | "same_fail" | "new" | "removed";

const STATUSES: ReadonlyArray<CaseStatus> = [
  "regressed",
  "improved",
  "new",
  "removed",
  "same_fail",
  "same_pass",
];

function num(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

// why: a server that sends no status, or one this console does not know, still gets the right badge
export function caseStatus(c: Pick<EvalCompareCase, "baseline" | "candidate" | "status">): CaseStatus {
  if ((STATUSES as ReadonlyArray<string>).includes(c.status)) return c.status as CaseStatus;
  if (!c.baseline) return "new";
  if (!c.candidate) return "removed";
  if (c.baseline.passed === c.candidate.passed) return c.candidate.passed ? "same_pass" : "same_fail";
  return c.candidate.passed ? "improved" : "regressed";
}

export function resultLabel(result: EvalCaseResult | null): string {
  if (!result) return "—";
  const score = num(result.score_num);
  const verdict = result.passed ? "PASS" : result.error_text ? "ERROR" : "FAIL";
  return score === null ? verdict : `${verdict} (${score.toFixed(2)})`;
}

export function delta(baseline: unknown, candidate: unknown): number | null {
  const b = num(baseline);
  const c = num(candidate);
  return b === null || c === null ? null : c - b;
}

function signed(value: number, text: string): string {
  return value > 0 ? `+${text}` : value < 0 ? `-${text}` : text;
}

export function formatMsDelta(ms: number | null): string {
  if (ms === null) return "—";
  const abs = Math.abs(ms);
  if (abs < 0.5) return "0ms";
  return signed(ms, abs < 999.5 ? `${Math.round(abs)}ms` : `${(abs / 1000).toFixed(1)}s`);
}

export function formatUsdDelta(usd: number | null): string {
  if (usd === null) return "—";
  const abs = Math.abs(usd);
  if (abs < 0.00005) return "$0.00";
  return signed(usd, `$${abs.toFixed(abs < 0.01 ? 4 : 2)}`);
}

export type DeltaTone = "good" | "bad" | "flat";

export function deltaTone(value: number | null, lowerIsBetter: boolean): DeltaTone {
  if (value === null || Math.abs(value) < 1e-9) return "flat";
  return value < 0 === lowerIsBetter ? "good" : "bad";
}

export function statusBadge(
  c: Pick<EvalCompareCase, "baseline" | "candidate" | "status">,
): { readonly label: string; readonly tone: Tone } {
  const status = caseStatus(c);
  if (status === "improved") return { label: "IMPROVED", tone: "ok" };
  if (status === "regressed") return { label: "REGRESSED", tone: "danger" };
  if (status === "new") return { label: "NEW CASE", tone: "cobalt" };
  if (status === "removed") return { label: "REMOVED", tone: "plain" };
  if (status === "same_fail") return { label: "STILL FAILING", tone: "warn" };
  const cheaper = (delta(c.baseline?.cost_usd, c.candidate?.cost_usd) ?? 0) < -0.00005;
  const faster = (delta(c.baseline?.latency_ms, c.candidate?.latency_ms) ?? 0) < -0.5;
  const note = cheaper ? " · CHEAPER" : faster ? " · FASTER" : "";
  return { label: `SAME${note}`, tone: "cobalt" };
}

export interface CompareSummary {
  readonly passRate: { readonly text: string; readonly tone: DeltaTone };
  readonly cost: { readonly text: string; readonly tone: DeltaTone };
  readonly p95: { readonly text: string; readonly tone: DeltaTone };
  readonly counts: Readonly<Record<CaseStatus, number>>;
}

function pct(ratio: number | null): string {
  return ratio === null ? "—" : `${(ratio * 100).toFixed(1)}%`;
}

function seconds(ms: number | null): string {
  if (ms === null) return "—";
  return ms < 999.5 ? `${Math.round(ms)}ms` : `${(ms / 1000).toFixed(1)}s`;
}

function usd(value: number | null): string {
  return value === null ? "—" : `$${value.toFixed(2)}`;
}

export function summarizeCompare(cmp: EvalCompare): CompareSummary {
  const { baseline: b, candidate: c } = cmp;
  const passDelta = num(cmp.pass_rate_delta) ?? delta(b.pass_rate, c.pass_rate);
  const p95Delta = num(cmp.p95_ms_delta) ?? delta(b.p95_ms, c.p95_ms);
  const costDelta = num(cmp.cost_usd_delta) ?? delta(b.total_cost_usd, c.total_cost_usd);
  const baseCost = num(b.total_cost_usd);
  const costPct =
    costDelta !== null && baseCost !== null && baseCost > 0
      ? ` (${signed(costDelta, `${Math.abs((costDelta / baseCost) * 100).toFixed(1)}%`)})`
      : "";
  const counts: Record<CaseStatus, number> = {
    improved: 0,
    regressed: 0,
    same_pass: 0,
    same_fail: 0,
    new: 0,
    removed: 0,
  };
  for (const one of cmp.cases) counts[caseStatus(one)] += 1;
  return {
    passRate: {
      text: `Pass rate ${pct(num(b.pass_rate))} → ${pct(num(c.pass_rate))}${
        passDelta === null ? "" : ` (${signed(passDelta, `${Math.abs(passDelta * 100).toFixed(1)} pts`)})`
      }`,
      tone: deltaTone(passDelta, false),
    },
    cost: {
      text: `Cost/run ${usd(num(b.total_cost_usd))} → ${usd(num(c.total_cost_usd))}${costPct}`,
      tone: deltaTone(costDelta, true),
    },
    p95: {
      text: `P95 latency ${seconds(num(b.p95_ms))} → ${seconds(num(c.p95_ms))}`,
      tone: deltaTone(p95Delta, true),
    },
    counts,
  };
}

// why: the cases that changed are the ones somebody opens this table for
export function sortCases(cases: ReadonlyArray<EvalCompareCase>): ReadonlyArray<EvalCompareCase> {
  return cases
    .map((one, at) => ({ one, at }))
    .sort(
      (a, b) =>
        STATUSES.indexOf(caseStatus(a.one)) - STATUSES.indexOf(caseStatus(b.one)) || a.at - b.at,
    )
    .map((entry) => entry.one);
}

export interface RunPair {
  readonly baseline: string | null;
  readonly candidate: string | null;
}

// why: the newest run is what was just tried, and the run it named as its baseline is what it is measured against
export function defaultRunPair(runs: ReadonlyArray<EvalRunSummary>): RunPair {
  const newestFirst = [...runs].sort((a, b) => b.created_at.localeCompare(a.created_at));
  const candidate = newestFirst[0];
  if (!candidate) return { baseline: null, candidate: null };
  const named = newestFirst.find(
    (r) => r.run_uid === candidate.baseline_run_uid && r.run_uid !== candidate.run_uid,
  );
  const baseline = named ?? newestFirst[1];
  return { baseline: baseline?.run_uid ?? null, candidate: candidate.run_uid };
}

function shellWord(text: string): string {
  return /^[A-Za-z0-9_./:=@-]+$/.test(text) ? text : `'${text.replace(/'/g, "'\\''")}'`;
}

export const DEFAULT_EVAL_CMD = "./scripts/eval-agent.sh";

export function evalCliCommand(
  dataset: string | null,
  baselineRunUid: string | null,
  cmd = DEFAULT_EVAL_CMD,
): string {
  const parts = [
    "tapekeep eval run",
    dataset ? shellWord(dataset) : "<dataset>",
    `--cmd "${cmd.replace(/["\\$`]/g, "\\$&")}"`,
  ];
  if (baselineRunUid) parts.push(`--baseline ${shellWord(baselineRunUid)}`);
  return parts.join(" ");
}

export function runLabel(run: EvalRunSummary): string {
  const parts = [run.name || run.run_uid];
  if (run.git_sha) parts.push(run.git_sha.slice(0, 7));
  if (run.model) parts.push(run.model);
  return parts.join(" · ");
}

export function datasetNameProblem(name: string, taken: readonly string[] = []): string | null {
  const n = name.trim();
  if (!n) return "Give the dataset a name.";
  if (n.startsWith("ds_") || /[\\/]/.test(n)) return "Avoid slashes and the reserved prefix ds_.";
  if ([...n].length > 120 || /\p{Cc}/u.test(n)) return "Use a single line with up to 120 characters.";
  return taken.includes(n) ? "A dataset with this name already exists." : null;
}

// Mirror datasets::fill_from_trace. Pin the displayed pair when submitting, even if more spans arrive.
export function datasetSnapshot(events: readonly StoredEvent[], eventUid: string | null) {
  const ordered = [...events].sort(
    (a, b) => a.seq_num - b.seq_num || (a.event_uid < b.event_uid ? -1 : a.event_uid > b.event_uid ? 1 : 0),
  );
  const i = ordered.findIndex((e) => e.event_uid === eventUid);
  const own = ordered[i];
  const question = (e: StoredEvent) => e.event_kind === "user_msg" && e.text_body !== "";
  const answer = (e: StoredEvent) => e.event_kind === "assistant_msg" && e.text_body !== "";
  const input = !own
    ? ordered.find(question)
    : own.event_kind === "user_msg"
      ? own
      : ordered.slice(0, i).reverse().find(question);
  const expected = !own
    ? ordered.reverse().find(answer)
    : own.event_kind === "user_msg"
      ? ordered.slice(i + 1).find(answer)
      : own;
  const snapshot = (e: StoredEvent | undefined) => (e ? { text: e.text_body, event_uid: e.event_uid } : null);
  return { input: snapshot(input), expected: snapshot(expected) };
}
