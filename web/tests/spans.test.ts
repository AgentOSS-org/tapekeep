import test from "node:test";
import assert from "node:assert/strict";
import { buildWaterfallSpans, foldSpans, isEmptyRecord, spanKindOf } from "../src/spans.ts";

const T0 = Date.parse("2026-12-30T10:00:00Z");

function ev(uid: string, over: Record<string, unknown> = {}) {
  const at = typeof over.at === "number" ? over.at : 0;
  return {
    event_uid: uid,
    session_uid: "ses_1",
    seq_num: 0,
    parent_event_uid: null,
    event_kind: "assistant_msg",
    role: "assistant",
    model: null,
    occurred_at: new Date(T0 + at).toISOString(),
    text_body: `text of ${uid}`,
    redaction_count: 0,
    raw_verbatim_json: null,
    tool_name: null,
    tool_status: null,
    error_summary: null,
    ...over,
  };
}

const shape = (events: ReturnType<typeof ev>[]) =>
  buildWaterfallSpans(events).spans.map((s) => `${"  ".repeat(s.depth)}${s.event.event_uid}:${s.kindLabel}`);

test("spans nest under their parent and come out parent first", () => {
  const events = [
    ev("root", { span_kind: "trace", duration_ms: 18420, at: 0 }),
    ev("llm1", { parent_event_uid: "root", span_kind: "llm", duration_ms: 3100, ttft_ms: 580, at: 120, model: "claude-opus-5-6" }),
    ev("tool1", { parent_event_uid: "root", span_kind: "tool", tool_name: "bash", tool_status: "ok", duration_ms: 4200, at: 3320 }),
    ev("agent", { parent_event_uid: "root", span_kind: "agent", duration_ms: 3400, at: 11050 }),
    ev("llm2", { parent_event_uid: "agent", span_kind: "llm", duration_ms: 2420, ttft_ms: 490, at: 11600 }),
    ev("err", { parent_event_uid: "root", span_kind: "tool", tool_name: "bash", tool_status: "error", error_summary: "exit 101", duration_ms: 3100, at: 7700 }),
  ];
  assert.deepEqual(shape(events), [
    "root:TRACE",
    "  llm1:LLM",
    "  tool1:TOOL bash",
    "  err:ERR bash",
    "  agent:AGENT",
    "    llm2:LLM",
  ]);
  const { spans, totalMs, nested } = buildWaterfallSpans(events);
  assert.equal(nested, true);
  assert.equal(totalMs, 18420);
  assert.deepEqual(spans.map((s) => s.hasChildren), [true, false, false, false, true, false]);
  assert.deepEqual(spans.map((s) => s.index), [0, 1, 2, 3, 4, 5]);
  assert.equal(spans[1]!.summary, "claude-opus-5-6 · text of llm1");
  assert.deepEqual(spans.map((s) => s.barTone), ["trace", "llm", "ok", "err", "agent", "llm"]);
});

test("the first-token tick sits inside its bar, at the share of the span it took", () => {
  const { spans } = buildWaterfallSpans([
    ev("root", { span_kind: "trace", duration_ms: 10000 }),
    ev("llm", { parent_event_uid: "root", span_kind: "llm", duration_ms: 4000, ttft_ms: 1000, at: 2000 }),
    ev("late", { parent_event_uid: "root", span_kind: "llm", duration_ms: 1000, ttft_ms: 5000, at: 7000 }),
    ev("tool", { parent_event_uid: "root", span_kind: "tool", duration_ms: 500, at: 9000 }),
  ]);
  const [root, llm, late, tool] = spans;
  assert.equal(root!.ttftUnit, null);
  assert.equal(llm!.startUnit, 200);
  assert.equal(llm!.widthUnit, 400);
  assert.equal(llm!.ttftUnit, 300);
  assert.ok(late!.ttftUnit! < late!.startUnit + late!.widthUnit);
  assert.equal(tool!.ttftUnit, null);
});

test("a chat that names the entry before it as parent stays a flat list", () => {
  const chain = Array.from({ length: 6 }, (_, i) =>
    ev(`e${i}`, { parent_event_uid: i === 0 ? null : `e${i - 1}`, at: i * 1000, seq_num: i }),
  );
  const { spans, nested } = buildWaterfallSpans(chain);
  assert.equal(nested, false);
  assert.deepEqual(spans.map((s) => s.depth), [0, 0, 0, 0, 0, 0]);
  assert.deepEqual(spans.map((s) => s.event.event_uid), ["e0", "e1", "e2", "e3", "e4", "e5"]);
});

test("a chat chain inside an agent span becomes that agent's children, not a staircase", () => {
  assert.deepEqual(
    shape([
      ev("agent", { span_kind: "agent" }),
      ev("a", { parent_event_uid: "agent", at: 100 }),
      ev("b", { parent_event_uid: "a", at: 200 }),
      ev("c", { parent_event_uid: "b", at: 300 }),
    ]),
    ["agent:AGENT", "  a:ASST", "  b:ASST", "  c:ASST"],
  );
});

test("an llm span holds only the spans that start while it runs", () => {
  assert.deepEqual(
    shape([
      ev("llm", { span_kind: "llm", duration_ms: 1000 }),
      ev("inside", { parent_event_uid: "llm", span_kind: "tool", duration_ms: 100, at: 500 }),
      ev("after", { parent_event_uid: "llm", span_kind: "tool", duration_ms: 100, at: 1500 }),
    ]),
    ["llm:LLM", "  inside:TOOL", "after:TOOL"],
  );
});

