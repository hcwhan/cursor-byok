import { invoke } from "@tauri-apps/api/core";
import type { CommitPromptLocale, Locale } from "../i18n/runtime";

import type { CallFlame, ConversationCost, DiagnosticPack, FaultInput, Faults, PresetInput, Presets, ProviderPreset, Snapshot } from "./moonshot";
export type * from "./moonshot";

export type ModelType = "openai" | "anthropic";

export type MagpieProtocol = "anthropic" | "openai_chat" | "openai_responses";

export interface MagpieCatalog {
  port: number;
  models: {
    id: string;
    magpie_label?: string | null;
    display_name?: string | null;
    context_window?: number | null;
    reasoning?: boolean;
    modalities?: { input: string[] } | null;
    native_endpoints?: string[];
  }[];
  disabled: string[];
  /** Display overrides by gateway model id. */
  aliases: Record<string, string>;
  /** Wire protocol overrides by gateway model id; absent ids follow the gateway's native serving. */
  protocols: Record<string, MagpieProtocol>;
  group_name?: string | null;
  /** The channel's default image model for GenerateImage; none until one is chosen. */
  image_model?: string | null;
}

/** One customize call carries only what changed; an empty alias clears it, a null protocol clears it. */
export interface MagpieCustomize {
  group_name?: string | null;
  aliases?: Record<string, string>;
  protocols?: Record<string, MagpieProtocol | null>;
  /** The default image model; an empty string clears it. */
  image_model?: string;
}

export interface AcpCatalog {
  /** The agy binary the channel spawns; null means autodetect from PATH and install dirs. */
  binary_path?: string | null;
  models: {
    id: string;
    name?: string | null;
    /** Thinking levels the agent offers (`thought_level`); empty when there is no choice. */
    efforts: string[];
    context_window?: number | null;
    supports_images: boolean;
  }[];
  disabled: string[];
  /** Display overrides by agent model id. */
  aliases: Record<string, string>;
  group_name?: string | null;
  /** Local-workspace turns run on the agent's own sessions/tools; off keeps every turn on the proxy. */
  native_agent?: boolean;
}

/** One customize call carries only what changed; an empty alias clears it, an empty path restores autodetect. */
export interface AcpCustomize {
  group_name?: string | null;
  aliases?: Record<string, string>;
  binary_path?: string;
  native_agent?: boolean;
}

export type PiRuntimeState = "uninitialized" | "initializing" | "ready" | "failed" | "unsupported";
export type PiRuntimePhase = "checking" | "downloading" | "verifying" | "installing" | "validating";

export interface PiRuntimeStatus {
  state: PiRuntimeState;
  phase?: PiRuntimePhase | null;
  version: string;
  installed_version?: string | null;
  upgrade_available?: boolean;
  binary_path?: string | null;
  managed_installed: boolean;
  downloaded_bytes: number;
  total_bytes?: number | null;
  error?: string | null;
}

export type PiAuthState = "not_installed" | "logged_out" | "logging_in" | "ready" | "invalid";

export interface PiAuthStatus {
  state: PiAuthState;
  auth_url?: string | null;
  reason?: string | null;
  error?: string | null;
}

export interface PiCatalog {
  binary_path?: string | null;
  models: {
    id: string;
    name?: string | null;
    efforts: string[];
    context_window?: number | null;
    supports_images: boolean;
  }[];
  disabled: string[];
  aliases: Record<string, string>;
  group_name?: string | null;
}

export interface PiCustomize {
  group_name?: string | null;
  aliases?: Record<string, string>;
  binary_path?: string;
}

export interface PiStatus {
  runtime: PiRuntimeStatus;
  auth: PiAuthStatus;
  catalog: PiCatalog | null;
}

export type VisionSettings = { mode: "cursor" } | { mode: "model"; model_id: string } | { mode: "mcp"; url: string; tool: string };

export interface SemanticSearchSettings {
  enabled: boolean;
}

export interface Model {
  supports_images: boolean;
  gateway_capabilities?: { thinking: boolean; efforts: string[] };
  model_hash: string;
  sort_order: number;
  display_name: string;
  group_name: string | null;
  type: ModelType;
  base_url: string;
  use_full_url: boolean;
  tooltip_data: string;
  model_id: string;
  reasoning_effort: string | null;
  openai_endpoint: string;
  openai_extra_params_enabled: boolean;
  openai_extra_params: Record<string, unknown>;
  custom_headers_enabled: boolean;
  anthropic_extra_params_enabled: boolean;
  anthropic_extra_params: Record<string, unknown>;
  context_window_tokens: number | null;
  max_completion_tokens: number | null;
  anthropic_max_tokens: number | null;
  anthropic_thinking_effort: string | null;
  thinking_budget_tokens: number | null;
  created_at_ms: number;
  updated_at_ms: number;
}

