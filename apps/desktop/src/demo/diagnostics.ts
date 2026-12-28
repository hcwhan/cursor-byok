//! Derives flame, cost and snapshot fixtures from the same call records viewed on the Calls page.
import type { CallFlame, ConversationCost, LlmCall, Model, ModelPrice, Snapshot } from "../shared/api";
import { callTokens } from "../features/calls/callMetrics.ts";
import { callCost } from "../features/calls/modelPrices.ts";
import { waterfall } from "../features/calls/flameData.ts";

type Pricing = (call: LlmCall) => ModelPrice | undefined;
const sum = <T>(rows: T[], n: (row: T) => number | null | undefined) => rows.reduce((a, r) => a + (n(r) ?? 0), 0);
const ratio = (a: number, b: number) => b ? a / b : null;
const compareText = (a: string, b: string) => a < b ? -1 : a > b ? 1 : 0;
function percentile(calls: LlmCall[], q: number) {
  const values = calls.flatMap((c) => c.ttft_ms ?? []).sort((a, b) => a - b);
  return values[Math.ceil(values.length * q) - 1] ?? null;
}
export function callFlame(c: LlmCall): CallFlame {
  const firstEvent = c.ttfb_ms === null ? null : c.ttfb_ms + (c.route === "cursor_official" ? 0 : 10);
  const tokens = callTokens(c);
  const marks: [string, number | null][] = [
    ["queue", c.queue_ms ?? null],
    ["ttfb", c.ttfb_ms],
    ["first_valid", c.ttfr_ms],
    ["ttft", c.ttft_ms],
    ["stream", c.duration_ms],
  ];
  let start = 0;
  const phases = waterfall(marks.flatMap(([name, end]) => {
    if (end === null || end < start) return [];
    const p = { name, start_ms: start, end_ms: end, duration_ms: end - start };
    start = end;
    return [p];
  }), firstEvent);
  return {
    call_id: c.call_id,
    conversation_id: c.conversation_id,
    model_display_name: c.display_name,
    provider_type: c.provider_type,
    status: c.status,
    started_at_ms: c.created_at_ms,
    finished_at_ms: c.duration_ms === null ? null : c.created_at_ms + c.duration_ms,
    duration_ms: c.duration_ms,
    queue_ms: c.queue_ms ?? null,
    ttfb_ms: c.ttfb_ms,
    first_event_ms: firstEvent,
    ttfr_ms: c.ttfr_ms,
    ttft_ms: c.ttft_ms,
    input_tokens: c.input_tokens,
    output_tokens: c.output_tokens,
    cache_read_tokens: c.cache_read_tokens,
    cache_write_tokens: c.cache_write_tokens,
    cache_hit_ratio: c.cache_read_tokens !== null && tokens.totalInput !== null
      ? ratio(c.cache_read_tokens, tokens.totalInput)
      : null,
    phases,
  };
}
export function estimatedCost(c: LlmCall, price?: ModelPrice) {
  return price ? callCost(c, price) : null;
}
export function conversationCost(id: string, rows: LlmCall[], pricing: Pricing): ConversationCost {
  const orderedRows = [...rows].sort((a, b) => b.created_at_ms - a.created_at_ms || (a.call_id < b.call_id ? 1 : a.call_id > b.call_id ? -1 : 0));
  const calls = orderedRows.map((c) => {
    const p = pricing(c);
    return {
      call_id: c.call_id,
      run_id: c.run_id,
      status: c.status,
      model_display_name: c.display_name,
      created_at_ms: c.created_at_ms,
      ttft_ms: c.ttft_ms,
      duration_ms: c.duration_ms,
      input_tokens: callTokens(c).totalInput,
      output_tokens: c.output_tokens,
      cache_read_tokens: c.cache_read_tokens,
      estimated_cost: estimatedCost(c, p),
      currency: p?.currency ?? null,
      error_message: c.error_message,
    };
  });
  const currencies = [...new Set(calls.flatMap((c) => c.currency ?? []))];
  const groups = new Map<string, LlmCall[]>();
  for (const call of orderedRows) {
    const key = call.model_hash !== null ? `hash:${call.model_hash}` : `error:${call.provider_type}\0${call.model_id}`;
    const group = groups.get(key) ?? [];
    group.push(call);
    groups.set(key, group);
  }
  const by_model = [...groups.values()].map((group) => {
    const currencyTotals = new Map<string, number>();
    for (const call of group) {
      const price = pricing(call);
      if (!price) continue;
      const amount = estimatedCost(call, price);
      if (amount !== null) currencyTotals.set(price.currency, (currencyTotals.get(price.currency) ?? 0) + amount);
    }
    const singleCurrency = currencyTotals.size === 1 ? [...currencyTotals.entries()][0] : null;
    const inputTokens = group.every((c) => callTokens(c).totalInput !== null) ? sum(group, (c) => callTokens(c).totalInput) : null;
    const cacheReadTokens = group.every((c) => c.cache_read_tokens !== null) ? sum(group, (c) => c.cache_read_tokens) : null;
    const outputTokens = group.every((c) => c.output_tokens !== null) ? sum(group, (c) => c.output_tokens) : null;
    return {
      model_hash: group[0].model_hash,
      display_name: group[0].display_name,
      calls: group.length,
      input_tokens: inputTokens,
      cache_read_tokens: cacheReadTokens,
      output_tokens: outputTokens,
      avg_ttft_ms: ratio(sum(group, (c) => c.ttft_ms), group.filter((c) => c.ttft_ms !== null).length),
      total_cost: singleCurrency ? singleCurrency[1] : null,
      currency: singleCurrency ? singleCurrency[0] : null,
    };
  }).sort((a, b) => b.calls - a.calls || compareText(String(a.display_name), String(b.display_name)));
  const tools = new Map<string, number>();
  orderedRows.forEach((c) => {
    for (let i = 0; i < (c.launched_tool_count ?? 0); i++) {
      const name = ["Read", "Shell", "Grep"][i % 3];
      tools.set(name, (tools.get(name) ?? 0) + 1);
    }
  });
  const totalInput = orderedRows.every((c) => callTokens(c).totalInput !== null) ? sum(calls, (c) => c.input_tokens) : null;
  const totalRead = orderedRows.every((c) => c.cache_read_tokens !== null) ? sum(calls, (c) => c.cache_read_tokens) : null;
  const totalWrite = orderedRows.every((c) => c.cache_write_tokens !== null) ? sum(orderedRows, (c) => c.cache_write_tokens) : null;
  const totalOutput = orderedRows.every((c) => c.output_tokens !== null) ? sum(calls, (c) => c.output_tokens) : null;
  return {
    conversation_id: id,
    run_count: new Set(orderedRows.map((c) => c.run_id)).size,
    call_count: orderedRows.length,
    total_input_tokens: totalInput,
    total_output_tokens: totalOutput,
    total_cache_read_tokens: totalRead,
    total_cache_write_tokens: totalWrite,
    cache_hit_ratio: totalInput !== null && totalRead !== null ? ratio(totalRead, totalInput) : null,
    total_duration_ms: sum(calls, (c) => c.duration_ms),
    costs_by_currency: currencies.map((currency) => ({
      currency,
      total_cost: sum(calls.filter((c) => c.currency === currency), (c) => c.estimated_cost),
    })),
    by_model,
    tool_hotspots: [...tools].map(([tool_name, invocations], i) => ({
      tool_name,
      invocations,
      total_result_bytes: invocations * (1040 + i * 88),
      avg_duration_ms: 86 + i * 32,
    })),
    calls,
  };
}
export function snapshot(
  now: number,
  models: Model[],
  calls: LlmCall[],
  started: number,
): Snapshot {
  const providerCalls = calls.filter((c) => c.call_kind === "provider_llm");
  const day = providerCalls.filter((c) => c.created_at_ms >= now - 86400000),
    hour = day.filter((c) => c.created_at_ms >= now - 3600000);
  const errors = day.filter((c) => c.error_kind), running = providerCalls.filter((c) => c.status === "running");
  return {
    generated_at_ms: now,
    version: "2.0.0",
    service: {
      uptime_ms: now - started,
    },
    providers: models.map((m) => {
      const rows = day.filter((c) => c.model_hash === m.model_hash);
      const settled = rows.filter((c) => c.status !== "running").length;
      return {
        model_hash: m.model_hash,
        display_name: m.display_name,
        group_name: m.group_name,
        provider_type: m.type,
        calls_24h: rows.length,
        success_rate_24h: ratio(rows.filter((c) => c.status === "completed").length, settled),
        p50_ttft_ms_24h: percentile(rows, .5),
        p95_ttft_ms_24h: percentile(rows, .95),
        cache_read_ratio_24h: ratio(sum(rows, (c) => c.cache_read_tokens), sum(rows, (c) => callTokens(c).totalInput)),
        total_tokens_24h: sum(rows, (c) => c.total_tokens),
      };
    }),
    activity: {
      running_calls: running.length,
      running_runs: new Set(running.map((c) => c.run_id)).size,
      calls_1h: hour.length,
      calls_24h: day.length,
      error_calls_24h: errors.length,
      active_conversations_1h: new Set(hour.map((c) => c.conversation_id)).size,
      top_errors_24h: [...new Set(errors.map((c) => c.error_kind!))].map((kind) => {
        const group = errors.filter((c) => c.error_kind === kind);
        return {
          error_kind: kind,
          count: group.length,
          sample_call_id: group[0].call_id,
          sample_message: group[0].error_message,
        };
      }),
    },
  };
}
