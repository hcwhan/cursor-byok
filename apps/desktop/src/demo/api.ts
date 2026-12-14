import type {
  CallDetail, PortSettings, DiagnosticPack, ModelInput, RelaySettings, LocalRunSettingsView, MagpieCustomize, AcpCustomize,
  CursorHarnessStatus,
  DesktopSettings,
  ExternalApiSettings,
  LlmCall,
  MagpieCatalog,
  AcpCatalog,
  PiCatalog,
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
  WorkspaceExtensionStatus,
} from "../shared/api";

import { fail, installRoutes, type DemoRoutes } from "./router.ts";
import { callFlame, conversationCost, estimatedCost, responseChunks, snapshot } from "./diagnostics.ts";
import { providerControls } from "./providerControls.ts";
import { createPiDemo } from "./pi.ts";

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

const magpieModels: MagpieCatalog["models"] = [
  { id: "anthropic/claude-sonnet-4.5", magpie_label: "Claude Sonnet 4.5", context_window: 200_000, reasoning: true, modalities: { input: ["text", "image"] } },
  { id: "anthropic/claude-haiku-4.5", magpie_label: "Claude Haiku 4.5", context_window: 200_000, reasoning: true, modalities: { input: ["text", "image"] } },
  { id: "openai/gpt-5.2", magpie_label: "GPT-5.2", context_window: 400_000, reasoning: true, modalities: { input: ["text", "image"] } },
  { id: "openai/gpt-5.2-mini", magpie_label: "GPT-5.2 mini", context_window: 400_000, reasoning: true, modalities: { input: ["text"] } },
  { id: "google/gemini-2.5-pro", magpie_label: "Gemini 2.5 Pro", context_window: 1_048_576, reasoning: true, modalities: { input: ["text", "image"] } },
  { id: "deepseek/deepseek-v3.2", magpie_label: "DeepSeek V3.2", context_window: 128_000, reasoning: false, modalities: { input: ["text"] } },
];
const acpModels: AcpCatalog["models"] = [
  { id: "gemini-3-pro", name: "Gemini 3 Pro", efforts: ["low", "high"], context_window: 1_000_000, supports_images: true },
  { id: "gemini-3-flash", name: "Gemini 3 Flash", efforts: [], context_window: 1_000_000, supports_images: true },
  { id: "claude-sonnet-4.5", name: "Claude Sonnet 4.5", efforts: ["low", "medium", "high"], context_window: 200_000, supports_images: true },
];
let remoteEnabled = false;
let magpie: MagpieCatalog | null = null;
let acp: AcpCatalog | null = null;
let workspaceExtension: WorkspaceExtensionStatus = { state: "missing", installed_version: null, expected_version: "1.1.0", cursor_cli: true };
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

function magpieCursorModels(): Model[] {
  if (!magpie) return [];
  const disabled = magpie.disabled;
  return magpie.models.filter(model => !disabled.includes(model.id)).map((model, index) => ({
    ...createModel({ hash: `magpie-${model.id}`, order: 100 + index, name: magpie!.aliases[model.id] || model.magpie_label || model.id, type: "openai", url: `http://127.0.0.1:${magpie!.port}`, modelId: model.id }),
    group_name: magpie!.group_name || "Magpie",
    gateway_capabilities: { thinking: Boolean(model.reasoning), efforts: model.reasoning ? ["low", "medium", "high"] : [] },
  }));
}

function acpCursorModels(): Model[] {
  if (!acp) return [];
  const disabled = acp.disabled;
  return acp.models.filter(model => !disabled.includes(model.id)).map((model, index) => ({
    ...createModel({ hash: `acp-${model.id}`, order: 200 + index, name: acp!.aliases[model.id] || model.name || model.id, type: "openai", url: "acp://antigravity", modelId: model.id }),
    group_name: acp!.group_name?.trim() || "Antigravity",
    gateway_capabilities: { thinking: model.efforts.length > 0, efforts: model.efforts },
  }));
}

function piCursorModels(catalog: PiCatalog | null): Model[] {
  if (!catalog) return [];
  return catalog.models.filter(model => !catalog.disabled.includes(model.id)).map((model, index) => ({
    ...createModel({ hash: `pi-${model.id}`, order: 300 + index, name: catalog.aliases[model.id] || model.name || model.id, type: "openai", url: "pi://google-ai-ultra", modelId: model.id }),
    group_name: catalog.group_name?.trim() || "Google AI Ultra (Pi)",
    supports_images: model.supports_images,
    context_window_tokens: model.context_window ?? null,
    gateway_capabilities: { thinking: model.efforts.length > 0, efforts: model.efforts },
  }));
}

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
    finish_reason: failed ? null : "stop",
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
    error_kind: failed ? "rate_limit" : null,
    error_message: failed ? "Mock provider rate limit" : null,
    detailed: index % 3 !== 1,
  };
});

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
  return matchCallFilters(calls, query).slice(offset, offset+limit);
}

