import type {
  PortSettings, ModelInput, LocalRunSettingsView,
  CursorHarnessStatus,
  DesktopSettings,
  LlmCall,
  Model,
  ModelPrice,
  ModelPriceEntry,
  ModelPriceInput,
  Overview,
  OverviewBucket,
  ProxySettings,
  RetentionSettings,
  StatisticsStorage,
  TabSettings,
  VisionSettings,
} from "../shared/api";

import { fail, installRoutes, type DemoRoutes } from "./router.ts";
import { callFlame, conversationCost, estimatedCost, snapshot } from "./diagnostics.ts";
import { callTokens } from "../features/calls/callMetrics.ts";

const FIXED_NOW = Date.now();

const models: Model[] = [
  createModel({ hash: "mock-claude-sonnet", order: 1, name: "Claude Sonnet 4", type: "anthropic", url: "https://api.anthropic.com", modelId: "claude-sonnet-4-20250514" }),
  createModel({ hash: "mock-claude-opus", order: 2, name: "Claude Opus 4", type: "anthropic", url: "https://api.anthropic.com", modelId: "claude-opus-4-20250514" }),
  createModel({ hash: "mock-gpt", order: 3, name: "GPT-5.2", type: "openai", url: "https://api.openai.com", modelId: "gpt-5.2" }),
  createModel({ hash: "mock-o3", order: 4, name: "o3", type: "openai", url: "https://api.openai.com", modelId: "o3" }),
  createModel({ hash: "mock-deepseek-v3", order: 5, name: "DeepSeek V3.2", type: "openai", url: "https://api.deepseek.com", modelId: "deepseek-chat", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-deepseek-r1", order: 6, name: "DeepSeek R1", type: "openai", url: "https://api.deepseek.com", modelId: "deepseek-reasoner", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-gemini-pro", order: 7, name: "Gemini 2.5 Pro", type: "openai", url: "https://generativelanguage.googleapis.com", modelId: "gemini-2.5-pro", endpoint: "/v1beta/openai/chat/completions" }),
  createModel({ hash: "mock-gemini-flash", order: 8, name: "Gemini 2.5 Flash", type: "openai", url: "https://generativelanguage.googleapis.com", modelId: "gemini-2.5-flash", endpoint: "/v1beta/openai/chat/completions" }),
  createModel({ hash: "mock-qwen-max", order: 9, name: "Qwen3 Max", type: "openai", url: "https://dashscope.aliyuncs.com/compatible-mode", modelId: "qwen3-max", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-qwen-plus", order: 10, name: "Qwen Plus", type: "openai", url: "https://dashscope.aliyuncs.com/compatible-mode", modelId: "qwen-plus", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-kimi-k2", order: 11, name: "Kimi K2", type: "openai", url: "https://api.moonshot.cn", modelId: "kimi-k2-0711-preview", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-kimi-128k", order: 12, name: "Moonshot V1 128K", type: "openai", url: "https://api.moonshot.cn", modelId: "moonshot-v1-128k", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-glm-45", order: 13, name: "GLM-4.5", type: "openai", url: "https://open.bigmodel.cn", modelId: "glm-4.5", endpoint: "/api/paas/v4/chat/completions" }),
  createModel({ hash: "mock-glm-air", order: 14, name: "GLM-4.5-Air", type: "openai", url: "https://open.bigmodel.cn", modelId: "glm-4.5-air", endpoint: "/api/paas/v4/chat/completions" }),
  createModel({ hash: "mock-mistral-large", order: 15, name: "Mistral Large", type: "openai", url: "https://api.mistral.ai", modelId: "mistral-large-latest", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-mistral-small", order: 16, name: "Mistral Small", type: "openai", url: "https://api.mistral.ai", modelId: "mistral-small-latest", endpoint: "/v1/chat/completions" }),
];
const initialModels = models.map((model) => ({ ...model }));

const modelPriceMap = new Map<string, ModelPrice>();
const priceKey = (providerUrl: string, modelId: string) => `${providerUrl}${modelId}`;
// A default and a user price (one per currency) so the price table and the
// overview estimate show both kinds beside unpriced calls.
const defaultPriceMap = new Map<string, ModelPrice>();
defaultPriceMap.set(priceKey("https://api.openai.com/v1/responses", "gpt-5.2"), {
  input_per_million: 1.25, output_per_million: 10, cache_read_per_million: 0.125, cache_write_per_million: null, currency: "USD", updated_at_ms: FIXED_NOW, source: "openai",
});
modelPriceMap.set(priceKey("https://api.deepseek.com/v1/chat/completions", "deepseek-chat"), {
  input_per_million: 2, output_per_million: 8, cache_read_per_million: null, cache_write_per_million: null, currency: "CNY", updated_at_ms: FIXED_NOW, source: null,
});
for (const [key, price] of defaultPriceMap) modelPriceMap.set(key, price);
const initialModelPriceMap = new Map(modelPriceMap);

const calls: LlmCall[] = Array.from({ length: 72 }, (_, index) => {
  const model = models[index === 3 ? 4 : index % models.length];
  const failed = index === 7 || index === 19;
  return {
    call_kind: "provider_llm",
    route: "local_byok",
    call_id: `mock-call-${String(index + 1).padStart(3, "0")}`,
    run_id: `mock-run-${Math.floor(index / 3) + 1}`,
    conversation_id: `mock-conversation-${Math.floor(index / 4) + 1}`,
    provider_call_index: index + 1,
    model_hash: model.model_hash,
    provider_type: model.type,
    provider_url: model.type === "anthropic" ? `${model.base_url}/v1/messages` : `${model.base_url}${model.openai_endpoint}`,
    request_type: model.type === "anthropic" ? "anthropic" : "openai-chat",
    request_url: model.type === "anthropic" ? `${model.base_url}/v1/messages` : `${model.base_url}${model.openai_endpoint}`,
    model_id: model.model_id,
    display_name: model.display_name,
    reasoning_effort: index % 2 === 0 ? "high" : null,
    fast: index % 3 === 0,
    status: index === 8 ? "running" : failed ? "failed" : "completed",
    finish_reason: index === 8 || failed ? null : "stop",
    created_at_ms: FIXED_NOW - index * 3 * 60_000,
    ttfb_ms: 210 + index * 13,
    ttfr_ms: 290 + index * 15,
    ttft_ms: 370 + index * 17,
    duration_ms: index === 8 ? null : failed ? 1_210 : 1_420 + index * 71,
    queue_ms: 8 + index % 11,
    input_tokens: 4_800 + index * 337,
    output_tokens: failed ? 0 : 820 + index * 43,
    total_tokens: failed ? 4_800 + index * 337 : 5_620 + index * 380,
    cache_read_tokens: 3_100 + index * 251,
    cache_write_tokens: 320 + index * 19,
    reasoning_tokens: index % 2 === 0 ? 420 + index * 11 : null,
    message_count: 14 + (index % 8),
    tool_count: 3 + (index % 5),
    launched_tool_count: index % 4,
    run_kind: index % 6 === 2 ? "subagent" : "root",
    subagent_kind: index % 6 === 2 ? "Explore" : null,
    http_status: failed ? 429 : 200,
    request_bytes: 2_400 + index * 137,
    response_bytes: failed ? 0 : 4_200 + index * 211,
    stream_event_count: failed ? 0 : 18 + (index % 7),
    error_kind: failed ? "rate_limit" : null,
    error_message: failed ? "Mock provider rate limit" : null,
  };
});

calls.push({
  call_kind: "cursor_official",
  route: "cursor_official",
  call_id: "cursor:official-request-1",
  run_id: "official-request-1",
  conversation_id: "mock-conversation-official",
  provider_call_index: 0,
  model_hash: null,
  provider_type: "cursor-official",
  provider_url: "https://api2.cursor.sh",
  request_type: "cursor-run-sse",
  request_url: "https://api2.cursor.sh/agent.v1.AgentService/RunSSE",
  model_id: "default",
  display_name: "Cursor Auto",
  reasoning_effort: null,
  fast: null,
  status: "completed",
  finish_reason: null,
  created_at_ms: FIXED_NOW - 45_000,
  ttfb_ms: 420,
  ttfr_ms: null,
  ttft_ms: null,
  duration_ms: 2_450,
  queue_ms: null,
  request_bytes: 812,
  response_bytes: 16_384,
  stream_event_count: 36,
  input_tokens: null,
  output_tokens: null,
  total_tokens: null,
  cache_read_tokens: null,
  cache_write_tokens: null,
  reasoning_tokens: null,
  message_count: 0,
  tool_count: 0,
  launched_tool_count: null,
  run_kind: null,
  subagent_kind: null,
  http_status: 200,
  error_kind: null,
  error_message: null,
});
const initialCalls = calls.map((call) => ({ ...call }));

let harnessStatus: CursorHarnessStatus = {
  platform: "macos",
  ca: "ready",
  configured_models: models.length,
  enabled_models: models.length,
  integration: "enabled",
  settings_applied: true,
  proxy_url: "http://127.0.0.1:54321",
  ca_install_command: null,
  daemon_guard_enabled: false,
  agent_host: {
    state: "monitoring",
    plan: "allow_daemon",
    endpoints: ["/tmp/agent-host-daemon.sock"],
    roots: ["/Users/demo/.grok/agent-host-daemon"],
    missing_roots: [],
    last_error: null,
    stale_daemon_http2: false,
    stale_daemon_pid: null,
    stale_daemon_reason: null,
    stop_phase: "idle",
    stop_started_at: null,
    stop_attempt: 0,
    last_stop: null,
  },
};
const initialHarnessStatus = JSON.parse(JSON.stringify(harnessStatus)) as CursorHarnessStatus;

function setting<T>(path: string, initial: T) {
  let value = initial;
  return { get: () => value, routes: {
    [`GET /settings/${path}`]: () => value,
    [`PUT /settings/${path}`]: ({body}) => (value = body as T),
  } satisfies DemoRoutes };
}

function matchCallFilters(list: LlmCall[], query: URLSearchParams) {
  const word = (key: string) => (query.get(key) ?? "").toLowerCase().trim();
  const q = word("q"), status = word("status"), model = word("model"), kind = word("error_kind");
  const conv = (query.get("conversation_id") ?? "").trim();
  const agent = (query.get("agent") ?? "").trim();
  return list.filter(c => (!q || [c.call_id,c.conversation_id,c.run_id,c.display_name,c.model_id,c.error_message].some(v=>v?.toLowerCase().includes(q)))
    && (!model || [c.model_hash,c.model_id,c.display_name].some(v=>v?.toLowerCase().includes(model)))
    && (!conv || c.conversation_id === conv)
    && (!agent || (agent === "subagent" ? c.run_kind === "subagent" : (c.run_kind === "subagent" ? `subagent:${c.subagent_kind ?? ""}` : c.run_kind ?? "unknown") === agent))
    && (!kind || c.error_kind === kind)
    && (!status || status === "all" || (status === "success" ? c.status === "completed"
      : status === "failed" ? ["error","failed","cancelled","interrupted"].includes(c.status)
      : status === "error" ? ["error","failed"].includes(c.status) : c.status === status))
    && c.created_at_ms >= Number(query.get("from_ms") ?? 0)
    && c.created_at_ms <= Number(query.get("to_ms") ?? Infinity));
}

function filteredCalls(query: URLSearchParams) {
  const offset = Math.max(0, Number(query.get("offset")) || 0), limit = Math.max(0, Number(query.get("limit") ?? 50));
  return matchCallFilters(calls, query)
    .sort((a, b) => b.created_at_ms - a.created_at_ms)
    .slice(offset, offset+limit);
}

function callSummaryDemo(query: URLSearchParams) {
  const from = Number(query.get("from_ms") ?? 0), to = Number(query.get("to_ms") ?? Infinity);
  const inTime = calls.filter(c => c.created_at_ms >= from && c.created_at_ms <= to).sort((a, b) => b.created_at_ms - a.created_at_ms);
  const matched = matchCallFilters(calls, query).sort((a, b) => b.created_at_ms - a.created_at_ms);
  const med = (vals: number[]) => {
    if (!vals.length) return null;
    const s = [...vals].sort((a, b) => a - b);
    const m = Math.floor(s.length / 2);
    return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
  };
  let read = 0, write = 0, fresh = 0, totalInput = 0, output = 0, hits = 0, reported = 0, failed = 0, tools = 0;
  let hasToolCount = false;
  const ttfts: number[] = [], durs: number[] = [], speeds: number[] = [];
  const points: Array<{ created_at_ms: number; display_name: string; read: number; input: number; write: number; total_input: number }> = [];
  for (const c of matched) {
    if (["failed","error","cancelled","interrupted"].includes(c.status)) failed++;
    if (c.ttft_ms != null) ttfts.push(c.ttft_ms);
    if (c.duration_ms != null) durs.push(c.duration_ms);
    if (c.status !== "running" && c.output_tokens != null && c.duration_ms != null && c.ttft_ms != null && c.duration_ms > c.ttft_ms) {
      speeds.push(c.output_tokens * 1000 / (c.duration_ms - c.ttft_ms));
    }
    output += c.output_tokens ?? 0;
    if (c.launched_tool_count != null) {
      hasToolCount = true;
      tools += c.launched_tool_count;
    }
    const tokens = callTokens(c);
    if (c.cache_read_tokens != null) {
      reported++;
      if (tokens.read > 0) hits++;
      if (tokens.totalInput !== null) {
        read += tokens.read; write += tokens.write; fresh += tokens.input ?? 0; totalInput += tokens.totalInput;
      }
    }
    if (tokens.totalInput !== null) {
      points.push({ created_at_ms: c.created_at_ms, display_name: c.display_name, read: tokens.read, input: tokens.input ?? 0, write: tokens.write, total_input: tokens.totalInput });
    }
  }
  const byModel = new Map<string, { model_id: string; display_name: string; calls: number }>();
  const byConv = new Map<string, { conversation_id: string; calls: number; last_created_at_ms: number }>();
  const byAgent = new Map<string, { value: string; run_kind: string | null; subagent_kind: string | null; calls: number }>();
  for (const c of inTime) {
    const m = byModel.get(c.model_id) ?? { model_id: c.model_id, display_name: c.display_name, calls: 0 };
    m.calls++; byModel.set(c.model_id, m);
    if (c.conversation_id) {
      const cv = byConv.get(c.conversation_id) ?? { conversation_id: c.conversation_id, calls: 0, last_created_at_ms: c.created_at_ms };
      cv.calls++; cv.last_created_at_ms = Math.max(cv.last_created_at_ms, c.created_at_ms); byConv.set(c.conversation_id, cv);
    }
    const ak = c.run_kind === "subagent" ? `subagent:${c.subagent_kind ?? ""}` : c.run_kind ?? "unknown";
    const ag = byAgent.get(ak) ?? { value: ak, run_kind: c.run_kind, subagent_kind: c.subagent_kind, calls: 0 };
    ag.calls++; byAgent.set(ak, ag);
  }
  const recentPoints = points.slice(0, 200).reverse();
  return {
    total_calls: matched.length, failed_calls: failed, cache_reported_calls: reported, cache_hit_calls: hits,
    cache_read_tokens: read, cache_write_tokens: write, fresh_input_tokens: fresh, total_input_tokens: totalInput, output_tokens: output,
    ttft_p50_ms: med(ttfts), duration_p50_ms: med(durs), output_speed_p50: med(speeds), launched_tool_calls: hasToolCount ? tools : null,
    latest_context_tokens: points[0]?.total_input ?? null, peak_context_tokens: points.length ? Math.max(...points.map(p => p.total_input)) : null,
    points_total: points.length, points: recentPoints,
    models: [...byModel.values()], conversations: [...byConv.values()],
    agents: [...byAgent.values()].sort((a, b) => b.calls - a.calls || (a.value < b.value ? -1 : a.value > b.value ? 1 : 0)),
  };
}

export function installDemoApi() {
  calls.splice(0, calls.length, ...initialCalls.map((call) => ({ ...call })));
  models.splice(0, models.length, ...initialModels.map((model) => ({ ...model })));
  modelPriceMap.clear();
  for (const [key, price] of initialModelPriceMap) modelPriceMap.set(key, { ...price });
  harnessStatus = JSON.parse(JSON.stringify(initialHarnessStatus)) as CursorHarnessStatus;
  const desktop = setting<DesktopSettings>("desktop", {silent_start:false,show_dock_icon:true,language:""});
  const commit = { mode:"model", model_id:"mock-claude-sonnet", prompt:"", prompt_locale:"zh-CN", default_prompt:"Summarize the staged diff as a Conventional Commit message." };
  let local: LocalRunSettingsView = {auto_allow_ssh_hosts:[],known_ssh_hosts:["demo-host"]};
  let proxy: ProxySettings = {mode:"default",address:"",auth_enabled:false,username:"",has_password:false};
  let storage: StatisticsStorage = {call_count:calls.length};
  let preferred:string[]=[];
  const allModels = () => {
    const ranks=new Map(preferred.map((hash,i)=>[hash,i]));
    return [...models].sort((a,b)=>(ranks.get(a.model_hash) ?? Infinity)-(ranks.get(b.model_hash) ?? Infinity) || a.sort_order-b.sort_order);
  };
  const reorder = (ids: string[]) => {
    const all = allModels();
    const order = [...new Set([...ids,...all.map(m=>m.model_hash)])];
    preferred=order;
    for (const m of models) m.sort_order = order.indexOf(m.model_hash)+1;
    models.sort((a,b)=>a.sort_order-b.sort_order);
    return order;
  };
  const price = (c:LlmCall) => modelPriceMap.get(priceKey(c.provider_url,c.model_id));
  const cost = (id:string) => {
    const rows = calls.filter(c=>c.conversation_id===id)
    if (!rows.length) fail(404,t("暂无调用记录"));
    return conversationCost(id,rows,price);
  };
  const findCall = (id:string) => calls.find(c=>c.call_id===id) ?? fail(404,t("暂无调用记录"));
  const setModel = (input:ModelInput, prev?:Model) => {
    // Demo responses, like GET /models, never echo credential input fields.
    const {api_key: _key,custom_headers: _headers,...safe} = input;
    const model = {...safe, model_hash:prev?.model_hash ?? crypto.randomUUID(), created_at_ms:prev?.created_at_ms ?? Date.now(),updated_at_ms:Date.now()};
    if (prev) Object.assign(prev,model); else models.push(model);
    return model;
  };
  installRoutes({
    ...desktop.routes,
    ...setting<PortSettings>("ports",{proxy_port:0,service_port:0}).routes,
    ...setting<RetentionSettings>("storage/retention",{policy:"90_days",custom_days:90}).routes,
    ...setting<VisionSettings>("vision",{mode:"cursor"}).routes, ...setting<TabSettings>("tab",{mode:"public",address:""}).routes,
    "GET /models": allModels,
    "POST /models": ({body}) => (body as {models:ModelInput[]}).models.map(m=>setModel(m)),
    "PUT /models/order": ({body}) => { reorder((body as {model_hashes:string[]}).model_hashes); return allModels(); },
    "PUT /models/:id": ({args:[id],body}) => setModel(body as ModelInput,models.find(m=>m.model_hash===id) ?? fail(404,t("暂无数据"))),
    "DELETE /models/:id": ({args:[id]}) => { const index=models.findIndex(m=>m.model_hash===id); if(index<0) fail(404,t("暂无数据")); models.splice(index,1); },
    "POST /models/discover": () => ({models:models.map(m=>m.model_id)}),
    "POST /models/:hash/test/:test": () => ({
      duration_ms: 1284,
      first_valid_response_ms: 418,
      output_tokens: 42,
      tokens_per_second: 38.6,
      tokens_estimated: false,
      output: "Demo OK",
    }),
    "DELETE /models/:hash/test/:test": () => undefined,
    "GET /llm-calls": ({query}) => filteredCalls(query),
    "GET /llm-calls/summary": ({query}) => callSummaryDemo(query),
    "GET /llm-calls/:id/flame": ({args:[id]}) => callFlame(findCall(id)),
    "GET /conversations/:id/cost": ({args:[id]}) => cost(id),
    "GET /snapshot": () => snapshot(Date.now(),allModels(),calls,FIXED_NOW-26*3600000),
    "GET /overview": ({query}) => createOverview(query),
    "GET /harness/cursor/status": () => harnessStatus,
    "POST /harness/cursor/ca/initialize": () => harnessStatus,
    "PUT /harness/cursor/enabled": ({body}) => { const {enabled}=body as {enabled:boolean}; return harnessStatus={...harnessStatus,integration:enabled?"enabled":"disabled",settings_applied:enabled,proxy_url:enabled?"http://127.0.0.1:54321":null}; },
    "PUT /harness/cursor/daemon-guard": ({body}) => {
      const {enabled}=body as {enabled:boolean};
      const current=harnessStatus.agent_host;
      return harnessStatus={...harnessStatus,daemon_guard_enabled:enabled,agent_host:current?{...current,state:enabled?"active":"monitoring",plan:enabled?"in_process_only":"allow_daemon",roots:enabled?["/Users/demo/.grok/agent-host-daemon"]:[]}:null};
    },
    "GET /settings/local-run": () => local,
    "PUT /settings/local-run": ({body}) => local={...local,auto_allow_ssh_hosts:(body as LocalRunSettingsView).auto_allow_ssh_hosts},
    "GET /settings/proxy": () => proxy,
    "PUT /settings/proxy": ({body}) => {
      const {mode,address,username,auth_enabled,password}=body as ProxySettings & {password?:string};
      return proxy={mode,address,username,auth_enabled,has_password:password===undefined?proxy.has_password:Boolean(password)};
    },
    "GET /settings/commit": () => commit,
    "PUT /settings/commit": ({body}) => Object.assign(commit,body),
    "PUT /settings/desktop/language": ({body}) => Object.assign(desktop.get(),body),
    "GET /settings/storage/statistics": () => storage,
    "DELETE /settings/storage/statistics": ({body}) => {
      if ((body as {scope?:string} | undefined)?.scope !== "all") fail(400, t("清理全部统计数据需要明确范围"));
      calls.length=0; storage={call_count:0}; return storage;
    },
    "POST /settings/storage/compact": () => ({bytes_before:143000000,bytes_after:128600000}),
    "GET /model-prices": modelPriceEntries,
    "PUT /model-prices": ({body}) => {
      const {provider_url,model_id,...input}=body as ModelPriceInput;
      const value: ModelPrice={...input,cache_read_per_million:input.cache_read_per_million ?? null,cache_write_per_million:input.cache_write_per_million ?? null,updated_at_ms:Date.now(),source:null};
      modelPriceMap.set(priceKey(provider_url,model_id),value);return value;
    },
    "DELETE /model-prices": ({body}) => {
      const p=body as ModelPriceInput, key=priceKey(p.provider_url,p.model_id), fallback=defaultPriceMap.get(key);
      if(fallback) modelPriceMap.set(key,fallback);else modelPriceMap.delete(key);
    },
  });
}

function createModel({ hash, order, name, type, url, modelId, endpoint = "/v1/responses" }: {
  hash: string;
  order: number;
  name: string;
  type: Model["type"];
  url: string;
  modelId: string;
  endpoint?: string;
}): Model {
  return {
    model_hash: hash,
    supports_images: true,
    sort_order: order,
    display_name: name,
    group_name: null,
    type,
    base_url: url,
    use_full_url: false,
    tooltip_data: `${name} Mock 通道`,
    model_id: modelId,
    reasoning_effort: type === "openai" ? "high" : null,
    openai_endpoint: type === "openai" ? endpoint : "",
    openai_extra_params_enabled: false,
    openai_extra_params: {},
    custom_headers_enabled: false,
    anthropic_extra_params_enabled: false,
    anthropic_extra_params: {},
    context_window_tokens: 200_000,
    max_completion_tokens: type === "openai" ? 32_000 : null,
    anthropic_max_tokens: type === "anthropic" ? 32_000 : null,
    anthropic_thinking_effort: type === "anthropic" ? "high" : null,
    thinking_budget_tokens: null,
    created_at_ms: FIXED_NOW - order * 86_400_000,
    updated_at_ms: FIXED_NOW,
  };
}

function channelName(call: LlmCall): string {
  const model = models.find((candidate) => candidate.model_hash === call.model_hash);
  if (model?.group_name?.trim()) return model.group_name.trim();
  try {
    return new URL(call.provider_url).hostname;
  } catch {
    return call.provider_url.replace(/^[a-z]+:\/\//, "").split("/")[0] || call.provider_url;
  }
}

function modelPriceEntries(): ModelPriceEntry[] {
  const latest = new Map<string, { call: LlmCall; ms: number }>();
  for (const call of calls.filter((call) => call.call_kind === "provider_llm")) {
    const key = `${call.provider_url}${call.model_id}`;
    const current = latest.get(key);
    if (!current || call.created_at_ms > current.ms) latest.set(key, { call, ms: call.created_at_ms });
  }
  return [...latest.values()]
    .sort((a, b) => b.ms - a.ms)
    .map(({ call }) => {
      const key = `${call.provider_url}${call.model_id}`;
      return {
        provider_url: call.provider_url,
        model_id: call.model_id,
        channel_name: channelName(call),
        last_call_ms: call.created_at_ms,
        price: modelPriceMap.get(key) ?? null,
      };
    });
}

// Mirrors the server: priced calls sum per currency with fresh input for the
// provider's usage shape, and every call without a price is counted.
function demoCosts() {
  const totals = new Map<string, number>();
  let unpriced = 0;
  for (const call of calls.filter((call) => call.call_kind === "provider_llm")) {
    const price = modelPriceMap.get(priceKey(call.provider_url, call.model_id));
    if (!price) {
      unpriced += 1;
      continue;
    }
    const amount = estimatedCost(call, price)!;
    totals.set(price.currency, (totals.get(price.currency) ?? 0) + amount);
  }
  return {
    costs: [...totals].map(([currency, amount]) => ({ currency, amount })),
    unpriced_calls: unpriced,
  };
}

function createOverview(params: URLSearchParams): Overview {
  const start = Number(params.get("start_ms"));
  const end = Number(params.get("end_ms"));
  const duration = Number.isFinite(start) && Number.isFinite(end) && end > start ? end - start : 365 * 86_400_000;
  const granularity = duration <= 2 * 60 * 60_000 ? "minute" : duration <= 2 * 86_400_000 ? "hour" : "day";
  const step = granularity === "minute" ? 60_000 : granularity === "hour" ? 3_600_000 : 86_400_000;
  const count = granularity === "minute" ? Math.min(60, Math.max(10, Math.ceil(duration / step))) : granularity === "hour" ? Math.min(24, Math.max(8, Math.ceil(duration / step))) : Math.min(365, Math.max(7, Math.ceil(duration / step)));
  if (calls.length === 0) {
    const endMs = Number.isFinite(end) && end > 0 ? end : FIXED_NOW;
    return {
      metrics: {
        llm_calls: 0, successful_calls: 0, failed_calls: 0,
        token_usage: 0, prompt_tokens: 0, input_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, output_tokens: 0,
        costs: [], unpriced_calls: 0, avg_ttft_ms: null, output_tokens_per_second: null,
      },
      granularity,
      series: Array.from({ length: count }, (_, index) => ({
        bucket_start_ms: endMs - (count - index) * step,
        input_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, output_tokens: 0,
        calls: 0, failed_calls: 0, avg_ttft_ms: null, output_tokens_per_second: null, costs: [],
      })),
    };
  }
  const { costs, unpriced_calls } = demoCosts();
  const series = createSeries(count, step, Number.isFinite(end) && end > 0 ? end : FIXED_NOW, costs);
  const totals = series.reduce((sum, bucket) => ({
    input: sum.input + bucket.input_tokens,
    cacheRead: sum.cacheRead + bucket.cache_read_tokens,
    cacheWrite: sum.cacheWrite + bucket.cache_write_tokens,
    output: sum.output + bucket.output_tokens,
    calls: sum.calls + bucket.calls,
    failed: sum.failed + bucket.failed_calls,
  }), { input: 0, cacheRead: 0, cacheWrite: 0, output: 0, calls: 0, failed: 0 });
  const timed = series.filter((bucket) => bucket.calls > 0);
  const mean = (values: number[]) => values.length > 0 ? values.reduce((sum, value) => sum + value, 0) / values.length : null;

  return {
    metrics: {
      llm_calls: totals.calls,
      successful_calls: totals.calls - totals.failed,
      failed_calls: totals.failed,
      token_usage: totals.input + totals.cacheRead + totals.cacheWrite + totals.output,
      prompt_tokens: totals.input + totals.cacheRead + totals.cacheWrite,
      input_tokens: totals.input,
      cache_read_tokens: totals.cacheRead,
      cache_write_tokens: totals.cacheWrite,
      output_tokens: totals.output,
      costs,
      unpriced_calls,
      avg_ttft_ms: mean(timed.flatMap((bucket) => bucket.avg_ttft_ms ?? [])),
      output_tokens_per_second: mean(timed.flatMap((bucket) => bucket.output_tokens_per_second ?? [])),
    },
    granularity,
    series,
  };
}

function createSeries(count: number, step: number, end: number, costs: { currency: string; amount: number }[]): OverviewBucket[] {
  const waves = Array.from({ length: count }, (_, index) => 0.72 + ((index * 17) % 31) / 50);
  const waveTotal = waves.reduce((sum, wave) => sum + wave, 0);
  return waves.map((wave, index) => {
    const calls = Math.max(1, Math.round(5.4 * wave));
    return {
      bucket_start_ms: end - (count - index) * step,
      // input : cache_read = 1 : 99，使默认口径缓存命中率恰为 99%
      input_tokens: Math.round(800 * wave),
      cache_read_tokens: Math.round(79_200 * wave),
      cache_write_tokens: Math.round(7_500 * wave),
      output_tokens: Math.round(12_500 * wave),
      calls,
      failed_calls: index % 9 === 4 ? 1 : 0,
      avg_ttft_ms: Math.round(620 + ((index * 37) % 23) * 18),
      output_tokens_per_second: 48 + ((index * 13) % 17) * 1.6,
      costs: costs.map((cost) => ({ currency: cost.currency, amount: cost.amount * wave / waveTotal })),
    };
  });
}
