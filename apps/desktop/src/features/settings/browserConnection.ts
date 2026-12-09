//! Polls the desktop browser extension connection status.
export function watchBrowserConnection(
  load: (signal: AbortSignal) => Promise<{ connected: boolean }>,
  publish: (connected: boolean | null) => void,
  interval: number,
) {
  const controller = new AbortController();
  let timer: ReturnType<typeof globalThis.setTimeout> | undefined;
  const refresh = async () => {
    let connected: boolean | null = null;
    try {
      connected = (await load(controller.signal)).connected;
    } catch {
      // The next poll can recover from a temporary disconnect.
    }
    if (controller.signal.aborted) return;
    publish(connected);
    timer = globalThis.setTimeout(() => void refresh(), interval);
  };
  void refresh();
  return () => {
    controller.abort();
    globalThis.clearTimeout(timer);
  };
}
