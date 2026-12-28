import assert from "node:assert/strict";
import test from "node:test";

globalThis.window = globalThis;
globalThis.location = new URL("http://localhost:14327/product-demo/");
globalThis.t = (s) => s;
const { api } = await import("../src/shared/api.ts");
const { installDemoApi } = await import("../src/demo/api.ts");
const { callFlame, conversationCost, estimatedCost } = await import("../src/demo/diagnostics.ts");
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

function demo(t) {
  const original = globalThis.fetch;
  globalThis.fetch = () => {
    throw new Error("demo must not contact the backend");
  };
  t.after(() => {
    globalThis.fetch = original;
  });
  installDemoApi();
}

test("demo model reordering moves the selected models first and the snapshot still loads", async (t) => {
  demo(t);
  const models = await api.models();
  const hashes = [models[2].model_hash, models[0].model_hash];
  await api.reorderModels(hashes);
  assert.deepEqual((await api.models()).map((m) => m.model_hash), [
    ...hashes,
    ...models.map((m) => m.model_hash).filter((h) => !hashes.includes(h)),
  ]);
  const snapshot = await api.snapshot();
  assert.equal(snapshot.version, "2.0.0");
  assert.equal(snapshot.providers.length, models.length);
  assert.equal("presets" in snapshot, false);
  assert.equal("gates" in snapshot, false);
  assert.equal("trace_dropped_events" in snapshot.service, false);
});

test("filtered demo calls provide timed phases and per-conversation costs", async (t) => {
  demo(t);
  const calls = await api.calls();
  const first = calls.find((c) => c.call_kind === "provider_llm");
  assert.ok(first);
  assert.deepEqual((await api.calls({ q: first.call_id, limit: 1 })).map((c) => c.call_id), [first.call_id]);
  assert.equal((await api.calls({ q: "no-such-call" })).length, 0);
  const flame = await api.flame(first.call_id);
  assert.equal(flame.call_id, first.call_id);
  assert.ok(flame.phases.length >= 4);
  assert.ok(flame.phases.every((p) => p.end_ms - p.start_ms === p.duration_ms));
  assert.equal(typeof first.request_bytes, "number");
  assert.equal(typeof first.response_bytes, "number");
  assert.equal(typeof first.stream_event_count, "number");
  const cost = await api.conversationCost(first.conversation_id);
  assert.equal(cost.call_count, calls.filter((c) => c.conversation_id === first.conversation_id).length);
  assert.ok(cost.tool_hotspots.length > 0);
  await assert.rejects(api.flame("missing"));
  await assert.rejects(api.conversationCost("missing"));
});

test("demo official call summaries keep timing, cost, and unknown token semantics", async (t) => {
  demo(t);
  const official = (await api.calls({ q: "official-request-1" }))[0];
  assert.equal(official.route, "cursor_official");
  assert.equal(official.provider_type, "cursor-official");
  assert.equal(official.status, "completed");
  assert.equal(official.input_tokens, null);
  const flame = await api.flame(official.call_id);
  assert.deepEqual(flame.phases.map((p) => [p.name, p.duration_ms]), [["ttfb", 420], ["stream", 2030]]);
  assert.equal(flame.first_event_ms, 420);
  const cost = await api.conversationCost(official.conversation_id);
  assert.equal(cost.call_count, 1);
  assert.equal(cost.total_input_tokens, null);
  assert.equal(cost.total_output_tokens, null);
  assert.equal(cost.total_cache_read_tokens, null);
  assert.equal(cost.total_cache_write_tokens, null);
  assert.equal(cost.cache_hit_ratio, null);
  assert.equal(cost.by_model[0].input_tokens, null);
  assert.equal(cost.by_model[0].output_tokens, null);
  assert.equal(cost.calls[0].input_tokens, null);
  const summary = await api.callsSummary({ q: "official-request-1" });
  assert.equal(summary.total_calls, 1);
  assert.equal(summary.points_total, 0);
  assert.equal(summary.latest_context_tokens, null);
  assert.equal(summary.peak_context_tokens, null);
  assert.equal(summary.launched_tool_calls, null);
  const scope = await api.callsSummary();
  assert.equal(scope.models[0].display_name, "Claude Sonnet 4");
  assert.equal(scope.models[1].model_id, "default");
  assert.equal(scope.conversations[0].conversation_id, "mock-conversation-1");
  assert.equal(scope.conversations[1].conversation_id, "mock-conversation-official");
  assert.deepEqual(scope.agents.map((agent) => agent.value), ["root", "subagent:Explore", "unknown"]);
});

