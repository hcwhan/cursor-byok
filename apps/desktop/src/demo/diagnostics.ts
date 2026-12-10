//! Derives flame, cost and snapshot fixtures from the same call records viewed on the Calls page.
import type { CallFlame, ConversationCost, FaultRule, LlmCall, Model, ModelPrice, Presets, Snapshot } from "../shared/api";
import { callTokens } from "../features/calls/callMetrics.ts";

type Pricing = (call: LlmCall) => ModelPrice | undefined;
const sum = <T>(rows: T[], n: (row: T) => number | null | undefined) => rows.reduce((a, r) => a + (n(r) ?? 0), 0);
const ratio = (a: number, b: number) => b ? a / b : null;
function percentile(calls: LlmCall[], q: number) {
  const values = calls.flatMap((c) => c.ttft_ms ?? []).sort((a, b) => a - b);
  return values[Math.ceil(values.length * q) - 1] ?? null;
}
export function responseChunks(c: LlmCall) {
  if (!c.detailed) return [];
  const first = (c.ttfb_ms ?? 0) + 10, text = c.ttft_ms ?? first;
  const duration = c.duration_ms ?? text;
  const times = [first, c.ttfr_ms ?? first, text];
  for (const fraction of [.03, .08, .15, .25, .4, .46, .62, .7, .85, 1]) {
    times.push(Math.round(text + (duration - text) * fraction));
  }
  return times.filter((time) => time <= duration).map((time, i) => {
    const event = i === 0
      ? "response.created"
      : i === times.length - 1 && c.duration_ms !== null
      ? "response.completed"
      : "response.output_text.delta";
    const payload = event.endsWith(".delta")
      ? { type: event, delta: ["Example ", "response ", "chunk "][i % 3] }
      : { type: event, response: { id: "demo-" + c.call_id, model: c.model_id, status: c.status } };
    const data = `event: ${event}\ndata: ${JSON.stringify(payload)}\n\n`;
    return { seq: i + 1, received_offset_ms: time, data, byte_count: new TextEncoder().encode(data).length };
  });
}

export function callFlame(c: LlmCall): CallFlame {
  const firstEvent = c.ttfb_ms === null ? null : c.ttfb_ms + 10;
  const marks: [string, number | null][] = [
    ["queue", c.queue_ms ?? null],
    ["ttfb", c.ttfb_ms],
    ["first_event", firstEvent],
    ["first_valid", c.ttfr_ms],
    ["ttft", c.ttft_ms],
    ["stream", c.duration_ms],
  ];
  let start = 0;
  const phases = marks.flatMap(([name, end]) => {
    if (end === null || end < start) return [];
    const p = { name, start_ms: start, end_ms: end, duration_ms: end - start };
    start = end;
    return [p];
  });
  const samples = responseChunks(c);
  const chunks = samples.map((part, i) => ({
    seq: part.seq,
    offset_ms: part.received_offset_ms,
    delta_ms: part.received_offset_ms - (samples[i - 1]?.received_offset_ms ?? 0),
    bytes: part.byte_count,
  }));
  return {
    call_id: c.call_id,
    conversation_id: c.conversation_id,
    model_display_name: c.display_name,
    provider_type: c.provider_type,
    status: c.status,
    detailed: c.detailed,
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
    cache_hit_ratio: ratio(c.cache_read_tokens ?? 0, callTokens(c).totalInput ?? 0),
    phases,
    chunks,
  };
}
export function estimatedCost(c: LlmCall, price?: ModelPrice) {
  if (!price) return null;
  const tokens = callTokens(c);
  return ((tokens.input ?? 0) * price.input_per_million +
    tokens.read * (price.cache_read_per_million ?? price.input_per_million) +
    tokens.write * (price.cache_write_per_million ?? price.input_per_million) +
    (tokens.output ?? 0) * price.output_per_million) / 1e6;
}
export function conversationCost(id: string, rows: LlmCall[], pricing: Pricing): ConversationCost {
  const calls = rows.map((c) => {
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
  const by_model = [...new Set(rows.map((c) => c.model_hash))].map((hash) => {
    const group = rows.filter((c) => c.model_hash === hash), price = pricing(group[0]);
    return {
      model_hash: hash,
      display_name: group[0].display_name,
      calls: group.length,
      input_tokens: sum(group, (c) => callTokens(c).totalInput),
      cache_read_tokens: sum(group, (c) => c.cache_read_tokens),
      output_tokens: sum(group, (c) => c.output_tokens),
      avg_ttft_ms: ratio(sum(group, (c) => c.ttft_ms), group.filter((c) => c.ttft_ms !== null).length),
      total_cost: price ? sum(group, (c) => estimatedCost(c, price)) : null,
      currency: price?.currency ?? null,
    };
  });
  const tools = new Map<string, number>();
  rows.forEach((c) => {
    for (let i = 0; i < (c.launched_tool_count ?? 0); i++) {
      const name = ["Read", "Shell", "Grep"][i % 3];
      tools.set(name, (tools.get(name) ?? 0) + 1);
    }
  });
  return {
    conversation_id: id,
    run_count: new Set(rows.map((c) => c.run_id)).size,
    call_count: rows.length,
    total_input_tokens: sum(calls, (c) => c.input_tokens),
    total_output_tokens: sum(calls, (c) => c.output_tokens),
    total_cache_read_tokens: sum(calls, (c) => c.cache_read_tokens),
    total_cache_write_tokens: sum(rows, (c) => c.cache_write_tokens),
    cache_hit_ratio: ratio(sum(calls, (c) => c.cache_read_tokens), sum(calls, (c) => c.input_tokens)),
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
  faults: FaultRule[],
  presets: Presets,
  gates: Snapshot["gates"],
  remote: boolean,
  started: number,
): Snapshot {
  const day = calls.filter((c) => c.created_at_ms >= now - 86400000),
    hour = day.filter((c) => c.created_at_ms >= now - 3600000);
  const errors = day.filter((c) => c.error_kind), running = calls.filter((c) => c.status === "running");
  return {
    generated_at_ms: now,
    version: "1.2.0",
    service: {
      uptime_ms: now - started,
      remote_enabled: remote,
      remote_devices: 0,
      active_fault_rules: faults.length,
      trace_dropped_events: 0,
    },
    providers: models.map((m) => {
      const rows = day.filter((c) => c.model_hash === m.model_hash);
      return {
        model_hash: m.model_hash,
        display_name: m.display_name,
        group_name: m.group_name,
        provider_type: m.type,
        fault_mode: faults.find((f) => f.model_hash === m.model_hash)?.mode ?? null,
        calls_24h: rows.length,
        success_rate_24h: ratio(rows.filter((c) => c.status === "completed").length, rows.length),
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
    gates,
    presets: { active_preset_id: presets.active_preset_id, total: presets.presets.length },
  };
}
