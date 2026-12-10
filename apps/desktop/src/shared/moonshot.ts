//! Wire types for the desktop diagnostic and provider management endpoints.
export interface FlamePhase {
  name: string;
  start_ms: number;
  end_ms: number;
  duration_ms: number;
}
export interface FlameChunk {
  seq: number;
  offset_ms: number;
  delta_ms: number;
  bytes: number;
}
export interface CallFlame {
  call_id: string;
  conversation_id: string | null;
  model_display_name: string;
  provider_type: string;
  status: string;
  detailed: boolean;
  started_at_ms: number;
  finished_at_ms: number | null;
  duration_ms: number | null;
  queue_ms: number | null;
  ttfb_ms: number | null;
  first_event_ms: number | null;
  ttfr_ms: number | null;
  ttft_ms: number | null;
  input_tokens: number | null;
  cache_read_tokens: number | null;
  cache_write_tokens: number | null;
  output_tokens: number | null;
  cache_hit_ratio: number | null;
  phases: FlamePhase[];
  chunks: FlameChunk[];
}
export type FaultMode = "error" | "timeout" | "stall" | "garbage";
export interface FaultInput {
  model_hash: string;
  mode: FaultMode;
  status_code: number;
  after_ms: number;
  message?: string | null;
}
export interface FaultRule extends FaultInput {
  hit_count: number;
  message: string | null;
}
export interface Faults {
  rules: FaultRule[];
}
export interface PresetInput {
  name: string;
  note?: string;
  model_hashes: string[];
}
export interface ProviderPreset extends PresetInput {
  id: string;
  note: string;
  updated_at_ms: number;
}
export interface Presets {
  active_preset_id: string | null;
  presets: ProviderPreset[];
}
export interface CostCall {
  call_id: string;
  run_id: string | null;
  model_display_name: string;
  status: string;
  created_at_ms: number;
  duration_ms: number | null;
  ttft_ms: number | null;
  input_tokens: number | null;
  cache_read_tokens: number | null;
  output_tokens: number | null;
  estimated_cost: number | null;
  currency: string | null;
  error_message: string | null;
}
export interface ConversationCost {
  conversation_id: string;
  run_count: number;
  call_count: number;
  total_input_tokens: number;
  total_cache_read_tokens: number;
  total_cache_write_tokens: number;
  total_output_tokens: number;
  cache_hit_ratio: number | null;
  total_duration_ms: number;
  costs_by_currency: { currency: string; total_cost: number }[];
  by_model: {
    model_hash: string | null;
    display_name: string;
    calls: number;
    input_tokens: number;
    cache_read_tokens: number;
    output_tokens: number;
    avg_ttft_ms: number | null;
    total_cost: number | null;
    currency: string | null;
  }[];
  tool_hotspots: { tool_name: string; invocations: number; total_result_bytes: number; avg_duration_ms: number | null }[];
  calls: CostCall[];
}
export interface DiagnosticPack {
  exported_at_ms: number;
  version: string;
  conversation_id: string;
  cost: ConversationCost;
  calls: unknown[];
  traces: unknown[];
  redacted: true;
}
export interface Snapshot {
  generated_at_ms: number;
  version: string;
  service: {
    uptime_ms: number;
    remote_enabled: boolean;
    remote_devices: number;
    active_fault_rules: number;
    trace_dropped_events: number;
  };
  providers: {
    model_hash: string;
    display_name: string;
    provider_type: string;
    group_name: string | null;
    fault_mode: string | null;
    calls_24h: number;
    success_rate_24h: number | null;
    p50_ttft_ms_24h: number | null;
    p95_ttft_ms_24h: number | null;
    cache_read_ratio_24h: number | null;
    total_tokens_24h: number;
  }[];
  activity: {
    running_runs: number;
    running_calls: number;
    calls_1h: number;
    calls_24h: number;
    error_calls_24h: number;
    active_conversations_1h: number;
    top_errors_24h: { error_kind: string; count: number; sample_call_id: string; sample_message: string | null }[];
  };
  gates: {
    detailed_logging: boolean;
    semantic_search: boolean;
    cache_warmup: boolean;
    minimal_mode: boolean;
    external_api: boolean;
  };
  presets: { active_preset_id: string | null; total: number };
}