export type ModelInput = Omit<Model, "model_hash" | "created_at_ms" | "updated_at_ms" | "gateway_capabilities"> & {
  api_key: string;
  custom_headers: Record<string, string> | null;
};

export interface ModelDiscoveryInput {
  model_hash?: string;
  type: ModelType;
  base_url: string;
  api_key: string;
  custom_headers_enabled: boolean;
  custom_headers: Record<string, string> | null;
}

export interface LegacyModelImportPreviewItem {
  model_hash: string;
  display_name: string;
  model_id: string;
  type: ModelType;
  existing: boolean;
}

export interface LegacyModelImportPreview {
  source: string;
  total: number;
  new_models: number;
  existing_models: number;
  models: LegacyModelImportPreviewItem[];
}

export interface MigrationFile {
  format: string;
  version: number;
  app_version: string;
  exported_at_ms: number;
  models: ModelInput[];
  plugin_resources: { plugin_id: string; resource_type: string; accounts: unknown[] }[];
}

export interface MigrationResult {
  models_added: number;
  models_total: number;
  resources_added: number;
  resources_updated: number;
  warnings: string[];
}

export interface LegacyModelImportResult {
  imported: number;
  skipped: number;
  total: number;
}

export interface ModelConnectivityResult {
  duration_ms: number;
  first_valid_response_ms: number | null;
  output_tokens: number;
  tokens_per_second: number;
  tokens_estimated: boolean;
  output: string;
}

export type CaState = "missing" | "untrusted" | "ready" | "invalid";
export type IntegrationState = "disabled" | "enabled" | "degraded";
export type AgentHostState =
  | "disabled"
  | "applying"
  | "active"
  | "waiting_busy"
  | "monitoring"
  | "degraded";
export type AgentHostStopPhase = "idle" | "prompted" | "closing" | "stopping" | "done" | "failed";
export type AgentHostStopReason =
  | "startup"
  | "toggle"
  | "periodic"
  | "watch"
  | "run_observed";
export interface AgentHostStatus {
  state: AgentHostState;
  plan: string;
  endpoints: string[];
  roots: string[];
  missing_roots: string[];
  last_error: string | null;
  stale_daemon_http2: boolean;
  stale_daemon_pid: number | null;
  stale_daemon_reason: AgentHostStopReason | null;
  stop_phase: AgentHostStopPhase;
  stop_started_at: number | null;
  stop_attempt: number;
  last_stop: { at: number; result: "done" | "failed"; reason: AgentHostStopReason; error: string | null } | null;
}
export interface CursorHarnessStatus {
  platform: string;
  ca: CaState;
  configured_models: number;
  enabled_models: number;
  integration: IntegrationState;
  settings_applied: boolean;
  proxy_url: string | null;
  ca_install_command: string | null;
  daemon_guard_enabled: boolean;
  agent_host: AgentHostStatus | null;
}

export type WorkspaceExtensionState = "missing" | "outdated" | "current";
export interface WorkspaceExtensionStatus {
  state: WorkspaceExtensionState;
  installed_version: string | null;
  expected_version: string;
  cursor_cli: boolean;
}

export interface PortSettings {
  proxy_port: number;
  service_port: number;
  inference_port: number;
}

export interface ExternalApiSettings {
  enabled: boolean;
  api_key: string;
}

export type ExternalApiView = ExternalApiSettings & { base_url: string | null };

export interface StatisticsStorage {
  call_count: number;
  trace_count: number;
}

export type StatisticsStorageScope = "details" | "all";

export interface Compaction {
  bytes_before: number;
  bytes_after: number;
}

export type RetentionPolicy = "90_days" | "180_days" | "unlimited" | "custom";

export interface RetentionSettings {
  policy: RetentionPolicy;
  custom_days: number;
}

export type ProxyMode = "default" | "custom";

export interface ProxySettings {
  mode: ProxyMode;
  address: string;
  auth_enabled: boolean;
  username: string;
  has_password: boolean;
}

