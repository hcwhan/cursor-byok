//! Wire types for the desktop call timing and provider management endpoints.
export interface FlamePhase {
  name: string;
  start_ms: number;
  end_ms: number;
  duration_ms: number;
}
export interface CallFlame {
  call_id: string;
  conversation_id: string | null;
  model_display_name: string;
  provider_type: string;
  status: string;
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
  total_input_tokens: number | null;
  total_cache_read_tokens: number | null;
  total_cache_write_tokens: number | null;
  total_output_tokens: number | null;
  cache_hit_ratio: number | null;
  total_duration_ms: number;
  costs_by_currency: { currency: string; total_cost: number }[];
  by_model: {
    model_hash: string | null;
    display_name: string;
    calls: number;
    input_tokens: number | null;
    cache_read_tokens: number | null;
    output_tokens: number | null;
    avg_ttft_ms: number | null;
    total_cost: number | null;
    currency: string | null;
  }[];
  tool_hotspots: { tool_name: string; invocations: number; total_result_bytes: number; avg_duration_ms: number | null }[];
  calls: CostCall[];
}
export interface Snapshot {
  generated_at_ms: number;
  version: string;
  service: {
    uptime_ms: number;
  };
  providers: {
    model_hash: string;
    display_name: string;
    provider_type: string;
    group_name: string | null;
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
}
