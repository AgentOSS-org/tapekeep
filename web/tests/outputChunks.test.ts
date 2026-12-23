import test from "node:test";
import assert from "node:assert/strict";
import { outputBlocks, jsonPieces } from "../src/outputChunks.ts";

for (const [name, text] of Object.entries({empty: "", crlf: "a\r\n\r\nb", blank: "\n".repeat(401), unicode: "😀é\n".repeat(30000), long: "x".repeat(3000000), redacted: "[REDACTED]\tα\n".repeat(500)})) {
  test(name + " preserves all text in both views", () => {
    assert.equal(outputBlocks(text).join(""), text);
    assert.equal(jsonPieces(text).join(""), text);
    assert.ok(jsonPieces(text).every(p => [...p].length <= 50000));
    assert.ok(jsonPieces(text).every(p => !/^[\uDC00-\uDFFF]|[\uD800-\uDBFF]$/.test(p)));
  });
}
test("blocks keep newline boundaries", () => {
  const blocks = outputBlocks("line\n".repeat(401));
  assert.deepEqual(blocks.map(b => b.split("\n").length - 1), [200,200,1]);
});
