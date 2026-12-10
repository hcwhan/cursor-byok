//! Shared Pi management state: serial writes, stale-read protection, and one model sync per completed login.
import type { api, PiAuthStatus, PiCatalog, PiCustomize, PiRuntimeStatus, PiStatus } from "../../shared/api";

type PiApi = Pick<typeof api, "pi" | "installPi" | "cancelPiInstall" | "startPiLogin" | "submitPiLoginCallback" | "cancelPiLogin" |
  "logoutPi" | "connectPi" | "disconnectPi" | "selectPiModels" | "customizePi">;

type PiAction = "install" | "cancelInstall" | "login" | "callback" | "cancelLogin" | "logout" | "connect" | "disconnect" | "select" | "customize";

type PiSnapshot = {
  status?: PiStatus;
  busy: PiAction | null;
  readError: string | null;
  actionError: string | null;
};

export function piStage(status: PiStatus | undefined) {
  if (!status) return "reading";
  if (status.runtime.state !== "ready") return status.runtime.state;
  if (status.auth.state === "not_installed") return "uninitialized";
  return status.auth.state === "ready" && status.catalog ? "connected" : status.auth.state;
}

export function piPollDelay(status: PiStatus | undefined) {
  const stage = piStage(status);
  if (stage === "initializing") return 400;
  if (stage === "logging_in") return 1200;
}

export const enabledPiModels = (catalog: PiCatalog) => catalog.models.filter(model => !catalog.disabled.includes(model.id));

const errorText = (cause: unknown) => cause instanceof Error ? cause.message : String(cause);

export function createPiSession(client: PiApi, refreshModels: () => Promise<void>) {
  let snapshot: PiSnapshot = { busy: null, readError: null, actionError: null };
  let reading: Promise<void> | null = null;
  let revision = 0;
  let awaitingLogin = false;
  let openAuthorization: ((url: string) => void) | undefined;
  const listeners = new Set<() => void>();

  const update = (patch: Partial<PiSnapshot>) => {
    snapshot = { ...snapshot, ...patch };
    listeners.forEach(listener => listener());
  };
  const watchAuth = (auth: PiAuthStatus) => {
    if (auth.state === "logging_in") {
      awaitingLogin = true;
      if (auth.auth_url && openAuthorization) {
        const open = openAuthorization;
        openAuthorization = undefined;
        open(auth.auth_url);
      }
    } else {
      openAuthorization = undefined;
      if (auth.state !== "ready") awaitingLogin = false;
    }
  };
  const setStatus = (status: PiStatus) => {
    watchAuth(status.auth);
    update({ status, readError: null });
  };
  const setAuth = (auth: PiAuthStatus) => {
    watchAuth(auth);
    update({ status: { ...snapshot.status!, auth } });
  };
  const setCatalog = (catalog: PiCatalog | null) => update({ status: { ...snapshot.status!, catalog } });

  async function readStatus(at: number) {
    try {
      const status = await client.pi();
      if (at === revision) setStatus(status);
    } catch (cause) {
      if (at === revision) update({ readError: errorText(cause) });
    }
  }

  const reload = () => {
    if (snapshot.busy) return Promise.resolve();
    if (!reading) {
      const at = revision;
      reading = readStatus(at).then(async () => {
        if (at !== revision) return;
        reading = null;
        await connectAfterLogin();
      });
    }
    return reading;
  };

  async function run(action: PiAction, task: () => Promise<void>): Promise<boolean> {
    if (snapshot.busy || !snapshot.status) return false;
    // A response initiated before this write must not restore the old state.
    revision++;
    reading = null;
    update({ busy: action, actionError: null });
    let ok = false;
    try {
      await task();
      ok = true;
    } catch (cause) {
      update({ actionError: errorText(cause) });
    } finally {
      update({ busy: null });
    }
    await connectAfterLogin();
    return ok;
  }

  const connect = (input?: { binary_path?: string | null }) => run("connect", async () => {
    setStatus(await client.connectPi(input));
    await refreshModels();
  });
  async function connectAfterLogin() {
    if (!awaitingLogin || snapshot.status?.auth.state !== "ready" || snapshot.busy) return;
    // A failed sync leaves a signed-in account: keep the manual retry, not a loop.
    awaitingLogin = false;
    await connect();
  }

  const runtimeChanged = async (runtime: PiRuntimeStatus) => {
    update({ status: { ...snapshot.status!, runtime } });
    if (runtime.state !== "initializing") await readStatus(revision);
  };

  return {
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    getSnapshot: () => snapshot,
    reload,
    install: () => run("install", async () => runtimeChanged(await client.installPi())),
    cancelInstall: () => run("cancelInstall", async () => runtimeChanged(await client.cancelPiInstall())),
    startLogin: (open: (url: string) => void) => run("login", async () => {
      const auth = await client.startPiLogin();
      openAuthorization = open;
      awaitingLogin = auth.state === "ready";
      setAuth(auth);
    }),
    submitCallback: (url: string) => run("callback", async () => setAuth(await client.submitPiLoginCallback(url))),
    cancelLogin: () => run("cancelLogin", async () => {
      const auth = await client.cancelPiLogin();
      awaitingLogin = false;
      setAuth(auth);
    }),
    logout: () => run("logout", async () => {
      const auth = await client.logoutPi();
      awaitingLogin = false;
      setAuth(auth);
      await readStatus(revision);
      await refreshModels();
    }),
    connect,
    disconnect: () => run("disconnect", async () => {
      await client.disconnectPi();
      setCatalog(null);
      await refreshModels();
    }),
    setModelEnabled: (id: string, enabled: boolean) => run("select", async () => {
      const catalog = snapshot.status?.catalog;
      if (!catalog) return;
      const disabled = catalog.disabled.filter(modelId => modelId !== id);
      if (!enabled) disabled.push(id);
      const ids = enabledPiModels({ ...catalog, disabled }).map(model => model.id);
      await client.selectPiModels(ids);
      setCatalog({ ...catalog, disabled });
      await refreshModels();
    }),
    customize: (input: PiCustomize) => run("customize", async () => {
      setCatalog(await client.customizePi(input));
      await refreshModels();
    }),
  };
}
