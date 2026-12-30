import assert from "node:assert/strict";
import test from "node:test";

globalThis.t = (source) => source;
const { agentBadgeLabel, agentBadgeTooltip } = await import("./tokenParts.ts");

const call = (overrides = {}) => ({ run_kind: null, subagent_kind: null, ...overrides });

test("subagent calls show a generic list badge and expose the subagent name as tooltip", () => {
  const named = call({ run_kind: "subagent", subagent_kind: "reviewer" });
  assert.equal(agentBadgeLabel(named), "子代理");
  assert.equal(agentBadgeTooltip(named), "reviewer");
  assert.equal(agentBadgeTooltip(call({ run_kind: "subagent" })), null);
  assert.equal(agentBadgeLabel(call({ run_kind: "root" })), "主代理");
  assert.equal(agentBadgeTooltip(call({ run_kind: "root" })), null);
  assert.equal(agentBadgeLabel(call()), "未知");
});
