import assert from "node:assert/strict";
import test from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { runnerImport } from "vite";
import type { DeveloperStatus } from "../src/api.ts";

// Node strips types in the pure helpers. Use the console's own Vite for JSX and browser imports.
async function load<T>(file: string) {
  const { module } = await runnerImport<T>(`${import.meta.dirname}/../src/${file}`, {
    configFile: false,
    esbuild: { jsx: "automatic" },
  });
  return module;
}
const { ColHelp } = await load<typeof import("../src/ColHelp.tsx")>("ColHelp.tsx");
const { Cost } = await load<typeof import("../src/Cost.tsx")>("Cost.tsx");
const { describeCollector } = await load<typeof import("../src/collectors.ts")>("collectors.ts");
const api = await load<typeof import("../src/api.ts")>("api.ts");

test("column help ties each focusable label to its own escaped tooltip without inline styles", () => {
  const html = renderToStaticMarkup(createElement("div", null,
    createElement(ColHelp, { label: "Duration", tip: "Wall-clock time" }),
    createElement(ColHelp, { label: "<query>", tip: "Sort results" }),
  ));
  const ids = [...html.matchAll(/<button [^>]*aria-describedby="([^"]+)"/g)].map((match) => match[1]);
  assert.equal(ids.length, 2);
  assert.notEqual(ids[0], ids[1]);
  for (const id of ids) assert.ok(html.includes(`id="${id}" class="col-tip" role="tooltip"`));
  assert.match(html, /&lt;query&gt;/);
  assert.doesNotMatch(html, /style=|<script/);
});

test("recording and upload ages use the server clock, even when the browser clock differs", () => {
  const now = "2026-12-31T19:15:00Z";
  const dev: DeveloperStatus = {
    actor_handle: "dub", state: "recording", is_self: true, active_collectors: 1,
    last_seen_at: "2026-12-31T19:14:42Z", last_upload_at: "2026-12-31T19:12:05Z",
  };
  const info = describeCollector(dev, now);
  assert.equal(info.label, "Recording");
  assert.equal(info.facet, "@dub · Recording · last upload 2m ago");
  assert.match(info.title, /last seen 18s ago · last upload 2m ago/);
  for (const state of ["offline", "stopped"] as const) {
    const idle = describeCollector({ ...dev, state, last_upload_at: "2026-12-30T19:15:00Z" }, now);
    assert.equal(idle.label, "Not uploading · 1d ago");
    assert.match(idle.title, /tapekeep up .*tapekeep watch/);
    assert.match(idle.facet, /Not uploading · last upload 1d ago/);
  }
  const fresh = describeCollector({ ...dev, state: "never", last_seen_at: null, last_upload_at: null }, now);
  assert.equal(fresh.label, "Not uploading yet");
  assert.match(fresh.title, /@dub.*tapekeep setup/);
  assert.match(describeCollector({ ...dev, last_upload_at: null }, now).title, /no uploads yet/);
});

test("trace and span costs identify estimates without changing reported or missing values", () => {
  const cost = (record: { cost_usd?: number | null; cost_estimated?: boolean }, detail = false) =>
    renderToStaticMarkup(createElement(Cost, { record, detail }));
  const estimated = { cost_usd: 0.42, cost_estimated: true };
  assert.match(cost(estimated), /API list prices \(2026-12-22\).*~\$0\.42<\/span>$/);
  assert.match(cost(estimated, true), /~\$0\.42 .*est\./);
  assert.match(cost({ cost_usd: 0.42 }, true), /Reported by OTLP \/ SDK telemetry\.">\$0\.42<\/span>$/);
  assert.equal(cost({ cost_usd: 0, cost_estimated: false }), cost({ cost_usd: 0 }));
  assert.equal(cost({ cost_usd: null, cost_estimated: true }), "-");
});

test("collector reads and backfill use the same-origin console protocol and JSON defaults", async (t) => {
  const result = { sessions_scanned: 42, rules_evaluated: 4, hits_added: 2, costs_estimated: 13, prices_as_of: "2026-12-22" };
  const requests: Request[] = [];
  t.mock.method(globalThis, "fetch", async (path: string, init: RequestInit) => {
    requests.push(new Request(new URL(path, "https://example.test"), init));
    return Response.json(path.endsWith("status") ? { developers: [] } : result);
  });
  await api.fetchCollectorStatus();
  assert.deepEqual(await api.backfillSignals(), result);
  const [status, post] = requests;
  assert.ok(status && post);
  assert.equal(status.method, "GET");
  assert.equal(new URL(status.url).pathname, "/v1/collectors/status");
  assert.equal(post.method, "POST");
  assert.equal(new URL(post.url).pathname, "/v1/signals/backfill");
  assert.equal(post.credentials, "same-origin");
  assert.equal(post.headers.get("X-Tapekeep-Protocol"), "1");
  assert.equal(post.headers.get("Content-Type"), "application/json");
  assert.deepEqual(await post.json(), {});
});

const { ErrorAlert, UnsupportedNotice, errorText } = await load<typeof import("../src/shared.tsx")>("shared.tsx");

test("alerts show a distinct API hint as secondary text, escaped and only once", () => {
  const render = (hint: string) => {
    const err = new api.ApiClientError(400, "E_INVALID_INPUT", "Invalid query", hint);
    return renderToStaticMarkup(createElement(ErrorAlert, { error: errorText(err, "Failed") }));
  };
  const html = render("  Try <v_traces> or v_spans.  ");
  assert.match(html, /role="alert"/);
  assert.match(html, /Invalid query.*error-hint">Try &lt;v_traces&gt; or v_spans\./);
  assert.equal(render(" Invalid query "), render(""));
  assert.doesNotMatch(render(""), /error-hint/);
});

test("alerts omit diagnostic dumps and keep useful messages without stack frames", () => {
  const err = new api.ApiClientError(500, "E_INTERNAL", "Query failed\n    at query (app.js:1)", '{"debug":true}');
  assert.equal(errorText(err, "Failed"), "Query failed");
  assert.equal(errorText(new Error('{"error":"raw"}'), "Failed"), "Failed");
  assert.equal(errorText(new SyntaxError("unexpected JSON"), "Failed"), "Failed");
});

test("exports use the console protocol and save the server filename and bytes", async (t) => {
  t.mock.method(globalThis, "fetch", async (path: string, init: RequestInit) => {
    assert.equal(path, "/v1/export?format=raw-bundle");
    assert.equal(init.credentials, "same-origin");
    assert.equal(new Headers(init.headers).get("X-Tapekeep-Protocol"), "1");
    return new Response(new Uint8Array([0, 128, 255]), {
      headers: { "Content-Disposition": 'attachment; filename="trace archive.tar.zst"' },
    });
  });
  const { filename, blob } = await api.fetchExport("/v1/export?format=raw-bundle");
  assert.equal(filename, "trace archive.tar.zst");
  assert.deepEqual(new Uint8Array(await blob.arrayBuffer()), new Uint8Array([0, 128, 255]));
});

test("exports fall back to format-specific names when the server gives no usable filename", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("data", {
    headers: { "Content-Disposition": 'attachment; filename="../file"' },
  }));
  const file = await api.fetchExport("/v1/export?format=eval-cases&session=one");
  assert.equal(file.filename, "tapekeep-eval-cases.jsonl");
});

