//! In-memory Pi install and OAuth simulation; the authorization tab never contacts Google.
import type { PiAuthStatus, PiCatalog, PiCustomize, PiRuntimeStatus, PiStatus } from "../shared/api";
import { fail, type DemoRoutes } from "./router.ts";

export const piDemoAuthParam = "pi-demo-auth";
const consentKey = (login: string) => `cursor-byok-demo.pi-consent:${login}`;
const totalBytes = 24 * 1024 * 1024;
const managedPath = "/demo/bin/pi";
const models: PiCatalog["models"] = [
  { id: "gemini-4-hydrogen", name: "Gemini 4 Hydrogen", efforts: ["low", "medium", "high"], context_window: 1_000_000, supports_images: true },
  { id: "gemini-4-neon", name: "Gemini 4 Neon", efforts: ["low", "medium", "high"], context_window: 1_000_000, supports_images: true },
  { id: "gemini-4-carbon", name: "Gemini 4 Carbon", efforts: ["low", "high"], context_window: 1_000_000, supports_images: true },
  { id: "gemini-3.5-flash-lite", name: "Gemini 3.5 Flash Lite", efforts: [], context_window: 1_000_000, supports_images: true },
];

export const demoPiCallbackUrl = (login: string) => `http://127.0.0.1/callback?code=${encodeURIComponent(login)}`;

// Only a synthetic consent nonce crosses demo tabs. The manual callback works if storage is unavailable.
export function approveDemoPiLogin(login: string) {
  try {
    window.localStorage.setItem(consentKey(login), "approved");
    return true;
  } catch {
    return false;
  }
}

export function createPiDemo() {
  let startedAt: number | null = null;
  let installed = false;
  let signedIn = false;
  let pendingLogin: string | null = null;
  let connected = false;
  let config: PiCatalog = { binary_path: null, models, disabled: [], aliases: {}, group_name: null };

  function runtime(): PiRuntimeStatus {
    const elapsed = startedAt === null ? 0 : Date.now() - startedAt;
    if (elapsed >= 3100) {
      startedAt = null;
      installed = true;
    }
    const downloading = elapsed >= 400 && elapsed < 1800;
    return {
      state: installed ? "ready" : startedAt !== null ? "initializing" : "uninitialized",
      phase: startedAt === null ? null : elapsed < 400 ? "checking" : downloading ? "downloading"
        : elapsed < 2200 ? "verifying" : elapsed < 2700 ? "installing" : "validating",
      version: "demo",
      binary_path: installed ? config.binary_path || managedPath : null,
      managed_installed: installed,
      downloaded_bytes: installed || elapsed >= 1800 ? totalBytes
        : downloading ? Math.floor(totalBytes * (elapsed - 400) / 1400) : 0,
      total_bytes: installed || elapsed >= 400 ? totalBytes : null,
    };
  }

  function finishLogin(): PiAuthStatus {
    pendingLogin = null;
    signedIn = true;
    return { state: "ready" };
  }

  function auth(): PiAuthStatus {
    if (!installed) return { state: "not_installed" };
    if (!pendingLogin) return { state: signedIn ? "ready" : "logged_out" };
    try {
      const key = consentKey(pendingLogin);
      if (window.localStorage.getItem(key) === "approved") {
        window.localStorage.removeItem(key);
        return finishLogin();
      }
    } catch {
      // A browser that blocks cross-tab storage can use the pasted demo callback instead.
    }
    const url = new URL(window.location.href);
    url.searchParams.set(piDemoAuthParam, pendingLogin);
    url.hash = "";
    return { state: "logging_in", auth_url: url.href };
  }

  const catalog = () => connected ? config : null;
  const status = (): PiStatus => ({ runtime: runtime(), auth: auth(), catalog: catalog() });
  const routes: DemoRoutes = {
    "GET /providers/pi": status,
    "POST /providers/pi/install": () => {
      runtime();
      if (!installed) startedAt ??= Date.now();
      return runtime();
    },
    "DELETE /providers/pi/install": () => {
      runtime();
      startedAt = null;
      return runtime();
    },
    "POST /providers/pi/login": () => {
      if (runtime().state !== "ready") fail(409, t("请先安装 Pi"));
      pendingLogin ??= crypto.randomUUID();
      return auth();
    },
    "POST /providers/pi/login/callback": ({ body }) => {
      const url = (body as { callback_url?: string } | null)?.callback_url;
      if (!pendingLogin || url !== demoPiCallbackUrl(pendingLogin)) fail(400, t("演示回调链接与本次登录不匹配"));
      return finishLogin();
    },
    "DELETE /providers/pi/login": () => {
      pendingLogin = null;
      return auth();
    },
    "POST /providers/pi/logout": () => {
      pendingLogin = null;
      signedIn = false;
      connected = false;
      return auth();
    },
    "POST /providers/pi": ({ body }) => {
      runtime();
      if (auth().state !== "ready") fail(409, t("请先登录 Google AI Ultra"));
      const path = (body as { binary_path?: string | null } | null)?.binary_path;
      if (path !== undefined) config.binary_path = path?.trim() || null;
      connected = true;
      return status();
    },
    "DELETE /providers/pi": () => { connected = false; },
    "PUT /providers/pi/selection": ({ body }) => {
      if (!connected) fail(409, t("未连接"));
      const selected = new Set(body as string[]);
      config.disabled = models.map(model => model.id).filter(id => !selected.has(id));
    },
    "PUT /providers/pi/customize": ({ body }) => {
      const input = body as PiCustomize;
      const aliases = { ...config.aliases };
      for (const { id } of models) {
        if (input.aliases?.[id] === undefined) continue;
        const alias = input.aliases[id].trim();
        if (alias) aliases[id] = alias;
        else delete aliases[id];
      }
      config = {
        ...config,
        group_name: input.group_name === undefined ? config.group_name : input.group_name?.trim() || null,
        binary_path: input.binary_path === undefined ? config.binary_path : input.binary_path.trim() || null,
        aliases,
      };
      return catalog();
    },
  };
  return { routes, catalog };
}