export interface ProxySettingsInput {
  mode: ProxyMode;
  address: string;
  auth_enabled: boolean;
  username: string;
  password?: string;
}

export type TabMode = "direct" | "public" | "custom";

export interface TabSettings {
  mode: TabMode;
  address: string;
}

export interface LocalRunSettingsView {
  auto_allow_ssh_hosts: string[];
  known_ssh_hosts: string[];
}

export interface DesktopSettings {
  silent_start: boolean;
  show_dock_icon: boolean;
  /** The interface language the app reports; prompts the server writes into Cursor follow it. */
  language?: string;
}

export type CommitMode = "direct" | "public" | "model";

export interface CommitSettings {
  mode: CommitMode;
  model_id: string;
  prompt: string;
  prompt_locale: CommitPromptLocale;
}

export interface CommitSettingsView extends CommitSettings {
  default_prompt: string;
}

export interface RemoteStatus {
  enabled: boolean;
  cloudflared: boolean;
  cursor: boolean;
  devices: { id: string; name: string; paired_at_ms: number }[];
  relay: RelaySettings;
  public_relay: string;
  error: string | null;
}

export interface RelaySettings {
  address: string;
  token: string;
}

export interface PairingLink {
  app: PairingQr;
  web: PairingQr | null;
}

export interface PairingQr {
  link: string;
  svg: string;
}

export interface ModelPrice {
  input_per_million: number;
  output_per_million: number;
  cache_read_per_million: number | null;
  cache_write_per_million: number | null;
  currency: "USD" | "CNY";
  updated_at_ms: number;
  /** Provider whose published price was filled in; null when the user set it. */
  source: string | null;
}

export interface ModelPriceEntry {
  provider_url: string;
  model_id: string;
  channel_name: string;
  last_call_ms: number | null;
  price: ModelPrice | null;
}

export interface ModelPriceInput {
  provider_url: string;
  model_id: string;
  input_per_million: number;
  output_per_million: number;
  cache_read_per_million?: number | null;
  cache_write_per_million?: number | null;
  currency: "USD" | "CNY";
}

export type PluginRuntimeState = "uninitialized" | "initializing" | "ready" | "failed" | "unsupported";
export type PluginRuntimePhase = "checking" | "downloading" | "verifying" | "installing" | "validating";

export interface PluginRuntimeStatus {
  state: PluginRuntimeState;
  version: string;
  target: string | null;
  phase: PluginRuntimePhase | null;
  downloaded_bytes: number;
  total_bytes: number | null;
  error: string | null;
}

/** 插件提供的显示文本:纯字符串或 locale → 文本映射。 */
export type PluginLocalizedText = string | Record<string, string>;

export function pluginText(value: PluginLocalizedText | null | undefined, locale: string): string {
  if (!value) return "";
  if (typeof value === "string") return value;
  if (value[locale]) return value[locale];
  const language = locale.split("-")[0].toLowerCase();
  for (const [key, text] of Object.entries(value)) {
    const normalized = key.toLowerCase();
    if (normalized === language || normalized.startsWith(`${language}-`)) return text;
  }
  return value["en-US"] ?? value["en"] ?? Object.values(value)[0] ?? "";
}

export interface PluginResourceState {
  status: "ready" | "cooling" | "invalid";
  retryAtMs?: number | null;
  message?: string | null;
}

export interface PluginResourceMetric {
  id: string;
  label: PluginLocalizedText;
  unit: "percent" | "count";
  value: number;
  resetAtMs?: number | null;
}

export interface PluginResourceView {
  id: string;
  state: PluginResourceState;
  displayName: string;
  description: PluginLocalizedText | null;
  metrics: PluginResourceMetric[];
  createdAtMs: number;
}

export interface PluginAddMethod {
  type: "oauth2.0" | "oauth2.authorization-code";
  id: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  callback?: { port: number | null; path: string | null };
}

export interface PluginImportDescriptor {
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  accept: string[];
  multiple: boolean;
}

export interface PluginResourceAction {
  id: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  target: "resource" | "card";
  destructive: boolean;
}

export interface PluginResourceActionField {
  id: string;
  label: PluginLocalizedText;
  value: string;
}

export interface PluginResourceActionCard {
  id: string;
  title: PluginLocalizedText;
  status: PluginLocalizedText | null;
  grantedAtMs: number | null;
  expiresAtMs: number | null;
  fields: PluginResourceActionField[];
}

