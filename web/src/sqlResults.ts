export interface SqlTable {
  readonly columns: ReadonlyArray<string>;
  readonly rows: ReadonlyArray<ReadonlyArray<unknown>>;
}

// why: Postgres sends NUMERIC as text, and a chart must still see those as numbers
export function asNumber(value: unknown): number | null {
  if (typeof value === "number") return Number.isFinite(value) ? value : null;
  if (typeof value === "string" && /^-?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/.test(value.trim())) {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

function isMissing(value: unknown): boolean {
  return value === null || value === undefined;
}

export function numericColumns(table: SqlTable): ReadonlyArray<number> {
  const found: number[] = [];
  for (let col = 0; col < table.columns.length; col += 1) {
    let numbers = 0;
    let others = 0;
    for (const row of table.rows) {
      const value = row[col];
      if (isMissing(value)) continue;
      if (asNumber(value) === null) others += 1;
      else numbers += 1;
    }
    if (numbers > 0 && others === 0) found.push(col);
  }
  return found;
}

export function formatCell(value: unknown): string {
  if (isMissing(value)) return "NULL";
  if (typeof value === "number") {
    if (Number.isInteger(value)) return value.toLocaleString("en-US");
    const abs = Math.abs(value);
    const digits = abs !== 0 && abs < 0.01 ? 6 : abs < 100 ? 3 : 2;
    return value.toLocaleString("en-US", { maximumFractionDigits: digits });
  }
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? "true" : "false";
  return JSON.stringify(value) ?? "";
}

function csvText(value: unknown): string {
  if (isMissing(value)) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return JSON.stringify(value) ?? "";
}

// why: a trace title is text somebody else wrote, and a spreadsheet runs a cell that starts like a formula
function defused(value: unknown, text: string): string {
  return typeof value === "string" && /^[=+\-@\t\r]/.test(text) && asNumber(text) === null
    ? `'${text}`
    : text;
}

function csvCell(value: unknown): string {
  const text = defused(value, csvText(value));
  return /[",\r\n]|^\s|\s$/.test(text) ? `"${text.replace(/"/g, '""')}"` : text;
}

export function toCsv(table: SqlTable): string {
  const lines = [table.columns, ...table.rows].map((row) => row.map(csvCell).join(","));
  return `${lines.join("\r\n")}\r\n`;
}

export type SortDir = "asc" | "desc";

export function sortRows(
  rows: ReadonlyArray<ReadonlyArray<unknown>>,
  column: number,
  dir: SortDir,
): ReadonlyArray<ReadonlyArray<unknown>> {
  const sign = dir === "asc" ? 1 : -1;
  return rows
    .map((row, at) => ({ row, at }))
    .sort((a, b) => {
      const x = a.row[column];
      const y = b.row[column];
      // why: rows without a value stay at the end in both directions
      if (isMissing(x) || isMissing(y)) {
        return isMissing(x) && isMissing(y) ? a.at - b.at : isMissing(x) ? 1 : -1;
      }
      const nx = asNumber(x);
      const ny = asNumber(y);
      const order =
        nx !== null && ny !== null
          ? nx - ny
          : formatCell(x).localeCompare(formatCell(y), "en", { numeric: true });
      return order !== 0 ? order * sign : a.at - b.at;
    })
    .map((entry) => entry.row);
}

// SQLite returns 0/1 and Postgres returns booleans. A query may omit provenance altogether.
export function sqlCost(name: string, value: unknown, flag: unknown) {
  if (name !== "cost_usd" || (typeof flag !== "boolean" && flag !== 0 && flag !== 1)) return null;
  const amount = asNumber(value);
  return amount === null ? null : { cost_usd: amount, cost_estimated: Boolean(flag) };
}

export interface ChartBar {
  readonly cost: ReturnType<typeof sqlCost>;
  readonly label: string;
  readonly value: number;
  readonly pct: number;
  readonly text: string;
}

export interface Chart {
  readonly labelColumns: ReadonlyArray<string>;
  readonly valueColumn: string;
  readonly choices: ReadonlyArray<string>;
  readonly bars: ReadonlyArray<ChartBar>;
  readonly shownOf: number;
}

export const MAX_CHART_BARS = 12;

export function orderByColumn(sql: string): string | null {
  const found = [...sql.matchAll(/order\s+by\s+((?:[a-z_][\w]*\.)?[a-z_][\w]*)/gi)];
  const last = found[found.length - 1]?.[1];
  return last ? (last.split(".").pop() ?? null) : null;
}

export function extractChart(
  table: SqlTable,
  options: { readonly valueColumn?: string | null; readonly sql?: string } = {},
): Chart | null {
  if (table.rows.length === 0) return null;
  const estimate = table.columns.includes("cost_usd") ? table.columns.indexOf("cost_estimated") : -1;
  const numeric = numericColumns(table).filter((i) => i !== estimate);
  if (numeric.length === 0) return null;
  const textColumns = table.columns.map((_, i) => i).filter((i) => i !== estimate && !numeric.includes(i));
  // why: a result of numbers only still needs a name for each bar, so its first column becomes that name
  const labelAt = textColumns.length > 0 ? textColumns.slice(0, 2) : numeric.length > 1 ? [numeric[0]!] : [];
  const valueAt = numeric.filter((i) => !labelAt.includes(i));
  if (valueAt.length === 0) return null;
  const choices = valueAt.map((i) => table.columns[i] ?? "");
  const ordered = options.sql ? orderByColumn(options.sql) : null;
  const wanted = [options.valueColumn, ordered].find((name) => name && choices.includes(name));
  const valueColumn = wanted ?? choices[0]!;
  const valueIdx = table.columns.indexOf(valueColumn);

  const kept = table.rows.filter((row) => asNumber(row[valueIdx]) !== null);
  const top = kept.slice(0, MAX_CHART_BARS);
  let max = 0;
  for (const row of top) max = Math.max(max, Math.abs(asNumber(row[valueIdx]) ?? 0));
  const bars = top.map((row, at): ChartBar => {
    const value = asNumber(row[valueIdx]) ?? 0;
    const names = labelAt.map((i) => formatCell(row[i]));
    const label =
      names.length === 0 ? `row ${at + 1}` : names.length === 1 ? names[0]! : `${names[0]} (${names[1]})`;
    return {
      label,
      value,
      pct: max > 0 ? (Math.abs(value) / max) * 100 : 0,
      text: formatCell(value),
      cost: sqlCost(valueColumn, value, row[estimate]),
    };
  });
  return {
    labelColumns: labelAt.map((i) => table.columns[i] ?? ""),
    valueColumn,
    choices,
    bars,
    shownOf: kept.length,
  };
}

function oneLine(sql: string): string {
  return sql.replace(/\s+/g, " ").trim().replace(/;$/, "");
}

export function mcpSnippet(sql: string, limit: number): string {
  return `query_sql(${JSON.stringify({ sql: oneLine(sql), limit })})`;
}

export function cliSnippet(sql: string, limit: number): string {
  return `tapekeep sql '${oneLine(sql).replace(/'/g, "'\\''")}' --limit ${limit}`;
}

function withoutCommentsAndText(sql: string): string {
  return sql
    .replace(/'(?:[^']|'')*'/g, "''")
    .replace(/--[^\n]*/g, " ")
    .replace(/\/\*[^]*?\*\//g, " ");
}

// why: the server is the one that refuses a query; this only saves a round trip for the plain mistakes
export function readOnlyProblem(sql: string): string | null {
  const bare = withoutCommentsAndText(sql).trim().replace(/;\s*$/, "");
  if (!bare) return "Write a SELECT query first.";
  if (bare.includes(";")) return "Run one statement at a time.";
  if (!/^(?:select|with)\b/i.test(bare)) return "Only SELECT and WITH queries run here; the archive is read-only.";
  return null;
}

interface QuerySettings {
  readonly sql: string;
  readonly limit: number;
}

export function queryFeedback(
  attempt: number,
  state: "busy" | "failed" | "done",
  editor: QuerySettings,
  shown: QuerySettings | null,
) {
  // A rerun can finish before the next paint, with the same duration and wall-clock second.
  const suffix = state === "busy" ? "…" : state === "failed" ? "failed" : "✓";
  return {
    label: `Run #${attempt} ${suffix}`,
    previous: shown !== null && (state !== "done" || shown.sql !== editor.sql || shown.limit !== editor.limit),
  };
}

export interface SqlPreset {
  readonly id: string;
  readonly title: string;
  readonly chartTitle: string;
  readonly sql: string;
}

function dayBefore(now: Date, days: number): string {
  return new Date(now.getTime() - days * 86400000).toISOString().slice(0, 10);
}

// why: a plain date compares the same way in SQLite and Postgres, and their date functions do not
export function sqlPresets(now: Date): ReadonlyArray<SqlPreset> {
  return [
    {
      id: "cost-cache",
      title: "Cost & Cache Savings by Repo",
      chartTitle: "Cache savings & spend by repo (last 30 days)",
      sql: `SELECT repo_slug,
       COUNT(*) AS traces,
       AVG(cache_hit_ratio) * 100 AS cache_pct,
       SUM(cost_usd) AS spend_usd,
       SUM(cache_read_tokens) AS cached_tokens
FROM v_traces
WHERE started_at >= '${dayBefore(now, 30)}'
GROUP BY repo_slug
ORDER BY cached_tokens DESC
LIMIT 10`,
    },
    {
      id: "signals-source",
      title: "Top Behavioral Signals by Source",
      chartTitle: "Top behavioral signals by source (last 7 days)",
      sql: `SELECT h.signal_name AS signal,
       t.harness AS source,
       COUNT(*) AS hits,
       AVG(t.cost_usd) AS avg_trace_cost
FROM v_signal_hits h
JOIN v_traces t ON t.trace_uid = h.trace_uid
WHERE h.created_at >= '${dayBefore(now, 7)}'
GROUP BY h.signal_name, t.harness
ORDER BY hits DESC
LIMIT 20`,
    },
    {
      id: "eval-progress",
      title: "Eval Pass Rate Progression",
      chartTitle: "Eval pass rate progression across runs",
      sql: `SELECT run_uid,
       dataset_name,
       git_sha,
       model,
       pass_rate * 100 AS pass_pct,
       p95_ms,
       total_cost_usd AS cost_usd
FROM v_eval_runs
ORDER BY created_at DESC
LIMIT 12`,
    },
  ];
}
