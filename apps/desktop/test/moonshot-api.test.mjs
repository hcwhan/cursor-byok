import assert from "node:assert/strict";
import test from "node:test";

globalThis.window = globalThis;
globalThis.location = new URL("http://localhost:14327/");
globalThis.t = (s) => s;
const { api } = await import("../src/shared/api.ts");
const { callTokens } = await import("../src/features/calls/callMetrics.ts");
const { tokenBarSegments, tokenParts, tokenTotal } = await import("../src/features/calls/tokenParts.ts");

test("opaque ids stay in one segment and requests keep the local origin and abort signal", async (t) => {
  const calls = [];
  t.mock.method(globalThis, "fetch", async (path, init) => {
    calls.push([path, init]);
    return Response.json({});
  });
  const signal = new AbortController().signal;
  await api.flame("a/b?#", signal);
  await api.updateModel("a/b?#", { display_name: "QA" });
  await api.deleteModel("a/b");
  assert.deepEqual(calls.map(([p, i]) => [p, i.method ?? "GET"]), [
    ["/__byok-api__/api/llm-calls/a%2Fb%3F%23/flame", "GET"],
    ["/__byok-api__/api/models/a%2Fb%3F%23", "PUT"],
    ["/__byok-api__/api/models/a%2Fb", "DELETE"],
  ]);
  assert.equal(calls[0][1].signal, signal);
  assert.equal(new Headers(calls[1][1].headers).get("content-type"), "application/json");
  assert.deepEqual(JSON.parse(calls[1][1].body), { display_name: "QA" });
});

test("token metrics preserve unknown totals while showing reported zero", () => {
  const partialAnthropic = {
    request_type: "anthropic",
    input_tokens: 1_000,
    cache_read_tokens: 100,
    cache_write_tokens: null,
    output_tokens: 50,
    usage: null,
  };
  assert.deepEqual(callTokens(partialAnthropic), { read: 100, write: 0, input: null, totalInput: null, output: 50 });
  assert.deepEqual(tokenParts(partialAnthropic), [
    { part: "read", value: null },
    { part: "input", value: null },
    { part: "write", value: null },
    { part: "output", value: 50 },
  ]);
  assert.equal(tokenTotal(partialAnthropic), null);
  assert.deepEqual(tokenBarSegments(partialAnthropic), []);
  assert.equal(tokenTotal({ request_type: "cursor-run-sse", input_tokens: null, cache_read_tokens: null, cache_write_tokens: null, output_tokens: null, usage: null }), null);
  const measuredZero = {
    request_type: "openai-chat",
    input_tokens: 0,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    output_tokens: 0,
    usage: null,
  };
  assert.deepEqual(tokenParts(measuredZero).map(({ value }) => value), [0, 0, 0, 0]);
  assert.equal(tokenTotal(measuredZero), 0);
  const partialOpenAiCache = {
    request_type: "openai-chat",
    input_tokens: 1_000,
    cache_read_tokens: null,
    cache_write_tokens: null,
    output_tokens: 100,
    usage: null,
  };
  assert.equal(callTokens(partialOpenAiCache).totalInput, 1_000);
  assert.deepEqual(tokenParts(partialOpenAiCache).map(({ value }) => value), [null, null, null, 100]);
  assert.equal(tokenTotal(partialOpenAiCache), 1_100);
  assert.deepEqual(tokenBarSegments(partialOpenAiCache), []);
  const openAiReportedCache = {
    request_type: "openai-chat",
    input_tokens: 1_000,
    cache_read_tokens: 800,
    cache_write_tokens: null,
    output_tokens: 31,
    usage: null,
  };
  assert.deepEqual(callTokens(openAiReportedCache), { read: 800, write: 0, input: 200, totalInput: 1_000, output: 31 });
  assert.deepEqual(tokenParts(openAiReportedCache).map(({ value }) => value), [800, 200, 0, 31]);
  assert.equal(tokenTotal(openAiReportedCache), 1_031);
  assert.deepEqual(tokenBarSegments(openAiReportedCache).map(({ part, value }) => [part, value]), [["read", 800], ["input", 200], ["output", 31]]);
  const unknownOutput = { ...openAiReportedCache, output_tokens: null };
  assert.equal(tokenTotal(unknownOutput), null);
  assert.deepEqual(tokenParts(unknownOutput).map(({ value }) => value), [800, 200, 0, null]);
  assert.deepEqual(tokenBarSegments(unknownOutput), []);
});
