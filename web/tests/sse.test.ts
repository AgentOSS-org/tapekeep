import test from "node:test";
import assert from "node:assert/strict";
import {
  STREAM_MAX_RETRY_MS,
  createSseParser,
  streamRetryDelayMs,
  streamUnsupported,
  toStreamEvent,
} from "../src/sse.ts";

const STREAM =
  ": connected\n\n" +
  'event: trace_ingested\ndata: {"session_uid":"ses_1","title":"Refactor auth","error_count":2}\n\n' +
  ": keep-alive\n\n" +
  'event: signal_hit\ndata: {"signal_name":"retry-loop","severity":"high","session_uid":"ses_1"}\n\n';

function feed(chunks: ReadonlyArray<string>) {
  const parser = createSseParser();
  return chunks.flatMap((chunk) => parser.push(chunk));
}

test("events come out whole no matter where the network cuts the stream", () => {
  const whole = feed([STREAM]);
  assert.deepEqual(whole.map((m) => m.event), ["trace_ingested", "signal_hit"]);
  assert.equal(JSON.parse(whole[0]!.data).title, "Refactor auth");
  for (let cut = 1; cut < STREAM.length; cut += 1) {
    assert.deepEqual(feed([STREAM.slice(0, cut), STREAM.slice(cut)]), whole, `cut at ${cut}`);
  }
  assert.deepEqual(feed(Array.from(STREAM)), whole);
});

test("lines that end in CRLF read the same, also when the cut falls between the two", () => {
  const crlf = STREAM.replaceAll("\n", "\r\n");
  const whole = feed([STREAM]);
  assert.deepEqual(feed([crlf]), whole);
  for (let cut = 1; cut < crlf.length; cut += 1) {
    assert.deepEqual(feed([crlf.slice(0, cut), crlf.slice(cut)]), whole, `cut at ${cut}`);
  }
});

test("an event without a name is a message, several data lines are one text, and nothing comes out before the blank line", () => {
  const parser = createSseParser();
  assert.deepEqual(parser.push("data: one\ndata:two\nid: 7\nretry: 100\n"), []);
  assert.deepEqual(parser.push("\n"), [{ event: "message", data: "one\ntwo" }]);
  assert.deepEqual(parser.push("event: only-a-name\n\n"), []);
  assert.deepEqual(parser.push("event: score_created\ndata\n\n"), [{ event: "score_created", data: "" }]);
});

test("the three live events are read, and anything else is left out without stopping the tail", () => {
  assert.deepEqual(toStreamEvent({ event: "trace_ingested", data: '{"session_uid":"ses_1","harness":"pi"}' }), {
    type: "trace_ingested",
    data: { session_uid: "ses_1", harness: "pi" },
  });
  assert.equal(
    toStreamEvent({ event: "signal_hit", data: '{"signal_name":"retry-loop","session_uid":"ses_1"}' })?.type,
    "signal_hit",
  );
  assert.equal(
    toStreamEvent({ event: "score_created", data: '{"session_uid":"ses_1","event_uid":null,"value_num":1}' })?.type,
    "score_created",
  );
  assert.equal(toStreamEvent({ event: "signal_hit", data: '{"session_uid":"ses_1"}' }), null);
  assert.equal(toStreamEvent({ event: "trace_ingested", data: '{"title":"no session"}' }), null);
  assert.equal(toStreamEvent({ event: "trace_ingested", data: "{not json" }), null);
  assert.equal(toStreamEvent({ event: "trace_ingested", data: '["ses_1"]' }), null);
  assert.equal(toStreamEvent({ event: "dataset_changed", data: '{"session_uid":"ses_1"}' }), null);
  assert.equal(toStreamEvent({ event: "message", data: "null" }), null);
});

test("an older server or a proxy that does not stream turns the live tail into polling", () => {
  assert.equal(streamUnsupported(404, "application/json"), true);
  assert.equal(streamUnsupported(405, null), true);
  assert.equal(streamUnsupported(501, null), true);
  assert.equal(streamUnsupported(200, "text/html; charset=utf-8"), true);
  assert.equal(streamUnsupported(200, null), true);
  assert.equal(streamUnsupported(200, "text/event-stream"), false);
  assert.equal(streamUnsupported(200, "Text/Event-Stream; charset=utf-8"), false);
  assert.equal(streamUnsupported(401, "application/json"), false);
  assert.equal(streamUnsupported(503, "text/html"), false);
});

test("reconnecting waits longer each time and never longer than the limit", () => {
  assert.deepEqual([1, 2, 3, 4, 5, 6, 7].map(streamRetryDelayMs), [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  assert.equal(streamRetryDelayMs(0), 1000);
  assert.equal(streamRetryDelayMs(10_000), STREAM_MAX_RETRY_MS);
});
