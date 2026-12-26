import assert from "node:assert/strict";
import test from "node:test";
import { callsLocation, createCommands, filterCommands, moveSelection } from "../src/shared/commands/registry.ts";

test("commands rank exact, contiguous, then fuzzy matches; preserve order on ties", () => {
  const list = ["S n a p", "Snapshot", "Snap", "概览", "Situação"].map((label) => ({ id: label, label }));
  assert.deepEqual(filterCommands(list, " sNap ").map((c) => c.id), ["Snap", "Snapshot", "S n a p"]);
  assert.equal(filterCommands(list, "situacao")[0].id, "Situação");
  assert.equal(filterCommands(list, "概")[0].id, "概览");
  assert.deepEqual(filterCommands(list, "z"), []);
  assert.deepEqual(filterCommands(list, ""), list);
});
test("arrow navigation wraps without selecting a nonexistent result", () => {
  assert.equal(moveSelection(0, -1, 3), 2);
  assert.equal(moveSelection(2, 1, 3), 0);
  assert.equal(moveSelection(0, 1, 0), -1);
});

test("commands run only on selection, omit the active preset, and preserve opaque search text in the URL", async () => {
  globalThis.t = (s, p = {}) => s.replace(/\{(\w+)\}/g, (_, k) => p[k]);
  const log = [];
  const cmds = createCommands({
    navigate: (p) => log.push(p),
    minimal: false,
    toggleMinimal: async () => {
      log.push("minimal");
    },
    refresh: async () => {
      log.push("refresh");
    },
    clearFaults: async () => {
      log.push("clear");
    },
    activate: async (id) => {
      log.push(id);
    },
    presets: [{ id: "a", name: "Active" }, { id: "b", name: "Backup" }],
    activePreset: "a",
  });
  assert.deepEqual(log, []);
  assert.deepEqual(cmds.filter((c) => c.id.startsWith("/")).map((c) => c.id), [
    "/",
    "/calls",
    "/snapshot",
    "/harness/cursor",
    "/agent",
    "/settings",
  ]);
  assert.ok(!cmds.some((c) => c.id === "preset:a"));
  for (const id of ["/snapshot", "minimal", "preset:b", "clear-drills", "refresh"]) {
    await cmds.find((c) => c.id === id).run();
  }
  assert.deepEqual(log, ["/snapshot", "minimal", "b", "clear", "refresh"]);
  const url = new URL(callsLocation("图 & #", "a/b?"), "http://localhost");
  assert.equal(url.pathname, "/calls");
  assert.equal(url.searchParams.get("q"), "图 & #");
  assert.equal(url.searchParams.get("call"), "a/b?");
});