export interface PluginResourceActionResult {
  title: PluginLocalizedText;
  description: PluginLocalizedText | null;
  cards: PluginResourceActionCard[];
}

export interface PluginResourceDescriptor {
  type: string;
  displayName: PluginLocalizedText;
  add: PluginAddMethod[];
  import: PluginImportDescriptor | null;
  canRefresh: boolean;
  canRemove: boolean;
  actions: PluginResourceAction[];
  resources: PluginResourceView[];
}

export interface PluginModelDescriptor {
  id: string;
  pluginId: string;
  pluginName: string;
  providerId: string;
  modelId: string;
  displayName: string;
  description: string | null;
  icon: string;
  providerType: string;
  maxOutputTokens: number | null;
  images: boolean;
  enabled: boolean;
}

export interface PluginProviderDescriptor {
  id: string;
  pluginId: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  providerType: string;
  resourceType: string | null;
  hasModels: boolean;
  configured: boolean;
  models: PluginModelDescriptor[];
}

export interface PluginDescriptor {
  id: string;
  name: string;
  version: string;
  author: string | null;
  icon: string;
  providers: PluginProviderDescriptor[];
  resources: PluginResourceDescriptor[];
}

export interface PluginOAuthBegin {
  sessionId: string;
  userCode: string | null;
  verificationUrl: string;
  verificationUrlComplete: string | null;
  expiresAtMs: number;
  pollIntervalMs: number;
}

export type PluginOAuthPoll =
  | { status: "pending"; pollIntervalMs: number }
  | { status: "completed"; added: number; updated: number; modelSyncError: string | null }
  | { status: "denied"; message: string | null }
  | { status: "failed"; message: string };

export interface PluginImportFile {
  name: string;
  content: string;
}

export interface PluginImportResult {
  added: number;
  updated: number;
  warnings: string[];
  modelSyncError: string | null;
}

export function configuredPluginModels(plugins: PluginDescriptor[]): PluginModelDescriptor[] {
  return plugins.flatMap((plugin) =>
    plugin.providers.flatMap((provider) => provider.configured ? provider.models.filter((model) => model.enabled) : []));
}

export interface OverviewMetrics {
  llm_calls: number;
  successful_calls: number;
  failed_calls: number;
  token_usage: number;
  prompt_tokens: number;
  input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
  costs: CurrencyCost[];
  unpriced_calls: number;
  avg_ttft_ms: number | null;
  output_tokens_per_second: number | null;
}

export interface CurrencyCost {
  currency: string;
  amount: number;
}

export type OverviewGranularity = "minute" | "hour" | "day";

export interface OverviewBucket {
  bucket_start_ms: number;
  input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
  calls: number;
  failed_calls: number;
  avg_ttft_ms: number | null;
  output_tokens_per_second: number | null;
  costs: CurrencyCost[];
}

export interface Overview {
  metrics: OverviewMetrics;
  granularity: OverviewGranularity;
  series: OverviewBucket[];
}

export type CallStatus = "all" | "success" | "error" | "interrupted" | "cancelled" | "running" | "failed";

export interface CallFiltersQuery {
  limit?: number;
  offset?: number;
  from_ms?: number;
  to_ms?: number;
  status?: CallStatus;
  model?: string;
  conversation_id?: string;
  agent?: string;
  error_kind?: string;
  q?: string;
}

export interface CallContextPoint {
  created_at_ms: number;
  display_name: string;
  read: number;
  input: number;
  write: number;
  total_input: number;
}

export interface CallFilterModel {
  model_id: string;
  display_name: string;
  calls: number;
}

export interface CallFilterConversation {
  conversation_id: string;
  calls: number;
  last_created_at_ms: number;
}

export interface CallFilterAgent {
  value: string;
  run_kind: string | null;
  subagent_kind: string | null;
  calls: number;
}

export interface CallScopeSummary {
  total_calls: number;
  failed_calls: number;
  cache_reported_calls: number;
  cache_hit_calls: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  fresh_input_tokens: number;
  total_input_tokens: number;
  output_tokens: number;
  ttft_p50_ms: number | null;
  duration_p50_ms: number | null;
  output_speed_p50: number | null;
  launched_tool_calls: number | null;
  latest_context_tokens: number | null;
  peak_context_tokens: number | null;
  points_total: number;
  points: CallContextPoint[];
  models: CallFilterModel[];
  conversations: CallFilterConversation[];
  agents: CallFilterAgent[];
}

