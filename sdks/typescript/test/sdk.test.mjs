import { test, before, beforeEach, after } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { currentSpan, flush, init, observeOpenAI, score, trace } from "../dist/index.js";

let requests, url, status, reply;
const server = createServer(async (req, res) => {
  let data = "";
  for await (const chunk of req) data += chunk;
  requests.push({ path: req.url, headers: req.headers, body: JSON.parse(data) });
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(reply));
});
before(async () => {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  url = "http://127.0.0.1:" + server.address().port;
});
beforeEach(() => {
  requests = [];
  status = 200;
  reply = {};
  init({ url, token: "archive-token", service: "app", repo: "github.com/acme/repo",
    redact: text => text.replaceAll("Acme", "[company]") });
});
after(() => server.close());
const attributes = span => Object.fromEntries(span.attributes.map(a => [a.key, Object.values(a.value)[0]]));
async function spans() {
  assert.equal(await flush(), true);
  return requests.flatMap(({ path, headers, body }) => {
    assert.equal(path, "/v1/traces");
    assert.equal(headers.authorization, "Bearer archive-token");
    assert.equal(headers["x-tapekeep-protocol"], "1");
    return body.resourceSpans[0].scopeSpans[0].spans;
  });
}

test("sync and async spans propagate independently across overlapping promises", async () => {
  const job = () => trace("outer", async outer => {
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(currentSpan(), outer);
    const answer = trace("inner", span => {
      span.firstToken();
      const first = span.attributes["gen_ai.response.time_to_first_token"];
      span.firstToken();
      assert.equal(span.attributes["gen_ai.response.time_to_first_token"], first);
      span.usage({ inputTokens: 16, outputTokens: 3, costUsd: 0.007 });
      return 42;
    }, { kind: "llm", model: "gpt-4o" });
    assert.equal(answer, 42);
    assert.equal(currentSpan(), outer);
  });
  await Promise.all([job(), job()]);
  assert.equal(currentSpan(), undefined);
  const sent = await spans();
  assert.equal(requests.length, 1);
  const roots = new Map(sent.filter(s => !s.parentSpanId).map(s => [s.traceId, s.spanId]));
  assert.equal(roots.size, 2);
  assert.equal(sent.length, 4);
  for (const s of sent.filter(s => s.parentSpanId)) {
    assert.match(s.spanId, /^[0-9a-f]{16}$/);
    assert.match(s.traceId, /^[0-9a-f]{32}$/);
    assert.equal(s.parentSpanId, roots.get(s.traceId));
    assert.ok(BigInt(s.endTimeUnixNano) >= BigInt(s.startTimeUnixNano));
    const a = attributes(s);
    assert.equal(a["gen_ai.usage.cost_usd"], 0.007);
    assert.equal(a["gen_ai.operation.name"], "chat");
    assert.equal(a["gen_ai.usage.input_tokens"], "16");
    assert.ok(a["gen_ai.response.time_to_first_token"] >= 0);
  }
});

test("observation keeps client behavior and collects usage without prompts or output", async () => {
  const response = { model: "m", usage: { prompt_tokens: 10, completion_tokens: 7, prompt_tokens_details: { cached_tokens: 4 } }, text: "private result" };
  const original = { chat: { completions: { create: async () => response } },
    responses: { create: async () => ({ usage: { input_tokens: 8, output_tokens: 5 } }) } };
  const client = observeOpenAI(original);
  assert.equal(await client.chat.completions.create({ messages: ["sensitive prompt"] }), response);
  await client.responses.create({ model: "small" });
  const sent = await spans();
  assert.equal(attributes(sent[0])["gen_ai.usage.cache_read.input_tokens"], "4");
  assert.equal(attributes(sent[0])["gen_ai.request.model"], "m");
  assert.equal(attributes(sent[1])["gen_ai.usage.output_tokens"], "5");
  assert.equal(attributes(sent[1])["gen_ai.request.model"], "small");
  assert.doesNotMatch(JSON.stringify(sent), /sensitive prompt|private result/);
});

test("redacts secrets before sending spans and scores", async () => {
  trace("Acme", () => {}, { kind: "tool", attributes: { apiKey: "key-value", text: "authorization: Bearer raw-value",
    note: "archive-token sk-secretcode tk_adm_sensitive", nested: { password: "inner-value" } } });
  const encoded = JSON.stringify(await spans());
  assert.doesNotMatch(encoded, /Acme|key-value|raw-value|archive-token|sk-secretcode|tk_adm_sensitive|inner-value/);
  assert.match(encoded, /\[company\]/);
  assert.match(encoded, /\[REDACTED\]/);
  reply = { score_uid: "scr_x" };
  const result = await score({sessionUid: "ses_1", eventUid: "evt_1", name: "quality", value: 0.8,
    label: "good", comment: "Bearer sensitive"});
  assert.deepEqual(result, reply);
  assert.equal(requests[1].path, "/v1/scores");
  assert.deepEqual(requests[1].body, {session_uid: "ses_1", event_uid: "evt_1", name: "quality", value_num: 0.8,
    label: "good", comment: "[REDACTED]", source: "api"});
});

test("exceptions propagate and stay out of telemetry", async () => {
  const fail = () => { throw new Error("private exception"); };
  assert.throws(() => trace("sync", fail));
  await assert.rejects(trace("async", async () => fail()));
  const sent = await spans();
  assert.deepEqual(sent.map(s => s.status.code), [2, 2]);
  assert.doesNotMatch(JSON.stringify(sent), /private exception/);
});

test("rejects remote HTTP and keeps archive credentials off a separate OTLP endpoint", async () => {
  assert.throws(() => init({url: "http://example.com"}));
  assert.throws(() => init({url: "https://user:pass@example.com"}));
  init({url, token: "archive", otlpUrl: url + "/collector"});
  trace("hi", () => {});
  assert.equal(await flush(), true);
  assert.equal(requests[0].path, "/collector/v1/traces");
  assert.equal(requests[0].headers.authorization, undefined);
});

test("flush reports partial success, transport failures and redaction failures", async () => {
  reply = {partialSuccess:{rejectedSpans:"1"}};
  trace("first", () => {});
  assert.equal(await flush(), false);
  status = 503;
  trace("second", () => {});
  assert.equal(await flush(), false);
  init({url, redact: v => { if (v === "bad") throw new Error(); return v; }});
  trace("bad", () => {});
  assert.equal(await flush(), false);
  assert.equal(requests.length, 2);
  assert.equal(await flush(), true);
});

test("flush drains more than one batch", async () => {
  for (let i = 0; i < 80; ++i) trace("test", () => {});
  assert.equal((await spans()).length, 80);
  assert.equal(requests.length, 2);
});
