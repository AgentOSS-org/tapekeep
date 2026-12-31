import { ColHelp } from "./ColHelp";
import { Cost } from "./Cost";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { type SqlResult, isAbort, isUnsupported, runSqlQuery } from "./api";
import { type AlertMessage, ErrorAlert, CopyButton, PageHead, Pill, UnsupportedNotice, errorText } from "./shared";
import {
  type SortDir,
  cliSnippet,
  extractChart,
  formatCell,
  mcpSnippet,
  numericColumns,
  queryFeedback,
  readOnlyProblem,
  sortRows,
  sqlCost,
  sqlPresets,
  toCsv,
} from "./sqlResults";

const LIMITS: ReadonlyArray<number> = [50, 200, 500, 1000];
const VIEWS = "v_traces · v_spans · v_scores · v_signals · v_signal_hits · v_datasets · v_eval_runs";

const COLUMN_HELP = new Map([
  ["repo_slug", "Repository where the traces were recorded."],
  ["traces", "Number of traces in this group."],
  ["cache_pct", "Average share of input tokens read from cache, in percent."],
  ["spend_usd", "Total trace cost in US dollars, including any estimates."],
  ["cached_tokens", "Input tokens read from cache across these traces."],
  ["signal", "Rule that matched the trace."],
  ["source", "Harness or SDK that produced the trace."],
  ["hits", "Number of matches for this rule and source."],
  ["avg_trace_cost", "Average cost in US dollars of matching traces, including any estimates."],
  ["run_uid", "Unique ID of the evaluation run."],
  ["dataset_name", "Dataset used for this run."],
  ["git_sha", "Git commit evaluated in this run."],
  ["model", "Model used for this run."],
  ["pass_pct", "Percentage of cases that passed."],
  ["p95_ms", "95% of cases finished within this many milliseconds."],
  ["cost_usd", "Cost in US dollars. Select cost_estimated on traces or spans to identify estimates."],
  ["cost_estimated", "True when the cost includes an estimate from model prices and token counts."],
]);

function renderCell(name: string, value: unknown, estimate: unknown) {
  const cost = sqlCost(name, value, estimate);
  return cost ? <Cost record={cost} /> : formatCell(value);
}