function callSummaryDemo(query: URLSearchParams) {
  const from = Number(query.get("from_ms") ?? 0), to = Number(query.get("to_ms") ?? Infinity);
  const inTime = calls.filter(c => c.created_at_ms >= from && c.created_at_ms <= to);
  const matched = matchCallFilters(calls, query);
  const med = (vals: number[]) => {
    if (!vals.length) return null;
    const s = [...vals].sort((a, b) => a - b);
    const m = Math.floor(s.length / 2);
    return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
  };
  let read = 0, write = 0, fresh = 0, totalInput = 0, output = 0, hits = 0, reported = 0, failed = 0, tools = 0;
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
    tools += c.launched_tool_count ?? 0;
    const r = c.cache_read_tokens ?? 0, w = c.cache_write_tokens ?? 0, inp = c.input_tokens ?? 0;
    const tot = c.request_type === "anthropic" || c.request_type === "acp" ? inp + r + w : Math.max(inp, r + w);
    const f = Math.max(0, tot - r - w);
    if (c.cache_read_tokens != null) {
      reported++;
      if (r > 0) hits++;
      read += r; write += w; fresh += f; totalInput += tot;
    }
    points.push({ created_at_ms: c.created_at_ms, display_name: c.display_name, read: r, input: f, write: w, total_input: tot });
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
    ttft_p50_ms: med(ttfts), duration_p50_ms: med(durs), output_speed_p50: med(speeds), launched_tool_calls: matched.length ? tools : null,
    latest_context_tokens: points[0]?.total_input ?? null, peak_context_tokens: points.length ? Math.max(...points.map(p => p.total_input)) : null,
    points_total: points.length, points: recentPoints,
    models: [...byModel.values()], conversations: [...byConv.values()], agents: [...byAgent.values()],
  };
}

