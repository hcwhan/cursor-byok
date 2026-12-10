import assert from "node:assert/strict";
import test from "node:test";
import { cacheMetrics, callTokens } from "./callMetrics.ts";
import { callCost, freshInput } from "./modelPrices.ts";

test("acp calls keep non-cached input separate from cache reads so cache ratio never exceeds 100%", () => {
  const historicalAcp = {
    request_type: "acp",
    input_tokens: 89_831,
    output_tokens: 6_263,
    cache_read_tokens: 457_104,
    cache_write_tokens: 0,
    usage: { context_input_tokens: 89_831 },
  };
  const suspendedAcp = {
    request_type: "acp",
    input_tokens: null,
    output_tokens: null,
    cache_read_tokens: null,
    cache_write_tokens: null,
    usage: { context_input_tokens: 83_509 },
  };
  const openai = {
    request_type: "openai-chat",
    input_tokens: 42_256,
    output_tokens: 351,
    cache_read_tokens: 41_856,
    cache_write_tokens: null,
    usage: { context_input_tokens: 42_256 },
  };

  assert.deepEqual(callTokens(historicalAcp), {
    read: 457_104,
    write: 0,
    input: 89_831,
    totalInput: 546_935,
    output: 6_263,
  });
  assert.deepEqual(callTokens(suspendedAcp), {
    read: 0,
    write: 0,
    input: 83_509,
    totalInput: 83_509,
    output: null,
  });

  const summary = cacheMetrics([historicalAcp, suspendedAcp, openai]);
  assert.equal(summary.reported, 2);
  assert.equal(summary.hits, 2);
  assert.equal(summary.read, 457_104 + 41_856);
  assert.equal(summary.input, 546_935 + 42_256);
  assert.ok(summary.read <= summary.input, "cache read must never exceed total input");

  assert.equal(freshInput(historicalAcp), 89_831);
  assert.ok(
    callCost(historicalAcp, {
      provider_url: "acp://antigravity",
      model_id: "gemini-4-neon",
      currency: "USD",
      input_per_million: 2,
      cache_read_per_million: 0.2,
      cache_write_per_million: null,
      output_per_million: 12,
      source: "user",
    }) > 0.34,
  );
});
