import test from "node:test";
import assert from "node:assert/strict";
import {
  MAX_CHART_BARS,
  asNumber,
  cliSnippet,
  extractChart,
  formatCell,
  mcpSnippet,
  numericColumns,
  orderByColumn,
  queryFeedback,
  readOnlyProblem,
  sortRows,
  sqlCost,
  sqlPresets,
  toCsv,
} from "../src/sqlResults.ts";

const byRepo = {
  columns: ["repo_slug", "traces", "cache_pct", "spend_usd", "cached_tokens"],
  rows: [
    ["github.com/acme/tapekeep", 612, 86.4, 41.2, 2489000],
    ["github.com/acme/search-core", 408, 71.2, 68.5, 1541000],
    ["prod · billing-agent", 390, 64.8, 32.1, 894000],
    [null, 3, null, 0.4, 0],
  ],
};

test("CSV keeps every row, quotes what needs quoting and ends lines the way spreadsheets expect", () => {
  const csv = toCsv({
    columns: ["title", "note", "n"],
    rows: [
      ["plain", 'says "hi", twice', 1],
      ["two\nlines", null, 2.5],
      [" padded ", { a: 1 }, true],
    ],
  });
  assert.equal(
    csv,
    'title,note,n\r\nplain,"says ""hi"", twice",1\r\n"two\nlines",,2.5\r\n" padded ","{""a"":1}",true\r\n',
  );
  assert.equal(toCsv({ columns: ["a"], rows: [] }), "a\r\n");
  assert.equal(toCsv(byRepo).split("\r\n").length, byRepo.rows.length + 2);
});

test("CSV does not hand a spreadsheet a formula that came from a trace title", () => {
  const csv = toCsv({
    columns: ["title", "delta", "text_delta"],
    rows: [
      ['=HYPERLINK("http://evil.test","x")', -3, "-3"],
      ["@SUM(A1)", 4, "+4.5"],
      ["-rf /", 0, "-"],
    ],
  });
  const lines = csv.trimEnd().split("\r\n");
  assert.equal(lines[1], `"'=HYPERLINK(""http://evil.test"",""x"")",-3,-3`);
  assert.equal(lines[2], "'@SUM(A1),4,'+4.5");
  assert.equal(lines[3], "'-rf /,0,'-");
});

test("numeric columns are found, also when Postgres sends the numbers as text", () => {
  assert.deepEqual(numericColumns(byRepo), [1, 2, 3, 4]);
  assert.deepEqual(numericColumns({ columns: ["a", "b", "c"], rows: [["1.50", "x", null], ["2", "3", null]] }), [0]);
  assert.equal(asNumber("1e3"), 1000);
  assert.equal(asNumber("$41.20"), null);
  assert.equal(asNumber(""), null);
  assert.equal(asNumber(Number.NaN), null);
});

test("the chart takes its labels from the text column and its bars from the column the query orders by", () => {
  const sql = "SELECT repo_slug, COUNT(*) AS traces FROM v_traces GROUP BY repo_slug ORDER BY cached_tokens DESC LIMIT 10";
  const chart = extractChart(byRepo, { sql })!;
  assert.equal(chart.valueColumn, "cached_tokens");
  assert.deepEqual(chart.labelColumns, ["repo_slug"]);
  assert.deepEqual(chart.choices, ["traces", "cache_pct", "spend_usd", "cached_tokens"]);
  assert.deepEqual(chart.bars.map((b) => b.label), [
    "github.com/acme/tapekeep",
    "github.com/acme/search-core",
    "prod · billing-agent",
    "NULL",
  ]);
  assert.equal(chart.bars[0]!.pct, 100);
  assert.equal(Math.round(chart.bars[1]!.pct), 62);
  assert.equal(chart.bars[3]!.pct, 0);
  assert.equal(chart.bars[0]!.text, "2,489,000");
});

test("the chart follows the column somebody picks, and falls back to the first numeric one", () => {
  assert.equal(extractChart(byRepo)!.valueColumn, "traces");
  assert.equal(extractChart(byRepo, { valueColumn: "spend_usd" })!.valueColumn, "spend_usd");
  assert.equal(extractChart(byRepo, { valueColumn: "not_there", sql: "select 1 order by t.traces" })!.valueColumn, "traces");
  assert.equal(extractChart(byRepo, { sql: "SELECT * FROM v_traces ORDER BY created_at DESC" })!.valueColumn, "traces");
});

test("two text columns make one label, and a result of numbers only uses its first column as the name", () => {
  const signals = extractChart({
    columns: ["signal", "source", "hits", "avg_trace_cost"],
    rows: [["retry-loop", "claude-code", 4, 0.71], ["cache-thrash", "cursor", 3, 1.95]],
  })!;
  assert.deepEqual(signals.bars.map((b) => b.label), ["retry-loop (claude-code)", "cache-thrash (cursor)"]);
  assert.equal(signals.valueColumn, "hits");

  const numbers = extractChart({ columns: ["day", "hits"], rows: [[1, 10], [2, 30]] })!;
  assert.deepEqual(numbers.labelColumns, ["day"]);
  assert.deepEqual(numbers.bars.map((b) => [b.label, b.value]), [["1", 10], ["2", 30]]);

  const single = extractChart({ columns: ["total"], rows: [[42]] })!;
  assert.deepEqual(single.bars.map((b) => b.label), ["row 1"]);
});

