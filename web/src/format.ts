export function formatDurationMs(ms: number): string {
  if (ms <= 0) return "0s";
  if (ms < 999.5) return `${Math.max(1, Math.round(ms))}ms`;
  if (ms < 9950) return `${(ms / 1000).toFixed(1)}s`;
  const sec = Math.round(ms / 1000);
  if (sec < 60) return `${sec}s`;
  return `${Math.floor(sec / 60)}m ${sec % 60}s`;
}

export function isNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

export function formatUsd(value: number | null | undefined): string {
  if (!isNumber(value)) return "-";
  const abs = Math.abs(value);
  // why: a production call often costs a fraction of a cent, and "$0.00" would say it was free
  const digits = abs === 0 || abs >= 0.01 ? 2 : abs >= 0.001 ? 3 : 4;
  return `${value < 0 ? "-" : ""}$${abs.toFixed(digits)}`;
}

export function formatPct(ratio: number | null | undefined, digits = 1): string {
  return isNumber(ratio) ? `${(ratio * 100).toFixed(digits)}%` : "-";
}

export function formatScore(value: number | null | undefined): string {
  return isNumber(value) ? value.toFixed(2) : "-";
}

export type Tone = "ok" | "warn" | "danger" | "cobalt" | "purple" | "plain";

export function scoreTone(value: number | null | undefined): Tone {
  if (!isNumber(value)) return "plain";
  if (value >= 0.85) return "ok";
  return value >= 0.7 ? "warn" : "danger";
}

export function formatUtc(iso: string): string {
  return iso.slice(0, 19).replace("T", " ");
}

export function shortUid(uid: string, keep = 14): string {
  return uid.length > keep + 1 ? `${uid.slice(0, keep)}…` : uid;
}

export function prettyJson(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

export function formatRelativeAge(iso: string, now = Date.now()): string {
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) return iso.slice(0, 10);
  const diffSec = Math.max(0, Math.floor((now - ms) / 1000));
  if (diffSec < 60) return `${diffSec}s`;
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) return `${diffHr}h`;
  return `${Math.floor(diffHr / 24)}d`;
}
