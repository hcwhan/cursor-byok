import assert from "node:assert/strict";
import test from "node:test";
import { chunkBuckets, waterfall } from "../src/features/calls/flameData.ts";

test("the first wire event splits a measured interval without changing its total", () => {
  const phases = [{ name: "first_valid", start_ms: 200, end_ms: 400, duration_ms: 200 }];
  const split = waterfall(phases, 250);
  assert.deepEqual(split.map((p) => [p.name, p.start_ms, p.end_ms, p.duration_ms]), [["first_event", 200, 250, 50], [
    "first_valid",
    250,
    400,
    150,
  ]]);
  assert.deepEqual(waterfall(phases, null), phases);
  assert.deepEqual(waterfall(phases, 500), phases);
  assert.deepEqual(waterfall(split, 250), split);
});
test("every nonnegative chunk interval contributes once, including zero and boundary values", () => {
  assert.deepEqual(chunkBuckets([0, 10, 11, 50, 51, 100, 101, 500, 501].map((delta_ms) => ({ delta_ms }))), [2, 2, 2, 2, 1]);
});
