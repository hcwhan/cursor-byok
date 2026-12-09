import assert from "node:assert/strict";
import test from "node:test";
import { callPageQuery, readCallPage } from "./callPagination.ts";

test("filters apply before requesting a page and older pages retain the first page's cutoff", () => {
  const to = "2026-11-02T18:03";
  const cutoff = new Date(to).getTime() - 1;
  const query = callPageQuery({
    from: "2026-11-02T00:00", to, status: "failed", model: " my-model ", error_kind: "rate_limit", q: " abc ",
  }, 11, cutoff);
  assert.deepEqual(query, {
    from_ms: new Date("2026-11-02T00:00").getTime(), to_ms: cutoff, limit: 51, offset: 500,
    status: "failed", model: "my-model", error_kind: "rate_limit", q: "abc",
  });
});

test("the extra row indicates another page and never enters the displayed records", () => {
  const calls = Array.from({ length: 51 }, (_, call_id) => ({ call_id }));
  assert.deepEqual(readCallPage(calls), { calls: calls.slice(0, 50), hasMore: true });
  assert.deepEqual(readCallPage(calls.slice(0, 50)), { calls: calls.slice(0, 50), hasMore: false });
});