test("demo official summaries stay out of prices, overview, and snapshot activity", async (t) => {
  demo(t);
  const allCalls = await api.calls({ limit: 100 });
  const official = allCalls.find((call) => call.call_id === "cursor:official-request-1");
  assert.ok(official);
  assert.ok(allCalls.indexOf(official) < 50);
  assert.ok(allCalls.every((call, i) => i === 0 || allCalls[i - 1].created_at_ms >= call.created_at_ms));
  const providerCalls = allCalls.filter((call) => call.call_kind === "provider_llm");
  assert.equal(providerCalls.length, 72);
  assert.ok(providerCalls.every((call) => call.finish_reason !== "stop" || call.status === "completed"));
  const running = allCalls.find((call) => call.status === "running");
  assert.ok(running);
  assert.equal(running.finish_reason, null);
  const prices = await api.modelPrices();
  assert.equal(prices.length, 16);
  assert.ok(prices.every((entry) => entry.provider_url !== "https://api2.cursor.sh"));
  const priced = new Set(prices.filter((entry) => entry.price).map((entry) => `${entry.provider_url}${entry.model_id}`));
  const unpriced = providerCalls.filter((call) => !priced.has(`${call.provider_url}${call.model_id}`)).length;
  const overview = await api.overview();
  assert.equal(overview.metrics.unpriced_calls, unpriced);
  assert.ok(overview.metrics.unpriced_calls < providerCalls.length);
  const snapshot = await api.snapshot();
  assert.equal(snapshot.activity.calls_24h, 72);
  assert.equal(snapshot.activity.calls_1h, providerCalls.filter((call) => call.created_at_ms >= Date.now() - 3_600_000).length);
  const qwen = snapshot.providers.find((provider) => provider.model_hash === "mock-qwen-max");
  assert.equal(qwen.calls_24h, 4);
  assert.equal(qwen.success_rate_24h, 1);
});

test("demo flame and cost keep unknown cache and separate null-hash provider identities", () => {
  const base = {
    call_kind: "provider_llm",
    route: "local_byok",
    call_id: "unknown-cache",
    created_at_ms: 1_000,
    display_name: "Unknown Cache",
    model_hash: "known-model",
    provider_type: "openai",
    model_id: "model-a",
    request_type: "openai-chat",
    status: "completed",
    queue_ms: null,
    ttfb_ms: 100,
    ttfr_ms: 200,
    ttft_ms: 220,
    duration_ms: 500,
    input_tokens: 1_000,
    output_tokens: 100,
    total_tokens: 1_100,
    cache_read_tokens: null,
    cache_write_tokens: 100,
    usage: null,
  };
  const flame = callFlame(base);
  assert.equal(flame.cache_hit_ratio, null);
  const officialA = {
    ...base,
    call_id: "official-a",
    route: "cursor_official",
    display_name: "Cursor Auto",
    model_hash: null,
    provider_type: "cursor-official",
    model_id: "default",
  };
  const officialB = { ...officialA, call_id: "official-b", display_name: "Cursor Fast", model_id: "fast" };
  const cost = conversationCost("conversation", [officialA, officialB, base], () => undefined);
  assert.equal(cost.by_model.length, 3);
  assert.equal(cost.by_model.filter((model) => model.model_hash === null).length, 2);
  assert.deepEqual(cost.by_model.map((model) => model.display_name), ["Cursor Auto", "Cursor Fast", "Unknown Cache"]);
  assert.equal(cost.by_model[2].calls, 1);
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

test("demo by-model cost sums each call price and hides mixed currencies", () => {
  const call = (call_id, provider_url) => ({
    call_id,
    model_hash: "same-model",
    provider_url,
    model_id: "same-id",
    display_name: "Same Model",
    request_type: "openai-chat",
    input_tokens: 1_000_000,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    usage: null,
    created_at_ms: 1,
    status: "completed",
    launched_tool_count: 0,
  });
  const price = (currency) => ({
    input_per_million: 1,
    output_per_million: 0,
    cache_read_per_million: null,
    cache_write_per_million: null,
    currency,
  });
  const rows = [call("a", "https://a.test"), call("b", "https://b.test")];
  const pricing = (entry) => price(entry.provider_url.includes("a.test") ? "USD" : "CNY");
  const mixed = conversationCost("conversation", rows, pricing);
  assert.equal(mixed.by_model[0].total_cost, null);
  assert.equal(mixed.by_model[0].currency, null);
  assert.equal(mixed.costs_by_currency.length, 2);
  const usdOnly = conversationCost("conversation", rows, (entry) => ({
    ...price("USD"),
    input_per_million: entry.provider_url.includes("a.test") ? 1 : 2,
  }));
  assert.equal(usdOnly.by_model[0].currency, "USD");
  assert.equal(usdOnly.by_model[0].total_cost, 3);
});

test("demo cost keeps Anthropic fresh input when a cache component is unknown", () => {
  const call = {
    call_id: "anthropic-partial",
    model_hash: "claude-model",
    provider_url: "https://anthropic.test",
    model_id: "claude",
    display_name: "Claude",
    request_type: "anthropic",
    input_tokens: 1_000,
    cache_read_tokens: 100,
    cache_write_tokens: null,
    output_tokens: 50,
    usage: null,
    created_at_ms: 1,
    status: "completed",
    launched_tool_count: 0,
  };
  const price = {
    input_per_million: 2,
    output_per_million: 10,
    cache_read_per_million: 1,
    cache_write_per_million: null,
    currency: "USD",
  };
  assert.equal(estimatedCost(call, price), (1_000 * 2 + 100 * 1 + 50 * 10) / 1_000_000);
  const cost = conversationCost("conversation", [call], () => price);
  assert.equal(cost.calls[0].estimated_cost, 0.0026);
  assert.equal(cost.calls[0].currency, "USD");
  assert.equal(cost.by_model[0].total_cost, 0.0026);
  assert.equal(cost.costs_by_currency[0].total_cost, 0.0026);
});

test("clearing demo storage also clears overview totals and series", async (t) => {
  demo(t);
  assert.ok((await api.overview()).metrics.llm_calls > 0);
  const rejected = await globalThis.fetch("/__byok-api__/api/settings/storage/statistics", {
    method: "DELETE",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ scope: "details" }),
  });
  assert.equal(rejected.status, 400);
  assert.equal((await api.calls({ limit: 100 })).length, 73);
  assert.ok((await api.overview()).metrics.llm_calls > 0);
  const storage = await api.clearStatisticsStorage();
  assert.equal(storage.call_count, 0);
  const overview = await api.overview();
  assert.equal(overview.metrics.llm_calls, 0);
  assert.equal(overview.metrics.token_usage, 0);
  assert.equal(overview.metrics.costs.length, 0);
  assert.ok(overview.series.length > 0);
  assert.ok(overview.series.every((bucket) => bucket.calls === 0 && bucket.input_tokens === 0));
  assert.equal((await api.calls()).length, 0);
  assert.equal((await api.snapshot()).activity.calls_24h, 0);
  assert.equal((await api.modelPrices()).length, 0);
  installDemoApi();
  assert.equal((await api.calls({ limit: 100 })).length, 73);
  assert.equal((await api.statisticsStorage()).call_count, 73);
});