test("there is no chart without rows or without a numeric column, and never more than a screenful of bars", () => {
  assert.equal(extractChart({ columns: ["a"], rows: [] }), null);
  assert.equal(extractChart({ columns: ["title", "model"], rows: [["x", "y"]] }), null);
  const many = extractChart({
    columns: ["name", "n"],
    rows: Array.from({ length: 40 }, (_, i) => [`r${i}`, i]),
  })!;
  assert.equal(many.bars.length, MAX_CHART_BARS);
  assert.equal(many.shownOf, 40);
});

test("rows sort by number where both are numbers, keep ties in order and leave empty cells last", () => {
  const rows = [["b", 10], ["a", 9], ["c", null], ["d", "100"], ["e", 9]];
  assert.deepEqual(sortRows(rows, 1, "asc").map((r) => r[0]), ["a", "e", "b", "d", "c"]);
  assert.deepEqual(sortRows(rows, 1, "desc").map((r) => r[0]), ["d", "b", "a", "e", "c"]);
  assert.deepEqual(sortRows(rows, 0, "desc").map((r) => r[0]), ["e", "d", "c", "b", "a"]);
  assert.deepEqual(sortRows([["run10"], ["run9"]], 0, "asc").map((r) => r[0]), ["run9", "run10"]);
  assert.deepEqual(rows.map((r) => r[0]), ["b", "a", "c", "d", "e"]);
});

test("cells are shown the way they read best", () => {
  assert.equal(formatCell(null), "NULL");
  assert.equal(formatCell(1742), "1,742");
  assert.equal(formatCell(86.4321), "86.432");
  assert.equal(formatCell(11800.5), "11,800.5");
  assert.equal(formatCell(0.000123), "0.000123");
  assert.equal(formatCell(false), "false");
  assert.equal(formatCell({ a: [1] }), '{"a":[1]}');
});

test("the order-by column is the one of the outer query", () => {
  assert.equal(orderByColumn("select * from (select 1 order by inner_col) order by t.hits desc"), "hits");
  assert.equal(orderByColumn("select 1"), null);
});

test("the MCP and command-line snippets carry the whole query on one line", () => {
  const sql = "SELECT name,\n       'it''s' AS note\nFROM v_signals;\n";
  assert.equal(mcpSnippet(sql, 200), `query_sql({"sql":"SELECT name, 'it''s' AS note FROM v_signals","limit":200})`);
  assert.equal(cliSnippet(sql, 50), `tapekeep sql 'SELECT name, '\\''it'\\'''\\''s'\\'' AS note FROM v_signals' --limit 50`);
});

test("only one SELECT or WITH statement is sent to the server", () => {
  assert.equal(readOnlyProblem("SELECT 1"), null);
  assert.equal(readOnlyProblem("  with t as (select 1) select * from t;  "), null);
  assert.equal(readOnlyProblem("-- note\nSELECT ';' AS semi /* ; */"), null);
  assert.match(readOnlyProblem("")!, /SELECT query first/);
  assert.match(readOnlyProblem("DELETE FROM v_traces")!, /read-only/);
  assert.match(readOnlyProblem("SELECT 1; SELECT 2")!, /one statement/);
  assert.match(readOnlyProblem("selection")!, /read-only/);
});

test("the three presets read only the documented views and use dates both databases understand", () => {
  const presets = sqlPresets(new Date("2026-12-31T12:00:00Z"));
  assert.deepEqual(presets.map((p) => p.title), [
    "Cost & Cache Savings by Repo",
    "Top Behavioral Signals by Source",
    "Eval Pass Rate Progression",
  ]);
  const views = ["v_traces", "v_spans", "v_scores", "v_signals", "v_signal_hits", "v_datasets", "v_eval_runs"];
  for (const p of presets) {
    assert.equal(readOnlyProblem(p.sql), null);
    for (const [, table] of p.sql.matchAll(/(?:FROM|JOIN)\s+(\w+)/g)) assert.ok(views.includes(table!), table);
    assert.doesNotMatch(p.sql, /datetime\(|now\(\)|interval|;/i);
  }
  assert.match(presets[0]!.sql, /started_at >= '2026-12-01'/);
  assert.match(presets[1]!.sql, /created_at >= '2026-12-24'/);
});

test("SQL cost provenance follows the matching row and stays out of chart axes", () => {
  const chart = extractChart({
    columns: ["cost_usd", "cost_estimated"],
    rows: [[null, 0], [0.42, 1], ["0.03", 0]],
  })!;
  assert.deepEqual(chart.choices, ["cost_usd"]);
  assert.deepEqual(chart.bars.map((bar) => bar.cost), [
    { cost_usd: 0.42, cost_estimated: true },
    { cost_usd: 0.03, cost_estimated: false },
  ]);
  assert.equal(sqlCost("cost_usd", "0.03", true)?.cost_estimated, true);
  assert.equal(sqlCost("cost_usd", "0.03", undefined), null);
  assert.equal(sqlCost("traces", 42, true), null);
});

test("even identical SQL reruns and failures have distinct visible feedback", () => {
  const editor = { sql: "SELECT 1", limit: 50 };
  for (const state of ["done", "failed"] as const) {
    const first = queryFeedback(1, state, editor, editor);
    const second = queryFeedback(2, state, editor, editor);
    assert.notEqual(first.label, second.label);
    assert.equal(second.previous, state === "failed");
  }
  assert.equal(queryFeedback(3, "busy", editor, editor).previous, true);
  assert.equal(queryFeedback(3, "failed", editor, null).previous, false);
  assert.equal(queryFeedback(3, "done", editor, { ...editor, limit: 200 }).previous, true);
  assert.equal(queryFeedback(3, "done", editor, { ...editor, sql: "SELECT 2" }).previous, true);
});