test("failed exports preserve the same API error and hint as JSON calls", async (t) => {
  const error = { code: "E_INTERNAL", message: "Could not export.", hint: "Narrow the query." };
  t.mock.method(globalThis, "fetch", async () => Response.json({ error }, { status: 500 }));
  await assert.rejects(api.fetchExport("/v1/export?format=jsonl"), { status: 500, ...error });
});

test("unsupported notices describe the endpoint without guessing the status code", () => {
  const html = renderToStaticMarkup(createElement(UnsupportedNotice, { feature: "SQL", endpoint: "/v1/sql" }));
  assert.match(html, /does not support.*\/v1\/sql/);
  assert.doesNotMatch(html, /404|405|501/);
});

test("score load errors replace the empty state for both traces and spans", async () => {
  const { ScorePanel } = await load<typeof import("../src/SpanPanels.tsx")>("SpanPanels.tsx");
  for (const eventUid of [null, "event1"]) {
    const panel = (loadError: string | null) => renderToStaticMarkup(createElement(ScorePanel, {
      sessionUid: "trace1", eventUid, scores: [], unsupported: false,
      loadError, onCreated: () => {}, onDeleted: () => {},
    }));
    assert.match(panel(null), /No scores on this/);
    assert.match(panel("Could not load scores."), /Could not load scores/);
    assert.doesNotMatch(panel("Could not load scores."), /No scores on this/);
  }
});

test("review and preview use the console protocol, distinct routes and exact overrides", async (t) => {
  const calls: Request[] = [];
  t.mock.method(globalThis, "fetch", async (path: string, init: RequestInit) => {
    calls.push(new Request(new URL(path, "https://example.test"), init));
    return Response.json({ proposals: [], signal: { name: "edited" }, matches: [] });
  });
  const rule = { kind: "trace_metric", metric: "duration_ms", op: "gt", value: 100 };
  await api.previewSignal(rule);
  await api.pendingProposals(new AbortController().signal);
  const edits = { name: "edited", rule_json: rule, enabled: true };
  const approved = await api.approveProposal("p/1", edits);
  assert.equal(approved.name, "edited");
  await api.dismissProposal("p2", " covered ");
  assert.deepEqual(calls.map(c => [c.method, c.url.split("/v1/")[1]]), [
    ["POST", "signals/preview"], ["GET", "signals/proposals?status=pending"],
    ["POST", "signals/proposals/p%2F1/approve"], ["POST", "signals/proposals/p2/dismiss"],
  ]);
  for (const c of calls) {
    assert.equal(c.headers.get("X-Tapekeep-Protocol"), "1");
    assert.equal(c.credentials, "same-origin");
  }
  assert.deepEqual(await calls[0]!.json(), { mode: "deterministic", rule_json: rule, limit: 200 });
  assert.deepEqual(await calls[2]!.json(), edits);
  assert.deepEqual(await calls[3]!.json(), { review_note: "covered" });
});

test("legacy signal routes are optional but authorization and input errors stay visible", async t => {
  let status = 404;
  t.mock.method(globalThis, "fetch", async () => Response.json({}, { status }));
  for (status of [404, 405, 501, 403, 400]) {
    const optional = [404, 405, 501].includes(status);
    await assert.rejects(api.previewSignal({}), err => api.isUnsupported(err) === optional);
    await assert.rejects(api.pendingProposals(new AbortController().signal), err => api.isUnsupported(err) === optional);
  }
});