test("demo settings and model prices match the desktop client", async (t) => {
  demo(t);
  assert.deepEqual((await api.setLocalRunSettings(["demo-host"])).auto_allow_ssh_hosts, ["demo-host"]);
  const prices = await api.modelPrices();
  const p = prices.find((p) => p.price);
  assert.equal(
    (await api.setModelPrice({ ...p.price, provider_url: p.provider_url, model_id: p.model_id })).currency,
    p.price.currency,
  );
  const initialModels = (await api.models()).map((model) => model.model_hash);
  const initialIntegration = (await api.cursorHarness()).integration;
  await api.reorderModels([initialModels[2], initialModels[0]]);
  await api.setCursorEnabled(false);
  installDemoApi();
  assert.deepEqual((await api.models()).map((model) => model.model_hash), initialModels);
  assert.equal((await api.cursorHarness()).integration, initialIntegration);
  assert.equal((await api.modelPrices()).find((entry) => entry.provider_url === p.provider_url && entry.model_id === p.model_id).price.source, p.price.source);
});

test("the demo conversation cost reconciles mixed currencies without another conversation's calls", async (t) => {
  demo(t);
  const first = (await api.calls()).find((call) => call.call_kind === "provider_llm" && call.conversation_id === "mock-conversation-1");
  const cost = await api.conversationCost(first.conversation_id);
  assert.deepEqual(cost.costs_by_currency.map((c) => c.currency).sort(), ["CNY", "USD"]);
  for (const total of cost.costs_by_currency) {
    const expected = cost.calls.filter((c) => c.currency === total.currency).reduce((sum, c) => sum + c.estimated_cost, 0);
    assert.equal(total.total_cost, expected);
  }
});
test("demo connectivity testing returns the canned success result", async (t) => {
  demo(t);
  const models = await api.models();
  assert.equal((await api.testModel(models[4].model_hash, "probe")).output, "Demo OK");
});

test("a demo management request can never fall through to another service origin", async (t) => {
  let network = 0;
  const original = globalThis.fetch;
  globalThis.fetch = async () => {
    network++;
    return Response.json({});
  };
  t.after(() => {
    globalThis.fetch = original;
  });
  installDemoApi();
  const response = await globalThis.fetch("https://other.example.invalid/__byok-api__/api/models");
  assert.equal(network, 0);
  assert.equal(response.status, 403);
});
