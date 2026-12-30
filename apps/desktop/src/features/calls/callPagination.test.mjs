import assert from "node:assert/strict";
import test from "node:test";
import { callAgentFilterCounts, callPageQuery, callSummaryQuery, EMPTY_CALL_FILTERS, readCallPage } from "./callPagination.ts";

test("filters apply before requesting a page and older pages retain the first page's cutoff", () => {
  const to = "2026-11-02T18:03";
  const cutoff = new Date(to).getTime() - 1;
  const query = callPageQuery({
    range: "custom",
    from: "2026-11-02T00:00",
    to,
    status: "failed",
    model: " my-model ",
    conversation_id: " conv-1 ",
    agent: "root",
    error_kind: "rate_limit",
    q: " abc ",
  }, 11, cutoff);
  assert.deepEqual(query, {
    from_ms: new Date("2026-11-02T00:00").getTime(),
    to_ms: cutoff,
    limit: 51,
    offset: 500,
    status: "failed",
    model: "my-model",
    conversation_id: "conv-1",
    agent: "root",
    error_kind: "rate_limit",
    q: "abc",
  });
});

test("preset time ranges compute today, 7d, 30d and all bounds for summary queries", () => {
  const cutoff = new Date("2026-12-10T10:30:00").getTime();
  const startOfDay = new Date("2026-12-10T00:00:00").getTime();

  const today = callSummaryQuery({ ...EMPTY_CALL_FILTERS, range: "today" }, cutoff);
  assert.equal(today.from_ms, startOfDay);
  assert.equal(today.to_ms, cutoff);

  const week = callSummaryQuery({ ...EMPTY_CALL_FILTERS, range: "7d" }, cutoff);
  assert.equal(week.from_ms, cutoff - 7 * 86_400_000);

  const all = callSummaryQuery({ ...EMPTY_CALL_FILTERS, range: "all" }, cutoff);
  assert.equal(all.from_ms, undefined);
});

test("the extra row indicates another page and never enters the displayed records", () => {
  const calls = Array.from({ length: 51 }, (_, call_id) => ({ call_id }));
  assert.deepEqual(readCallPage(calls), { calls: calls.slice(0, 50), hasMore: true });
  assert.deepEqual(readCallPage(calls.slice(0, 50)), { calls: calls.slice(0, 50), hasMore: false });
});

test("agent filter counts collapse every named subagent and every unknown row", () => {
  assert.deepEqual(callAgentFilterCounts([
    { value: "root", run_kind: "root", subagent_kind: null, calls: 3 },
    { value: "subagent:reviewer", run_kind: "subagent", subagent_kind: "reviewer", calls: 2 },
    { value: "subagent:generalPurpose", run_kind: "subagent", subagent_kind: "generalPurpose", calls: 1 },
    { value: "unknown", run_kind: null, subagent_kind: null, calls: 4 },
  ]), { root: 3, subagent: 3, unknown: 4 });
  assert.deepEqual(callAgentFilterCounts([]), { root: 0, subagent: 0, unknown: 0 });
});