test("a trace span without a length lasts as long as what runs inside it", () => {
  const { spans, totalMs } = buildWaterfallSpans([
    ev("root", { span_kind: "trace" }),
    ev("a", { parent_event_uid: "root", span_kind: "llm", duration_ms: 2000, at: 1000 }),
    ev("b", { parent_event_uid: "root", span_kind: "tool", duration_ms: 500, at: 6000 }),
  ]);
  assert.equal(spans[0]!.durationMs, 6500);
  assert.equal(totalMs, 6500);
});

test("children are ordered by start time, whatever order the server sent them in", () => {
  assert.deepEqual(
    shape([
      ev("late", { parent_event_uid: "root", span_kind: "tool", at: 900, duration_ms: 10 }),
      ev("root", { span_kind: "trace", duration_ms: 1000 }),
      ev("early", { parent_event_uid: "root", span_kind: "tool", at: 100, duration_ms: 10 }),
    ]),
    ["root:TRACE", "  early:TOOL", "  late:TOOL"],
  );
});

test("parents that are missing, or that name each other, do not lose or loop any span", () => {
  const { spans } = buildWaterfallSpans([
    ev("orphan", { parent_event_uid: "gone", span_kind: "tool" }),
    ev("x", { parent_event_uid: "y", span_kind: "agent", at: 10 }),
    ev("y", { parent_event_uid: "x", span_kind: "agent", at: 20 }),
    ev("self", { parent_event_uid: "self", span_kind: "agent", at: 30 }),
  ]);
  assert.deepEqual(spans.map((s) => s.event.event_uid).sort(), ["orphan", "self", "x", "y"]);
  assert.equal(spans.find((s) => s.event.event_uid === "orphan")!.depth, 0);
  assert.ok(spans.every((s) => s.depth <= 1));
});

test("a chain of 50,000 entries is built without running out of stack", () => {
  const n = 50000;
  const chain = Array.from({ length: n }, (_, i) =>
    ev(`e${i}`, { parent_event_uid: i === 0 ? null : `e${i - 1}`, at: i, seq_num: i }),
  );
  const { spans } = buildWaterfallSpans(chain.reverse());
  assert.equal(spans.length, n);
  assert.ok(spans.every((s) => s.depth === 0));
});

test("folding a span hides everything inside it and counts what it hid", () => {
  const { spans } = buildWaterfallSpans([
    ev("root", { span_kind: "trace", duration_ms: 1000 }),
    ev("agent", { parent_event_uid: "root", span_kind: "agent", at: 100, duration_ms: 500 }),
    ev("llm", { parent_event_uid: "agent", span_kind: "llm", at: 150, duration_ms: 100 }),
    ev("tool", { parent_event_uid: "agent", span_kind: "tool", at: 300, duration_ms: 100 }),
    ev("last", { parent_event_uid: "root", span_kind: "tool", at: 700, duration_ms: 100 }),
  ]);
  const one = foldSpans(spans, new Set(["agent"]));
  assert.deepEqual(one.rows.map((s) => s.event.event_uid), ["root", "agent", "last"]);
  assert.equal(one.hidden.get("agent"), 2);
  const all = foldSpans(spans, new Set(["root", "agent"]));
  assert.deepEqual(all.rows.map((s) => s.event.event_uid), ["root"]);
  assert.equal(all.hidden.get("root"), 4);
  assert.equal(foldSpans(spans, new Set(["llm"])).rows.length, 5);
  assert.equal(foldSpans(spans, new Set()).rows, spans);
});

test("span kinds come from the field, also when it carries the OpenTelemetry operation name", () => {
  assert.equal(spanKindOf(ev("a", { span_kind: "LLM" })), "llm");
  assert.equal(spanKindOf(ev("a", { span_kind: "execute_tool" })), "tool");
  assert.equal(spanKindOf(ev("a", { span_kind: "invoke_agent" })), "agent");
  assert.equal(spanKindOf(ev("a", { span_kind: "something-new" })), null);
  assert.equal(spanKindOf(ev("a")), null);
});

test("sessions from before span kinds keep the labels and the order they had", () => {
  const events = [
    ev("u", { event_kind: "user_msg", role: "user", seq_num: 1 }),
    ev("t", { event_kind: "tool_call", role: "assistant", tool_name: "bash", tool_status: "ok", at: 1000, seq_num: 2 }),
    ev("x", { event_kind: "tool_result", role: "tool", tool_name: "bash", tool_status: "error", error_summary: "boom", at: 2000, seq_num: 3 }),
    ev("m", { event_kind: "meta", role: null, text_body: "", at: 3000, seq_num: 4 }),
    ev("k", { event_kind: "thinking", at: 4000, seq_num: 5 }),
  ];
  assert.deepEqual(shape(events), ["u:USER", "t:TOOL bash", "x:ERR bash", "m:META", "k:THINK"]);
  assert.equal(isEmptyRecord(events[3]!), true);
  assert.equal(isEmptyRecord(ev("s", { event_kind: "meta", text_body: "", span_kind: "trace" })), false);
  const { spans } = buildWaterfallSpans(events);
  assert.deepEqual(spans.map((s) => s.offsetMs), [0, 1000, 2000, 3000, 4000]);
  assert.deepEqual(spans.map((s) => s.durationMs), [1000, 1000, 1000, 1000, 400]);
});
