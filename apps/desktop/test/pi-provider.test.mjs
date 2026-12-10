import assert from "node:assert/strict";
import test from "node:test";
import { createPiSession, piPollDelay, piStage } from "../src/features/models/piSession.ts";
import { installDemoApi } from "../src/demo/api.ts";
import { approveDemoPiLogin } from "../src/demo/pi.ts";
import { manualProviders } from "../src/features/models/cursorProviders.ts";

globalThis.window = globalThis;
globalThis.location = new URL("http://localhost:14327/product-demo/");
globalThis.t = (source) => source;
const { api } = await import("../src/shared/api.ts");

const runtime = { state: "ready", version: "demo", managed_installed: true, downloaded_bytes: 0 };
const catalog = { models: [{ id: "gemini-4-neon", efforts: [], supports_images: true }], disabled: [], aliases: {} };
const status = (auth, extra = {}) => ({ runtime, auth: { state: auth }, catalog: null, ...extra });

test("the desktop sends Pi actions to the frozen REST paths with the exact payloads", async (t) => {
  const calls = [];
  t.mock.method(globalThis, "fetch", async (path, init) => {
    calls.push([init.method ?? "GET", path, init.body === undefined ? undefined : JSON.parse(init.body)]);
    return Response.json({});
  });
  await api.pi();
  await api.installPi();
  await api.cancelPiInstall();
  await api.startPiLogin();
  await api.submitPiLoginCallback("http://localhost/callback?code=demo");
  await api.cancelPiLogin();
  await api.logoutPi();
  await api.connectPi();
  await api.connectPi({ binary_path: null });
  await api.disconnectPi();
  await api.selectPiModels(["gemini-4-neon"]);
  await api.customizePi({ group_name: null, aliases: { neon: "" }, binary_path: "" });
  assert.deepEqual(calls.map(([method, path, body]) => [method, path.replace(/^\/__byok-api__\/api\/providers\/pi/, ""), body]), [
    ["GET", "", undefined],
    ["POST", "/install", undefined],
    ["DELETE", "/install", undefined],
    ["POST", "/login", undefined],
    ["POST", "/login/callback", { callback_url: "http://localhost/callback?code=demo" }],
    ["DELETE", "/login", undefined],
    ["POST", "/logout", undefined],
    ["POST", "", {}],
    ["POST", "", { binary_path: null }],
    ["DELETE", "", undefined],
    ["PUT", "/selection", ["gemini-4-neon"]],
    ["PUT", "/customize", { group_name: null, aliases: { neon: "" }, binary_path: "" }],
  ]);
});

test("Pi distinguishes install, login and connection states, and polls only while work is active", () => {
  assert.equal(piStage(undefined), "reading");
  for (const state of ["uninitialized", "initializing", "failed", "unsupported"]) {
    const current = status("not_installed", { runtime: { ...runtime, state } });
    assert.equal(piStage(current), state);
    assert.equal(piPollDelay(current), state === "initializing" ? 400 : undefined);
  }
  for (const auth of ["logged_out", "logging_in", "ready", "invalid"]) {
    const current = status(auth, { catalog: auth === "ready" ? null : catalog });
    assert.equal(piStage(current), auth);
    assert.equal(piPollDelay(current), auth === "logging_in" ? 1200 : undefined);
  }
  assert.equal(piStage(status("ready", { catalog })), "connected");
});

test("an observed Google login connects and refreshes models exactly once, even with simultaneous reads", async () => {
  let current = status("logged_out");
  let connectAttempts = 0;
  let refreshes = 0;
  const session = createPiSession({
    pi: async () => current,
    startPiLogin: async () => ({ state: "logging_in" }),
    connectPi: async (input) => {
      assert.equal(input, undefined);
      connectAttempts++;
      return current = status("ready", { catalog });
    },
  }, async () => { refreshes++; });

  const opened = [];
  await session.reload();
  await session.startLogin((url) => opened.push(url));
  assert.deepEqual(opened, []);
  current = { ...status("logging_in"), auth: { state: "logging_in", auth_url: "https://example.invalid/consent" } };
  await session.reload();
  await session.reload();
  assert.deepEqual(opened, ["https://example.invalid/consent"]);
  current = status("ready");
  await Promise.all([session.reload(), session.reload()]);
  await session.reload();
  assert.equal(connectAttempts, 1);
  assert.equal(refreshes, 1);
  assert.equal(piStage(session.getSnapshot().status), "connected");
});

test("a manual OAuth callback connects; if syncing fails it stays ready for a manual retry", async () => {
  let attempts = 0;
  const session = createPiSession({
    pi: async () => status(attempts > 0 ? "ready" : "logging_in"),
    submitPiLoginCallback: async () => ({ state: "ready" }),
    connectPi: async () => {
      if (++attempts === 1) throw new Error("model sync failed");
      return status("ready", { catalog });
    },
  }, async () => {});

  await session.reload();
  assert.equal(piStage(session.getSnapshot().status), "logging_in");
  await session.submitCallback("http://localhost/callback?code=demo");
  assert.equal(session.getSnapshot().actionError, "model sync failed");
  await session.reload();
  assert.equal(attempts, 1);
  assert.equal(piStage(session.getSnapshot().status), "ready");
  assert.equal(await session.connect(), true);
  assert.equal(piStage(session.getSnapshot().status), "connected");
});

