import assert from "node:assert/strict";
import test from "node:test";

globalThis.window = globalThis;
globalThis.location = new URL("http://localhost:14327/product-demo/");
globalThis.t = (s) => s;
const { api } = await import("../src/shared/api.ts");
const { installDemoApi } = await import("../src/demo/api.ts");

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
  assert.equal(snapshot.providers.length, models.length);
  assert.equal("presets" in snapshot, false);
});

test("filtered demo calls provide timed phases with or without chunks and a redacted per-chat download", async (t) => {
  demo(t);
  const calls = await api.calls();
  const first = calls[0];
  assert.deepEqual((await api.calls({ q: first.call_id, limit: 1 })).map((c) => c.call_id), [first.call_id]);
  assert.equal((await api.calls({ q: "no-such-call" })).length, 0);
  for (const detailed of [true, false]) {
    const call = calls.find((c) => c.detailed === detailed);
    assert.ok(call);
    const flame = await api.flame(call.call_id);
    assert.equal(flame.call_id, call.call_id);
    assert.ok(flame.phases.length >= 4);
    assert.equal(flame.chunks.length > 0, detailed);
    assert.ok(flame.phases.every((p) => p.end_ms - p.start_ms === p.duration_ms));
  }
  const cost = await api.conversationCost(first.conversation_id);
  assert.equal(cost.call_count, calls.filter((c) => c.conversation_id === first.conversation_id).length);
  assert.ok(cost.tool_hotspots.length > 0);
  const pack = await api.diagnosticPack(first.conversation_id);
  assert.equal(pack.redacted, true);
  assert.equal(pack.conversation_id, cost.conversation_id);
  assert.equal(pack.cost.call_count, cost.call_count);
  assert.doesNotMatch(JSON.stringify(pack), /Bearer |authorization"|api_key"|cookie"/i);
  await assert.rejects(api.flame("missing"));
  await assert.rejects(api.conversationCost("missing"));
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
});

test("the demo pack reconciles mixed currencies and never includes another conversation's calls", async (t) => {
  demo(t);
  const [first] = await api.calls();
  const cost = await api.conversationCost(first.conversation_id);
  assert.deepEqual(cost.costs_by_currency.map((c) => c.currency).sort(), ["CNY", "USD"]);
  for (const total of cost.costs_by_currency) {
    const expected = cost.calls.filter((c) => c.currency === total.currency).reduce((sum, c) => sum + c.estimated_cost, 0);
    assert.equal(total.total_cost, expected);
  }
  const detail = await api.call(first.call_id), flame = await api.flame(first.call_id);
  assert.deepEqual(
    flame.chunks.map((c) => [c.seq, c.offset_ms, c.bytes]),
    detail.response_chunks.map((c) => [c.seq, c.received_offset_ms, c.byte_count]),
  );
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

test("a missing redaction marker or a different conversation aborts the export before creating a file", async (t) => {
  const { exportDiagnosticPack } = await import("../src/shared/utils/jsonExport.ts");
  for (const response of [{ conversation_id: "one", redacted: false }, { conversation_id: "two", redacted: true }]) {
    const stub = t.mock.method(api, "diagnosticPack", async () => response);
    await assert.rejects(exportDiagnosticPack("one"), /脱敏或会话校验/);
    stub.mock.restore();
  }
});
