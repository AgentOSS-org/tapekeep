import test from "node:test";
import assert from "node:assert/strict";
import {
  formatDurationMs,
  formatPct,
  formatScore,
  formatUsd,
  prettyJson,
  scoreTone,
  shortUid,
} from "../src/format.ts";

test("a cost under a cent still shows what it was", () => {
  assert.equal(formatUsd(0.87), "$0.87");
  assert.equal(formatUsd(12.482), "$12.48");
  assert.equal(formatUsd(0.004), "$0.004");
  assert.equal(formatUsd(0.0004), "$0.0004");
  assert.equal(formatUsd(0), "$0.00");
  assert.equal(formatUsd(-0.05), "-$0.05");
  assert.equal(formatUsd(null), "-");
  assert.equal(formatUsd(undefined), "-");
  assert.equal(formatUsd(Number.NaN), "-");
});

test("durations read in the unit somebody would say them in", () => {
  assert.equal(formatDurationMs(0), "0s");
  assert.equal(formatDurationMs(0.2), "1ms");
  assert.equal(formatDurationMs(640), "640ms");
  assert.equal(formatDurationMs(6400), "6.4s");
  assert.equal(formatDurationMs(11_800), "12s");
  assert.equal(formatDurationMs(148_000), "2m 28s");
});

test("a score is green from 0.85, amber from 0.70 and red below, and nothing without a score", () => {
  assert.deepEqual([1, 0.85, 0.84, 0.7, 0.69, 0].map(scoreTone), ["ok", "ok", "warn", "warn", "danger", "danger"]);
  assert.equal(scoreTone(null), "plain");
  assert.equal(formatScore(0.5), "0.50");
  assert.equal(formatScore(undefined), "-");
  assert.equal(formatPct(22 / 24), "91.7%");
  assert.equal(formatPct(null), "-");
});

test("ids are cut and stored values are shown as they are", () => {
  assert.equal(shortUid("ses_01JZ4WALRETRY"), "ses_01JZ4WALRE…");
  assert.equal(shortUid("ses_short"), "ses_short");
  assert.equal(prettyJson({ a: [1] }), '{\n  "a": [\n    1\n  ]\n}');
  assert.equal(prettyJson("already text"), "already text");
  assert.equal(prettyJson(null), "");
});