function downloadText(filename: string, text: string, mime: string): void {
  const url = URL.createObjectURL(new Blob([text], { type: mime }));
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  document.body.appendChild(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function sandboxNote(backend: string): string {
  return backend.toLowerCase().includes("postgres")
    ? "READ ONLY transaction · 5s timeout"
    : "PRAGMA query_only = ON · 5s timeout";
}

interface Shown {
  readonly result: SqlResult;
  readonly sql: string;
  readonly title: string;
  readonly limit: number;
  readonly completedAt: string;
}

export function SqlView({ backend }: { readonly backend: string }) {
  const presets = useMemo(() => sqlPresets(new Date()), []);
  const [preset, setPreset] = useState<string | null>(presets[0]?.id ?? null);
  const [sql, setSql] = useState(presets[0]?.sql ?? "");
  const [limit, setLimit] = useState(200);
  const [shown, setShown] = useState<Shown | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [sort, setSort] = useState<{ readonly column: number; readonly dir: SortDir } | null>(null);
  const [metric, setMetric] = useState<string | null>(null);
  const pending = useRef<AbortController | null>(null);

  const run = useCallback(async (text: string, rowLimit: number, title: string) => {
    pending.current?.abort();
    setAttempt((n) => n + 1);
    const problem = readOnlyProblem(text);
    if (problem) {
      setBusy(false);
      setError(problem);
      return;
    }
    const request = new AbortController();
    pending.current = request;
    setBusy(true);
    setError(null);
    try {
      const result = await runSqlQuery(text, rowLimit, request.signal);
      if (request.signal.aborted) return;
      const completedAt = new Date().toLocaleTimeString([], { hour12: false });
      setShown({ result, sql: text, title, limit: rowLimit, completedAt });
      setSort(null);
      setMetric(null);
      setUnsupported(false);
    } catch (err) {
      if (request.signal.aborted || isAbort(err)) return;
      if (isUnsupported(err)) setUnsupported(true);
      else setError(errorText(err, "The query failed."));
    } finally {
      if (pending.current === request) setBusy(false);
    }
  }, []);

  useEffect(() => {
    const first = presets[0];
    if (first) void run(first.sql, 200, first.chartTitle);
    return () => pending.current?.abort();
  }, [presets, run]);

  const titleFor = (text: string) =>
    presets.find((p) => p.id === preset && p.sql === text)?.chartTitle ?? "Visual breakdown";

  const loadPreset = (id: string) => {
    const next = presets.find((p) => p.id === id);
    if (!next) return;
    setPreset(id);
    setSql(next.sql);
    void run(next.sql, limit, next.chartTitle);
  };

  const result = shown?.result ?? null;
  const runState = busy ? "busy" : error ? "failed" : "done";
  const { label, previous } = queryFeedback(attempt, runState, { sql, limit }, shown);
  const estimateColumn = result?.columns.indexOf("cost_estimated") ?? -1;
  const chart = useMemo(
    () => (shown ? extractChart(shown.result, { valueColumn: metric, sql: shown.sql }) : null),
    [shown, metric],
  );
  const rows = useMemo(
    () => (result ? (sort ? sortRows(result.rows, sort.column, sort.dir) : result.rows) : []),
    [result, sort],
  );
  const numeric = useMemo(() => (result ? numericColumns(result) : []), [result]);

  const sortBy = (column: number) => {
    setSort((cur) =>
      cur?.column === column
        ? cur.dir === "asc"
          ? { column, dir: "desc" }
          : null
        : { column, dir: "asc" },
    );
  };

  const mcp = mcpSnippet(sql, limit);
  const cli = cliSnippet(sql, limit);

  return (
    <div className="page-wrap">
      <PageHead
        title="SQL Workbench & Analytical MCP"
        aside={<Pill tone="ok">{sandboxNote(result?.backend ?? backend)}</Pill>}
      >
        Query your local SQLite archive or team Postgres directly over read-only, access-scoped
        views. The same engine answers <code>tapekeep sql</code> and the <code>/mcp</code>{" "}
        <code>query_sql</code> tool, so an agent sees exactly what you see here.
      </PageHead>

      {unsupported ? (
        <UnsupportedNotice feature="The SQL workbench" endpoint="/v1/sql" />
      ) : (
        <>
          <div className="preset-row" role="group" aria-label="Analytical presets">
            {presets.map((p, at) => (
              <button
                key={p.id}
                type="button"
                className={p.id === preset ? "btn btn-primary" : "btn"}
                aria-pressed={p.id === preset}
                onClick={() => loadPreset(p.id)}
              >
                {at + 1}. {p.title}
              </button>
            ))}
          </div>

          <div className="grid-2">
            <div className="card">
              <div className="card-header card-header-wrap">
                <strong className="card-title">
                  <ColHelp label="Read-Only SQL Query" tip="Choose a preset to run it, or edit a single SELECT query and press Ctrl or ⌘ + Enter." />
                </strong>
                <div className="bar-group">
                  <label className="run-pick">
                    <span>Limit</span>
                    <select
                      className="select"
                      value={limit}
                      onChange={(e) => setLimit(Number(e.target.value))}
                    >
                      {LIMITS.map((n) => (
                        <option key={n} value={n}>
                          {n}
                        </option>
                      ))}
                    </select>
                  </label>
                  <span role="status" aria-live="polite" aria-atomic="true">
                    {attempt > 0 ? (
                      <span key={attempt} className="sql-run" data-state={runState}>
                        {label}
                      </span>
                    ) : null}
                  </span>
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={busy}
                    title="Run the query (Ctrl or ⌘ + Enter)"
                    onClick={() => void run(sql, limit, titleFor(sql))}
                  >
                    {busy ? "Running..." : "▶ Run Query"}
                  </button>
                </div>
              </div>
              <textarea
                className="sql-editor"
                spellCheck={false}
                aria-label="SQL query"
                value={sql}
                onChange={(e) => setSql(e.target.value)}
                onKeyDown={(ev) => {
                  if (ev.key === "Enter" && (ev.ctrlKey || ev.metaKey)) {
                    ev.preventDefault();
                    void run(sql, limit, titleFor(sql));
                  }
                }}
              />
              <ErrorAlert key={attempt} error={error} className="mt-sm" />
              <div className="sql-views">
                <ColHelp label="Views" tip="Queries can read these views. Each view includes only records you have permission to see." /> {VIEWS}
              </div>
              <div className="sql-views" title="What reads the same on SQLite and PostgreSQL">
                Dates are text: started_at &gt;= &apos;2026-12-01&apos; · yes/no columns: WHERE enabled
              </div>
              <div className="snippet-row">
                <span className="snippet-lbl">Agent MCP</span>
                <code className="snippet-text" title={mcp}>
                  {mcp}
                </code>
                <CopyButton text={mcp} label="Copy" />
              </div>
              <div className="snippet-row">
                <span className="snippet-lbl">CLI</span>
                <code className="snippet-text" title={cli}>
                  {cli}
                </code>
                <CopyButton text={cli} label="Copy" />
              </div>
            </div>

            <div className="card">
              <div className="card-header card-header-wrap">
                <strong className="card-title">
                  <ColHelp label={shown?.title ?? "Visual breakdown"} tip="Bars compare a numeric column across the first rows returned by the query." />
                </strong>
                {previous ? <Pill tone="warn">Showing previous result</Pill> : null}
                {shown ? (
                  <span className="sql-timing">
                    Ran {shown.completedAt} ·{" "}
                    {shown.result.elapsed_ms.toLocaleString("en-US", { maximumFractionDigits: 2 })} ms ·{" "}
                    {shown.result.backend}
                  </span>
                ) : null}
              </div>
              {chart ? (
                <>
                  <div className="chart-meta">
                    <span>
                      {chart.labelColumns.join(" · ") || "row"} by{" "}
                      {chart.choices.length > 1 ? (
                        <select
                          className="select select-inline"
                          aria-label="Column to chart"
                          value={chart.valueColumn}
                          onChange={(e) => setMetric(e.target.value)}
                        >
                          {chart.choices.map((name) => (
                            <option key={name} value={name}>
                              {name}
                            </option>
                          ))}
                        </select>
                      ) : (
                        <strong>{chart.valueColumn}</strong>
                      )}
                    </span>
                    {chart.shownOf > chart.bars.length ? (
                      <span>
                        first {chart.bars.length} of {chart.shownOf.toLocaleString()} rows
                      </span>
                    ) : null}
                  </div>
                  <div className="chart-bars" role="list" aria-label={`${chart.valueColumn} by row`}>
                    {chart.bars.map((bar, at) => (
                      <div
                        key={`${at}-${bar.label}`}
                        className="chart-bar-row"
                        role="listitem"
                        title={`${bar.label}: ${bar.cost?.cost_estimated ? "~" : ""}${bar.text} ${chart.valueColumn}`}
                      >
                        <span className="chart-bar-label">{bar.label}</span>
                        <svg
                          className="chart-bar-svg"
                          viewBox="0 0 100 14"
                          preserveAspectRatio="none"
                          aria-hidden="true"
                        >
                          <rect className="chart-bar-bg" x="0" y="0" width="100" height="14" rx="0.5" ry="3" />
                          <rect
                            className={bar.value < 0 ? "chart-bar-fill chart-bar-neg" : "chart-bar-fill"}
                            x="0"
                            y="0"
                            width={bar.pct}
                            height="14"
                            rx="0.5"
                            ry="3"
                          />
                        </svg>
                        <span className="chart-bar-val">
                          {bar.cost ? <Cost record={bar.cost} /> : bar.text}
                        </span>
                      </div>
                    ))}
                  </div>
                </>
              ) : (
                <div className="empty-state">
                  {busy && !result
                    ? "Running the query..."
                    : result && result.rows.length === 0
                      ? "The query returned no rows."
                      : result
                        ? "No numeric column to chart. Select a count, sum or average to see bars."
                        : "Run a query to see its breakdown."}
                </div>
              )}
            </div>
          </div>

          <div className="card">
            <div className="card-header card-header-wrap">
              <div className="bar-group">
                <strong className="card-title">
                  <ColHelp label="Result Rows" tip="Click a column to sort the returned rows. CSV exports use the current sort order." />
                </strong>
                {result ? (
                  <Pill>
                    {result.row_count.toLocaleString()} row{result.row_count === 1 ? "" : "s"}
                  </Pill>
                ) : null}
                {previous ? <Pill tone="warn">Showing previous result</Pill> : null}
                {result?.truncated ? (
                  <Pill tone="warn" title="The limit cut this result short. Raise the limit or narrow the query.">
                    truncated at limit
                  </Pill>
                ) : null}
              </div>
              <button
                type="button"
                className="btn"
                disabled={!result || result.columns.length === 0}
                onClick={() => {
                  if (result) {
                    downloadText(
                      `tapekeep-${preset ?? "query"}.csv`,
                      toCsv({ columns: result.columns, rows }),
                      "text/csv;charset=utf-8",
                    );
                  }
                }}
              >
                Export CSV
              </button>
            </div>
            {result && result.columns.length > 0 ? (
              <div className="table-scroll table-scroll-tall">
                <table className="data-table">
                  <thead>
                    <tr>
                      {result.columns.map((name, col) => {
                        const dir = sort?.column === col ? sort.dir : null;
                        return (
                          <th
                            key={`${col}-${name}`}
                            className={numeric.includes(col) ? "num-cell" : undefined}
                            aria-sort={dir === "asc" ? "ascending" : dir === "desc" ? "descending" : "none"}
                          >
                            <ColHelp
                              label={name}
                              tip={`${COLUMN_HELP.get(name) ?? "Column returned by your query."} Click to sort ascending, descending, then reset.`}
                              onSort={() => sortBy(col)}
                            >
                              <span className="th-arrow" aria-hidden="true">
                                {dir === "asc" ? "▲" : dir === "desc" ? "▼" : ""}
                              </span>
                            </ColHelp>
                          </th>
                        );
                      })}
                    </tr>
                  </thead>
                  <tbody>
                    {rows.map((row, at) => (
                      <tr key={at}>
                        {result.columns.map((name, col) => (
                          <td
                            key={col}
                            className={
                              row[col] === null || row[col] === undefined
                                ? "mono muted"
                                : numeric.includes(col)
                                  ? "num-cell"
                                  : "mono"
                            }
                          >
                            {renderCell(name, row[col], row[estimateColumn])}
                          </td>
                        ))}
                      </tr>
                    ))}
                    {rows.length === 0 ? (
                      <tr>
                        <td colSpan={result.columns.length} className="muted">
                          No rows.
                        </td>
                      </tr>
                    ) : null}
                  </tbody>
                </table>
              </div>
            ) : (
              <div className="empty-state">{busy ? "Running the query..." : "No result yet."}</div>
            )}
          </div>
        </>
      )}
    </div>
  );
}