export interface LlmCall {
  call_kind: "provider_llm" | "cursor_official";
  route: "local_byok" | "external_api" | "cursor_official";
  call_id: string;
  run_id: string;
  conversation_id: string;
  provider_call_index: number;
  model_hash: string | null;
  provider_type: string;
  provider_url: string;
  request_type: string;
  request_url: string;
  model_id: string;
  display_name: string;
  reasoning_effort: string | null;
  fast: boolean | null;
  status: string;
  finish_reason: string | null;
  created_at_ms: number;
  ttfb_ms: number | null;
  ttft_ms: number | null;
  ttfr_ms: number | null;
  duration_ms: number | null;
  input_tokens: number | null;
  output_tokens: number | null;
  total_tokens: number | null;
  cache_read_tokens: number | null;
  cache_write_tokens: number | null;
  reasoning_tokens: number | null;
  usage?: { context_input_tokens?: number | null } | null;
  message_count: number;
  tool_count: number;
  launched_tool_count: number | null;
  run_kind: string | null;
  subagent_kind: string | null;
  queue_ms?: number | null;
  request_bytes?: number | null;
  response_bytes?: number;
  stream_event_count?: number;
  http_status: number | null;
  error_kind: string | null;
  error_message: string | null;
  detailed: boolean;
}

export interface CallDetail {
  call: LlmCall;
  request: { headers: unknown; body: unknown; byte_count: number } | null;
  response_chunks: Array<{ seq: number; received_offset_ms: number; data: string; byte_count: number }>;
  cursor_trace: {
    trace: {
      request_id: string;
      conversation_id: string | null;
      route: "local_byok" | "cursor_official";
      model_id: string | null;
      status: string;
      request_bytes: number;
      response_bytes: number;
      response_event_count: number;
      http_status: number | null;
      received_at_ms: number;
      first_response_at_ms: number | null;
      finished_at_ms: number | null;
      error_message: string | null;
    };
    artifacts: Array<{
      seq: number;
      artifact_type: string;
      source: string;
      metadata: unknown;
      created_at_ms: number;
      byte_count: number;
      encoding: "utf8" | "omitted";
      data: string;
    }>;
  } | null;
}

const packagedDesktop = "__TAURI_INTERNALS__" in window
  || window.location.protocol === "tauri:"
  || window.location.hostname === "tauri.localhost";
const API_ROOT = "/__byok-api__/api";

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let response: Response;
  try {
    response = await fetch(`${API_ROOT}${path}`, {
      ...init,
      headers: init?.body ? { "content-type": "application/json", ...init.headers } : init?.headers,
    });
  } catch (cause) {
    if (init?.signal?.aborted) throw cause;
    throw new Error(t("无法连接本地管理服务"), { cause });
  }
  if (!response.ok) {
    const body = await response.text();
    let message = body;
    try {
      const parsed = JSON.parse(body) as { message?: unknown };
      if (typeof parsed.message === "string") message = parsed.message;
    } catch {
      // Plain-text errors are already suitable for display.
    }
    throw new Error(message || `${response.status} ${response.statusText}`);
  }
  if (response.status === 204) return undefined as T;
  return response.json() as Promise<T>;
}