test("late polling responses do not undo cancellation or start a connection", async () => {
  let resolve;
  let first = true;
  const session = createPiSession({
    pi: async () => {
      if (first) { first = false; return status("logging_in"); }
      return new Promise((done) => { resolve = done; });
    },
    cancelPiLogin: async () => ({ state: "logged_out" }),
    connectPi: async () => assert.fail("cancelled login must not connect"),
  }, async () => {});

  await session.reload();
  const staleRead = session.reload();
  await session.cancelLogin();
  resolve(status("ready"));
  await staleRead;
  assert.equal(piStage(session.getSnapshot().status), "logged_out");
});

test("the demo installs, cancels, signs in and manages Ultra models without contacting a service", async (t) => {
  t.mock.method(globalThis, "fetch", () => assert.fail("demo must use only its mock routes"));
  let now = Date.now();
  t.mock.method(Date, "now", () => now);
  installDemoApi();

  assert.equal((await api.pi()).auth.state, "not_installed");
  await assert.rejects(api.startPiLogin());
  assert.equal((await api.installPi()).state, "initializing");
  now += 800;
  const { runtime } = await api.pi();
  assert.equal(runtime.phase, "downloading");
  assert.ok(runtime.downloaded_bytes > 0 && runtime.downloaded_bytes < runtime.total_bytes);
  assert.equal((await api.cancelPiInstall()).state, "uninitialized");
  await api.installPi();
  now += 3500;
  assert.equal((await api.pi()).auth.state, "logged_out");
  await assert.rejects(api.connectPi());

  const abandoned = await api.startPiLogin();
  assert.equal(abandoned.state, "logging_in");
  assert.equal((await api.cancelPiLogin()).state, "logged_out");
  const login = await api.startPiLogin();
  assert.notEqual(login.auth_url, abandoned.auth_url);
  const authPage = new URL(login.auth_url);
  assert.equal(authPage.origin, location.origin);
  const callback = (url) => `http://127.0.0.1/callback?code=${new URL(url).searchParams.get("pi-demo-auth")}`;
  await assert.rejects(api.submitPiLoginCallback(callback(abandoned.auth_url)));
  assert.equal((await api.pi()).auth.state, "logging_in");
  assert.equal((await api.submitPiLoginCallback(callback(login.auth_url))).state, "ready");

  const { catalog } = await api.connectPi({ binary_path: "/opt/pi" });
  assert.equal(catalog.binary_path, "/opt/pi");
  assert.deepEqual(catalog.models.map((model) => model.id), [
    "gemini-4-hydrogen", "gemini-4-neon", "gemini-4-carbon", "gemini-3.5-flash-lite",
  ]);
  assert.equal((await api.connectPi()).catalog.binary_path, "/opt/pi");
  const all = await api.models();
  const manual = all.filter((model) => !model.model_hash.startsWith("pi-"));
  assert.equal(all.length - manual.length, 4);
  assert.deepEqual(manualProviders(all), manualProviders(manual));
  await api.selectPiModels(["gemini-4-neon"]);
  await api.customizePi({ aliases: { "gemini-4-neon": "Neon" }, group_name: "Lab", binary_path: "" });
  const [model] = (await api.models()).filter((model) => model.model_hash.startsWith("pi-"));
  assert.deepEqual([model.model_id, model.display_name, model.group_name], ["gemini-4-neon", "Neon", "Lab"]);
  assert.ok(model.gateway_capabilities);
  assert.ok(await api.testModel(model.model_hash, "demo-test"));
  assert.equal((await api.pi()).catalog.binary_path, null);
  await api.disconnectPi();
  assert.equal((await api.pi()).catalog, null);
  assert.equal((await api.pi()).auth.state, "ready");
  await api.connectPi();
  assert.equal((await api.logoutPi()).state, "logged_out");
  assert.ok(!(await api.models()).some((model) => model.model_hash.startsWith("pi-")));
});

test("demo authorization from another tab settles only the current login", async (t) => {
  const property = Object.getOwnPropertyDescriptor(window, "localStorage");
  const storage = new Map();
  Object.defineProperty(window, "localStorage", {
    configurable: true,
    value: {
      getItem: (key) => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: (key) => storage.delete(key),
    },
  });
  t.after(() => {
    if (property) Object.defineProperty(window, "localStorage", property);
    else delete window.localStorage;
  });
  t.mock.method(globalThis, "fetch", () => assert.fail("demo must use only its mock routes"));
  let now = Date.now();
  t.mock.method(Date, "now", () => now);
  installDemoApi();

  const loginId = (auth) => new URL(auth.auth_url).searchParams.get("pi-demo-auth");
  await api.installPi();
  now += 3500;
  const cancelled = loginId(await api.startPiLogin());
  await api.cancelPiLogin();
  const current = loginId(await api.startPiLogin());
  assert.ok(approveDemoPiLogin(cancelled));
  assert.equal((await api.pi()).auth.state, "logging_in");
  assert.ok(approveDemoPiLogin(current));
  assert.equal((await api.pi()).auth.state, "ready");
  assert.equal((await api.pi()).auth.state, "ready");
});
