//! Matches only the isolated demo's own management requests; never forwards them to a live service.
export type RouteContext = { args: string[]; query: URLSearchParams; body: unknown };
export type DemoRoutes = Record<string, (ctx: RouteContext) => unknown>;
export function fail(status: number, message: string): never {
  throw Response.json({ message }, { status });
}
export function installRoutes(routes: DemoRoutes) {
  const root = "/__byok-api__/api";
  const nativeFetch = window.fetch.bind(window);
  // Static actions such as /models/order must precede parameterized resources.
  const table = Object.entries(routes).map(([key, handle]) => {
    const [method, path] = key.split(" ");
    const parts = path.split("/");
    return { method, parts, handle, params: parts.filter((p) => p[0] === ":").length };
  }).sort((a, b) => a.params - b.params);
  window.fetch = async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input.toString(), window.location.href);
    if (url.pathname !== root && !url.pathname.startsWith(root + "/")) return nativeFetch(input, init);
    if (url.origin !== window.location.origin) {
      return Response.json({ message: t("演示模式不访问其他管理服务") }, { status: 403 });
    }
    const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
    const parts = url.pathname.slice(root.length).split("/");
    const row = table.find((r) =>
      r.method === method && parts.length === r.parts.length && r.parts.every((p, i) => p[0] === ":" || p === parts[i])
    );
    if (!row) return Response.json({ message: "Unknown demo route" }, { status: 404 });
    const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
    signal?.throwIfAborted();
    try {
      const raw = init?.body ?? (input instanceof Request ? await input.clone().text() : undefined);
      const body = typeof raw === "string" && raw ? JSON.parse(raw) : null;
      const args = parts.flatMap((p, i) => row.parts[i][0] === ":" ? [decodeURIComponent(p)] : []);
      const data = row.handle({ args, query: url.searchParams, body });
      return data instanceof Response
        ? data
        : data === undefined
        ? new Response(null, { status: 204 })
        : Response.json(data);
    } catch (e) {
      if (e instanceof Response) return e;
      return Response.json({ message: "Invalid demo request" }, { status: 400 });
    }
  };
}