const jsonMethod = (method: "POST" | "PUT" | "DELETE") =>
  <T>(path: string, body?: unknown, signal?: AbortSignal) => request<T>(path, {
    method, signal, ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
const post = jsonMethod("POST"), put = jsonMethod("PUT"), del = jsonMethod("DELETE");
const idPart = encodeURIComponent;

export const api = {
  flame: (id: string, signal?: AbortSignal) => request<CallFlame>(`/llm-calls/${idPart(id)}/flame`, { signal }),
  conversationCost: (id: string, signal?: AbortSignal) => request<ConversationCost>(`/conversations/${idPart(id)}/cost`, { signal }),
  diagnosticPack: (id: string, signal?: AbortSignal) => request<DiagnosticPack>(`/conversations/${idPart(id)}/diagnostic-pack`, { signal }),
  snapshot: (signal?: AbortSignal) => request<Snapshot>("/snapshot", { signal }),
  faults: (signal?: AbortSignal) => request<Faults>("/provider/faults", { signal }),
  saveFault: (rule: FaultInput) => put<Faults>("/provider/faults", rule),
  removeFault: (hash: string) => del<Faults>(`/provider/faults/${idPart(hash)}`),
  clearFaults: () => post<Faults>("/provider/faults/clear"),
  presets: (signal?: AbortSignal) => request<Presets>("/provider/presets", { signal }),
  createPreset: (input: PresetInput) => post<Presets & { preset: ProviderPreset }>("/provider/presets", input),
  updatePreset: (id: string, input: PresetInput) => put<Presets & { preset: ProviderPreset }>(`/provider/presets/${idPart(id)}`, input),
  deletePreset: (id: string) => del<Presets>(`/provider/presets/${idPart(id)}`),
  activatePreset: (id: string) => post<Presets & { applied_model_hashes: string[] }>(`/provider/presets/${idPart(id)}/activate`),
  magpie: () => request<MagpieCatalog | null>("/providers/magpie"),
  connectMagpie: () => post<void>("/providers/magpie"),
  disconnectMagpie: () => del<void>("/providers/magpie"),
  selectMagpieModels: (ids: string[]) => put<void>("/providers/magpie/selection", ids),
  customizeMagpie: (input: MagpieCustomize) => put<MagpieCatalog | null>("/providers/magpie/customize", input),
  acp: () => request<AcpCatalog | null>("/providers/acp"),
  connectAcp: (input: { binary_path?: string | null }) => post<void>("/providers/acp", input),
  disconnectAcp: () => del<void>("/providers/acp"),
  selectAcpModels: (ids: string[]) => put<void>("/providers/acp/selection", ids),
  customizeAcp: (input: AcpCustomize) => put<AcpCatalog | null>("/providers/acp/customize", input),
  pi: () => request<PiStatus>("/providers/pi"),
  installPi: () => post<PiRuntimeStatus>("/providers/pi/install"),
  cancelPiInstall: () => del<PiRuntimeStatus>("/providers/pi/install"),
  startPiLogin: () => post<PiAuthStatus>("/providers/pi/login"),
  submitPiLoginCallback: (callback_url: string) => post<PiAuthStatus>("/providers/pi/login/callback", { callback_url }),
  cancelPiLogin: () => del<PiAuthStatus>("/providers/pi/login"),
  logoutPi: () => post<PiAuthStatus>("/providers/pi/logout"),
  connectPi: (input?: { binary_path?: string | null }) => post<PiStatus>("/providers/pi", input ?? {}),
  disconnectPi: () => del<void>("/providers/pi"),
  selectPiModels: (ids: string[]) => put<void>("/providers/pi/selection", ids),
  customizePi: (input: PiCustomize) => put<PiCatalog | null>("/providers/pi/customize", input),
  models: () => request<Model[]>("/models"),
  createModels: (models: ModelInput[]) => post<Model[]>("/models", { models }),
  reorderModels: (modelHashes: string[]) => put<Model[]>("/models/order", { model_hashes: modelHashes }),
  discoverModels: (input: ModelDiscoveryInput) => post<{ models: string[] }>("/models/discover", input),
  previewV0049Models: () => request<LegacyModelImportPreview>("/models/import-v0049"),
  importV0049Models: () => post<LegacyModelImportResult>("/models/import-v0049"),
  updateModel: (hash: string, model: ModelInput) => put<Model>(`/models/${idPart(hash)}`, model),
  deleteModel: (hash: string) => del<void>(`/models/${idPart(hash)}`),
  migrationExportUrl: () => `${API_ROOT}/migration/export`,
  migrationImport: (file: MigrationFile) => post<MigrationResult>("/migration/import", file),
  testModel: (hash: string, testId: string, signal?: AbortSignal) => post<ModelConnectivityResult>(`/models/${encodeURIComponent(hash)}/test/${encodeURIComponent(testId)}`, undefined, signal),
  cancelModelTest: (hash: string, testId: string) => del<void>(`/models/${encodeURIComponent(hash)}/test/${encodeURIComponent(testId)}`),
  overview: (filter?: { startMs: number; endMs: number; modelHashes?: string[]; bucketMs?: number }) => {
    const params = new URLSearchParams();
    if (filter) {
      params.set("start_ms", String(filter.startMs));
      params.set("end_ms", String(filter.endMs));
      if (filter.modelHashes?.length) params.set("model_hashes", JSON.stringify(filter.modelHashes));
      if (filter.bucketMs) params.set("bucket_ms", String(filter.bucketMs));
    }
    const query = params.toString();
    return request<Overview>(`/overview${query ? `?${query}` : ""}`);
  },
  cursorHarness: () => request<CursorHarnessStatus>("/harness/cursor/status"),
  initializeCursorCa: () => post<CursorHarnessStatus>("/harness/cursor/ca/initialize"),
  plugins: () => request<PluginDescriptor[]>("/plugins"),
  pluginOAuthBegin: (pluginId: string, resourceType: string, methodId: string) => post<PluginOAuthBegin>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/add/${encodeURIComponent(methodId)}/begin`),
  pluginOAuthPoll: (sessionId: string, signal?: AbortSignal) => post<PluginOAuthPoll>(`/plugins/oauth/${encodeURIComponent(sessionId)}/poll`, undefined, signal),
  importPluginResources: (pluginId: string, resourceType: string, files: PluginImportFile[]) => post<PluginImportResult>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/import`, files),
  refreshPluginResource: (pluginId: string, resourceType: string, resourceId: string) => post<void>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/${encodeURIComponent(resourceId)}/refresh`),
  pluginResourceAction: (pluginId: string, resourceType: string, resourceId: string, actionId: string, input: unknown = {}) => post<PluginResourceActionResult>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/${encodeURIComponent(resourceId)}/actions/${encodeURIComponent(actionId)}`, input),
  deletePluginResource: (pluginId: string, resourceType: string, resourceId: string) => del<void>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/${encodeURIComponent(resourceId)}`),
  syncPluginModels: (pluginId: string, providerId: string) => post<{ models: number }>(`/plugins/${encodeURIComponent(pluginId)}/providers/${encodeURIComponent(providerId)}/models/sync`),
  setPluginModelEnabled: (pluginId: string, providerId: string, modelId: string, enabled: boolean) => put<void>(`/plugins/${encodeURIComponent(pluginId)}/providers/${encodeURIComponent(providerId)}/models/enabled`, { modelId, enabled }),
  pluginResourceExportUrl: (servicePort: number, pluginId: string, resourceType: string) => `http://127.0.0.1:${servicePort}${API_ROOT}/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/export`,
  removePluginConfiguration: (pluginId: string) => del<void>(`/plugins/${encodeURIComponent(pluginId)}`),
  pluginRuntime: () => request<PluginRuntimeStatus>("/plugins/runtime"),
  initializePluginRuntime: () => post<PluginRuntimeStatus>("/plugins/runtime"),
  cancelPluginRuntimeInitialization: () => del<PluginRuntimeStatus>("/plugins/runtime"),
  openCursorCaInstallTerminal: async (command: string) => {
    if (!packagedDesktop) throw new Error(t("请在桌面应用中打开终端安装 CA"));
    await invoke("open_terminal_with_command", { command });
  },
  copyCursorText: async (text: string) => {
    if (!packagedDesktop) throw new Error(t("请在桌面应用中复制到系统剪贴板"));
    const { writeText } = await import("@tauri-apps/plugin-clipboard-manager");
    await writeText(text);
  },
  setCursorEnabled: (enabled: boolean) => put<CursorHarnessStatus>("/harness/cursor/enabled", { enabled }),
  setDaemonGuard: (enabled: boolean) => put<CursorHarnessStatus>("/harness/cursor/daemon-guard", { enabled }),
  stopStaleDaemon: () => post<void>("/harness/cursor/stale-daemon/stop"),
  dismissStaleDaemon: () => post<void>("/harness/cursor/stale-daemon/dismiss"),
  workspaceExtensionStatus: () => request<WorkspaceExtensionStatus>("/harness/cursor/workspace-extension/status"),
  installWorkspaceExtension: () => post<WorkspaceExtensionStatus>("/harness/cursor/workspace-extension/install"),
  saveWorkspaceExtensionVsix: () => post<{ saved_to: string }>("/harness/cursor/workspace-extension/vsix"),
  calls: (filters: CallFiltersQuery = {}, signal?: AbortSignal) => {
    const params = new URLSearchParams({ limit: "50" });
    for (const [name, value] of Object.entries(filters)) {
      if (value !== undefined) params.set(name, String(value));
    }
    return request<LlmCall[]>(`/llm-calls?${params}`, { signal });
  },
  callsSummary: (filters: CallFiltersQuery = {}, signal?: AbortSignal) => {
    const params = new URLSearchParams();
    for (const [name, value] of Object.entries(filters)) {
      if (value !== undefined && name !== "limit" && name !== "offset") params.set(name, String(value));
    }
    return request<CallScopeSummary>(`/llm-calls/summary?${params}`, { signal });
  },
  remote: () => request<RemoteStatus>("/remote"),
  setRemote: (enabled: boolean) => put<RemoteStatus>("/remote", { enabled }),
  setRemoteRelay: (relay: RelaySettings) => put<RemoteStatus>("/remote/relay", relay),
  pairRemote: () => post<PairingLink>("/remote/pairing"),
  removeRemoteDevice: (id: string) => del<void>(`/remote/devices/${encodeURIComponent(id)}`),
  browserDevTools: (signal?: AbortSignal) => request<{ connected: boolean }>("/browser-devtools", { signal }),
  call: (id: string) => request<CallDetail>(`/llm-calls/${encodeURIComponent(id)}`),
  callDiagnosticUrl: (id: string) => `${API_ROOT}/llm-calls/${encodeURIComponent(id)}/diagnostic`,
  openExternalUrl: (url: string) => post<void>("/desktop/open-external-url", { url }),
  observability: () => request<{ detailed: boolean }>("/settings/observability"),
  setObservability: (detailed: boolean) => put<{ detailed: boolean }>("/settings/observability", { detailed }),
  ports: () => request<PortSettings>("/settings/ports"),
  setPorts: (settings: PortSettings) => put<PortSettings>("/settings/ports", settings),
  externalApiSettings: () => request<ExternalApiView>("/settings/external-api"),
  setExternalApiSettings: (settings: ExternalApiSettings) => put<ExternalApiView>("/settings/external-api", settings),
  statisticsStorage: () => request<StatisticsStorage>("/settings/storage/statistics"),
  clearStatisticsStorage: (scope: StatisticsStorageScope) => del<StatisticsStorage>("/settings/storage/statistics", { scope }),
  compactStorage: () => post<Compaction>("/settings/storage/compact"),
  retentionSettings: () => request<RetentionSettings>("/settings/storage/retention"),
  setRetentionSettings: (settings: RetentionSettings) => put<RetentionSettings>("/settings/storage/retention", settings),
  proxySettings: () => request<ProxySettings>("/settings/proxy"),
  setProxySettings: (settings: ProxySettingsInput) => put<ProxySettings>("/settings/proxy", settings),
  tabSettings: () => request<TabSettings>("/settings/tab"),
  setTabSettings: (settings: TabSettings) => put<TabSettings>("/settings/tab", settings),
  desktopSettings: () => request<DesktopSettings>("/settings/desktop"),
  setDesktopSettings: (settings: DesktopSettings) => put<DesktopSettings>("/settings/desktop", settings),
  setDesktopLanguage: (language: string) => put<DesktopSettings>("/settings/desktop/language", { language }),
  visionSettings: () => request<VisionSettings>("/settings/vision"),
  setVisionSettings: (settings: VisionSettings) => put<VisionSettings>("/settings/vision", settings),
  minimalModeSettings: () => request<{ enabled: boolean }>("/settings/minimal-mode"),
  setMinimalMode: (enabled: boolean) => put<{ enabled: boolean }>("/settings/minimal-mode", { enabled }),
  cacheWarmupSettings: () => request<{ enabled: boolean }>("/settings/cache-warmup"),
  setCacheWarmup: (enabled: boolean) => put<{ enabled: boolean }>("/settings/cache-warmup", { enabled }),
  localRunSettings: () => request<LocalRunSettingsView>("/settings/local-run"),
  setLocalRunSettings: (auto_allow_ssh_hosts: string[]) => put<LocalRunSettingsView>("/settings/local-run", { auto_allow_ssh_hosts }),
  semanticSearchSettings: () => request<SemanticSearchSettings>("/settings/semantic-search"),
  setSemanticSearchSettings: (settings: SemanticSearchSettings) => put<SemanticSearchSettings>("/settings/semantic-search", settings),
  commitSettings: (locale: Locale) => request<CommitSettingsView>("/settings/commit", { headers: { "accept-language": locale } }),
  setCommitSettings: (settings: CommitSettings) => put<CommitSettingsView>("/settings/commit", settings),
  modelPrices: () => request<ModelPriceEntry[]>("/model-prices"),
  setModelPrice: (input: ModelPriceInput) => put<ModelPrice>("/model-prices", input),
  deleteModelPrice: (key: { provider_url: string; model_id: string }) => del<void>("/model-prices", key),
};
