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
  await api.saveFault({ model_hash: "a/b", mode: "timeout", status_code: 503, after_ms: 42 });
  await api.deletePreset("a/b");
  assert.deepEqual(calls.map(([p, i]) => [p, i.method ?? "GET"]), [
    ["/__byok-api__/api/llm-calls/a%2Fb%3F%23/flame", "GET"],
    ["/__byok-api__/api/provider/faults", "PUT"],
    ["/__byok-api__/api/provider/presets/a%2Fb", "DELETE"],
  ]);
  assert.equal(calls[0][1].signal, signal);
  assert.equal(new Headers(calls[1][1].headers).get("content-type"), "application/json");
  assert.deepEqual(JSON.parse(calls[1][1].body), { model_hash: "a/b", mode: "timeout", status_code: 503, after_ms: 42 });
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

test("demo presets reorder only selected models and fault drills update the snapshot", async (t) => {
  demo(t);
  const models = await api.models();
  const hashes = [models[2].model_hash, models[0].model_hash];
  const { preset } = await api.createPreset({ name: "QA", note: "smoke", model_hashes: hashes });
  await api.updatePreset(preset.id, { name: "QA 2", model_hashes: hashes });
  assert.equal((await api.activatePreset(preset.id)).active_preset_id, preset.id);
  assert.deepEqual((await api.models()).map((m) => m.model_hash), [
    ...hashes,
    ...models.map((m) => m.model_hash).filter((h) => !hashes.includes(h)),
  ]);
  for (const mode of ["error", "timeout", "stall", "garbage"]) {
    await api.saveFault({ model_hash: hashes[0], mode, after_ms: 10, status_code: 503 });
    assert.equal((await api.faults()).rules.find((r) => r.model_hash === hashes[0]).mode, mode);
    const snapshot = await api.snapshot();
    assert.equal(snapshot.providers.find((p) => p.model_hash === hashes[0]).fault_mode, mode);
    assert.ok(snapshot.service.active_fault_rules > 0);
  }
  await api.removeFault(hashes[0]);
  await api.clearFaults();
  assert.equal((await api.snapshot()).service.active_fault_rules, 0);
  await api.deletePreset(preset.id);
  assert.equal((await api.presets()).active_preset_id, null);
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

test("demo settings, remote pairing, and model prices match the desktop client", async (t) => {
  demo(t);
  assert.equal(typeof (await api.browserDevTools()).connected, "boolean");
  assert.equal((await api.setSemanticSearchSettings({ enabled: false })).enabled, false);
  assert.deepEqual((await api.setLocalRunSettings(["demo-host"])).auto_allow_ssh_hosts, ["demo-host"]);
  assert.equal(typeof (await api.remote()).relay.address, "string");
  await api.setRemote(true);
  assert.ok((await api.pairRemote()).app.svg);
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
test("demo preset selection survives a reload while temporary fault rules do not", async (t) => {
  const values = new Map();
  const previous = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { getItem: (k) => values.get(k) ?? null, setItem: (k, v) => values.set(k, v) },
  });
  t.after(() => {
    if (previous) Object.defineProperty(globalThis, "localStorage", previous);
    else delete globalThis.localStorage;
  });
  demo(t);
  const models = await api.models();
  const { preset } = await api.createPreset({ name: "persisted", model_hashes: [models[4].model_hash] });
  await api.activatePreset(preset.id);
  await api.saveFault({ model_hash: models[4].model_hash, mode: "error", status_code: 503, after_ms: 0 });
  await assert.rejects(api.testModel(models[4].model_hash, "probe"));
  assert.equal((await api.faults()).rules.find((r) => r.model_hash === models[4].model_hash).hit_count, 1);
  installDemoApi();
  assert.equal((await api.presets()).active_preset_id, preset.id);
  assert.equal((await api.models())[0].model_hash, models[4].model_hash);
  assert.equal((await api.faults()).rules.length, 0);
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
  const response = await globalThis.fetch("https://other.example.invalid/__byok-api__/api/provider/faults/clear", {
    method: "POST",
  });
  assert.equal(network, 0);
  assert.ok(!response.ok);
});

test("a missing redaction marker or a different conversation aborts the export before creating a file", async (t) => {
  const { exportDiagnosticPack } = await import("../src/shared/utils/jsonExport.ts");
  for (const response of [{ conversation_id: "one", redacted: false }, { conversation_id: "two", redacted: true }]) {
    const stub = t.mock.method(api, "diagnosticPack", async () => response);
    await assert.rejects(exportDiagnosticPack("one"), /脱敏或会话校验/);
    stub.mock.restore();
  }
});
