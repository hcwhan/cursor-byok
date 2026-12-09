import assert from "node:assert/strict";
import test from "node:test";
import { callTimelineHeading } from "./callTimelineTooltip.ts";

test("the context tooltip shows angle brackets and ampersands in model names as text", () => {
  const heading = callTimelineHeading(0, 'Model <A & "B">');
  assert.ok(heading.endsWith(" · Model &lt;A &amp; &quot;B&quot;&gt;"));
});