export function installDemoApi() {
  const pi = createPiDemo();
  const observability = setting("observability", { detailed:true });
  const minimal = setting("minimal-mode", { enabled:false });
  const warmup = setting("cache-warmup", { enabled:false });
  const semantic = setting("semantic-search", { enabled:true });
  const external = setting<ExternalApiSettings>("external-api", {enabled:false,api_key:""});
  const desktop = setting<DesktopSettings>("desktop", {silent_start:false,show_dock_icon:true,language:""});
  const commit = { mode:"model", model_id:"mock-claude-sonnet", prompt:"", prompt_locale:"zh-CN", default_prompt:"Summarize the staged diff as a Conventional Commit message." };
  let local: LocalRunSettingsView = {auto_allow_ssh_hosts:[],known_ssh_hosts:["demo-host"]};
  let proxy: ProxySettings = {mode:"default",address:"",auth_enabled:false,username:"",has_password:false};
  let relay: RelaySettings = {address:"",token:""};
  const remote = () => ({enabled:remoteEnabled,cloudflared:true,cursor:true,devices:[],relay,public_relay:"https://relay.example.invalid",error:null});
  let storage: StatisticsStorage = {call_count:calls.length,trace_count:calls.length};
  let preferred:string[]=[];
  const allModels = () => {
    const all=[...models,...magpieCursorModels(),...acpCursorModels(),...piCursorModels(pi.catalog())];
    const ranks=new Map(preferred.map((hash,i)=>[hash,i]));
    return all.sort((a,b)=>(ranks.get(a.model_hash) ?? Infinity)-(ranks.get(b.model_hash) ?? Infinity) || a.sort_order-b.sort_order);
  };
  const reorder = (ids: string[]) => {
    const all = allModels();
    const order = [...new Set([...ids,...all.map(m=>m.model_hash)])];
    preferred=order;
    for (const m of models) m.sort_order = order.indexOf(m.model_hash)+1;
    models.sort((a,b)=>a.sort_order-b.sort_order);
    return order;
  };
  const controls = providerControls(allModels,reorder);
  const price = (c:LlmCall) => modelPriceMap.get(priceKey(c.provider_url,c.model_id));
  const cost = (id:string) => {
    const rows = calls.filter(c=>c.conversation_id===id);
    if (!rows.length) fail(404,t("暂无调用记录"));
    return conversationCost(id,rows,price);
  };
  const findCall = (id:string) => calls.find(c=>c.call_id===id) ?? fail(404,t("暂无调用记录"));
  const patchMap = <T,>(before:Record<string,T>, changes?:Record<string,T|null>) => {
    const next = {...before};
    for (const [key,value] of Object.entries(changes ?? {})) {
      if (value) next[key]=value; else delete next[key];
    }
    return next;
  };
  const setModel = (input:ModelInput, prev?:Model) => {
    // Demo responses, like GET /models, never echo credential input fields.
    const {api_key: _key,custom_headers: _headers,...safe} = input;
    const model = {...safe, model_hash:prev?.model_hash ?? crypto.randomUUID(), created_at_ms:prev?.created_at_ms ?? Date.now(),updated_at_ms:Date.now()};
    if (prev) Object.assign(prev,model); else models.push(model);
    return model;
  };
  installRoutes({
    ...pi.routes, ...controls.routes, ...observability.routes,...minimal.routes,...warmup.routes,...semantic.routes,...desktop.routes,
    ...setting<PortSettings>("ports",{proxy_port:0,service_port:0,inference_port:0}).routes,
    ...setting<RetentionSettings>("storage/retention",{policy:"90_days",custom_days:90}).routes,
    ...setting<VisionSettings>("vision",{mode:"cursor"}).routes, ...setting<TabSettings>("tab",{mode:"public",address:""}).routes,
    "GET /browser-devtools": () => ({connected:true}),
    "GET /plugins/runtime": () => ({state:"ready",version:"demo",target:null,phase:null,downloaded_bytes:0,total_bytes:null,error:null}),
    "GET /plugins": () => [],
    "GET /models": allModels,
    "POST /models": ({body}) => (body as {models:ModelInput[]}).models.map(m=>setModel(m)),
    "PUT /models/order": ({body}) => { reorder((body as {model_hashes:string[]}).model_hashes); return allModels(); },
    "PUT /models/:id": ({args:[id],body}) => setModel(body as ModelInput,models.find(m=>m.model_hash===id) ?? fail(404,t("暂无数据"))),
    "DELETE /models/:id": ({args:[id]}) => { const index=models.findIndex(m=>m.model_hash===id); if(index<0) fail(404,t("暂无数据")); models.splice(index,1); },
    "POST /models/discover": () => ({models:models.map(m=>m.model_id)}),
    "GET /models/import-v0049": () => ({source:"demo",total:0,new_models:0,existing_models:0,models:[]}),
    "POST /models/import-v0049": () => ({imported:0,skipped:0,total:0}),
    "POST /models/:hash/test/:test": ({args:[hash]}) => controls.test(hash),
    "DELETE /models/:hash/test/:test": () => undefined,
    "GET /providers/magpie": () => magpie,
    "POST /providers/magpie": () => { magpie ??= {port:18642,models:magpieModels,disabled:["openai/gpt-5.2-mini","deepseek/deepseek-v3.2"],aliases:{},protocols:{},group_name:null,image_model:null}; },
    "DELETE /providers/magpie": () => { magpie=null; },
    "PUT /providers/magpie/selection": ({body}) => { if(magpie) magpie.disabled=magpie.models.map(m=>m.id).filter(id=>!(body as string[]).includes(id)); },
    "PUT /providers/magpie/customize": ({body}) => {
      const p=body as MagpieCustomize;
      if (magpie) magpie={...magpie,...p,aliases:patchMap(magpie.aliases,p.aliases),protocols:patchMap(magpie.protocols,p.protocols)};
      return magpie;
    },
    "GET /providers/acp": () => acp,
    "POST /providers/acp": ({body}) => { acp={models:acpModels,aliases:{},disabled:["gemini-3-flash"],native_agent:true,...acp,binary_path:(body as AcpCustomize)?.binary_path ?? null}; },
    "DELETE /providers/acp": () => { acp=null; },
    "PUT /providers/acp/selection": ({body}) => { if(acp) acp.disabled=acp.models.map(m=>m.id).filter(id=>!(body as string[]).includes(id)); },
    "PUT /providers/acp/customize": ({body}) => {
      const p=body as AcpCustomize;
      if(acp) acp={...acp,...p,aliases:patchMap(acp.aliases,p.aliases)};
      return acp;
    },
    "GET /llm-calls": ({query}) => filteredCalls(query),
    "GET /llm-calls/summary": ({query}) => callSummaryDemo(query),
    "GET /llm-calls/:id": ({args:[id]}) => createCallDetail(findCall(id)),
    "GET /llm-calls/:id/diagnostic": ({args:[id]}) => createCallDetail(findCall(id)),
    "GET /llm-calls/:id/flame": ({args:[id]}) => callFlame(findCall(id)),
    "GET /conversations/:id/cost": ({args:[id]}) => cost(id),
    "GET /conversations/:id/diagnostic-pack": ({args:[id]}) => {
      const summary = cost(id);
      const pack: DiagnosticPack = {version:"1.2.0",exported_at_ms:Date.now(),conversation_id:id,cost:summary,
        calls:summary.calls,traces:calls.filter(c=>c.conversation_id===id && c.detailed).map(c=>({
          call_id:c.call_id,request_id:"trace-"+c.call_id,status:c.status,events:callFlame(c).chunks
        })),redacted:true};
      return Response.json(pack,{headers:{"Content-Disposition":`attachment; filename="diagnostic-${id.replace(/[^\w-]/g,"_")}.json"`}});
    },
    "GET /snapshot": () => snapshot(Date.now(),allModels(),calls,controls.rules().rules,controls.presets,{
      detailed_logging:observability.get().detailed,semantic_search:semantic.get().enabled,cache_warmup:warmup.get().enabled,
      minimal_mode:minimal.get().enabled,external_api:external.get().enabled},remoteEnabled,FIXED_NOW-26*3600000),
    "GET /overview": ({query}) => createOverview(query),
    "GET /harness/cursor/status": () => harnessStatus,
    "POST /harness/cursor/ca/initialize": () => harnessStatus,
    "PUT /harness/cursor/enabled": ({body}) => { const {enabled}=body as {enabled:boolean}; return harnessStatus={...harnessStatus,integration:enabled?"enabled":"disabled",settings_applied:enabled,proxy_url:enabled?"http://127.0.0.1:54321":null}; },
    "PUT /harness/cursor/daemon-guard": ({body}) => {
      const {enabled}=body as {enabled:boolean};
      const current=harnessStatus.agent_host;
      return harnessStatus={...harnessStatus,daemon_guard_enabled:enabled,agent_host:current?{...current,state:enabled?"active":"monitoring",plan:enabled?"in_process_only":"allow_daemon",roots:enabled?["/Users/demo/.grok/agent-host-daemon"]:[]}:null};
    },
    "GET /harness/cursor/workspace-extension/status": () => workspaceExtension,
    "POST /harness/cursor/workspace-extension/install": () => workspaceExtension={...workspaceExtension,state:"current",installed_version:workspaceExtension.expected_version},
    "POST /harness/cursor/workspace-extension/vsix": () => ({saved_to:"Downloads/byok-workspace-symbols.vsix"}),
    "GET /remote": remote,
    "PUT /remote": ({body}) => {remoteEnabled=(body as {enabled:boolean}).enabled;return remote();},
    "PUT /remote/relay": ({body}) => {relay=body as RelaySettings;return remote();},
    "POST /remote/pairing": () => ({ app:{link:"https://example.invalid/demo",svg:'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M1 1h3v3H1zM6 1h3v3H6zM1 6h3v3H1z"/></svg>'}, web:null }),
    "GET /settings/local-run": () => local,
    "PUT /settings/local-run": ({body}) => local={...local,auto_allow_ssh_hosts:(body as LocalRunSettingsView).auto_allow_ssh_hosts},
    "GET /settings/external-api": () => ({...external.get(),base_url:null}),
    "PUT /settings/external-api": ctx => ({...external.routes["PUT /settings/external-api"](ctx),base_url:null}),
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
      if ((body as {scope:string}).scope==="all") {calls.length=0;storage={call_count:0,trace_count:0};}
      else calls.forEach(c=>{c.detailed=false;});
      return storage;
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
    "POST /desktop/open-external-url": ({body}) => {
      const url=new URL((body as {url:string}).url,window.location.href);
      if(url.origin===window.location.origin && url.hash) window.location.hash=url.hash;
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
  if (call.model_hash?.startsWith("magpie-")) return "Magpie";
  if (call.model_hash?.startsWith("acp-")) return "Antigravity";
  try {
    return new URL(call.provider_url).hostname;
  } catch {
    return call.provider_url.replace(/^[a-z]+:\/\//, "").split("/")[0] || call.provider_url;
  }
}

function modelPriceEntries(): ModelPriceEntry[] {
  const latest = new Map<string, { call: LlmCall; ms: number }>();
  for (const call of calls) {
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
  for (const call of calls) {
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

function createCallDetail(call: LlmCall): CallDetail {
  if (!call.detailed) return {call, request:null, response_chunks:[], cursor_trace:null};
  return {
    call,
    request: {
      headers: { "content-type": "application/json" },
      body: { model: call.model_id, stream: true, messages: [{ role: "user", content: "Mock Agent request" }] },
      byte_count: 8_426,
    },
    response_chunks: responseChunks(call),
    cursor_trace: null,
  };
}
