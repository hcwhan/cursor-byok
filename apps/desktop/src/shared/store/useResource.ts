//! Reads one keyed resource without displaying an older request's response after navigation.
import { useCallback, useEffect, useRef, useState } from "react";

export function useResource<T>(key: string | null, load: (signal: AbortSignal) => Promise<T>, revision = 0, interval = 0) {
  const loader = useRef(load);
  loader.current = load;
  const [state, setState] = useState<{ key: string; data?: T; error?: string }>();
  const [attempt, setAttempt] = useState(0);
  const reload = useCallback(() => setAttempt((n) => n + 1), []);
  useEffect(() => {
    if (key === null) return;
    const controller = new AbortController();
    let busy = false;
    const run = async () => {
      if (busy || controller.signal.aborted) return;
      busy = true;
      try {
        const data = await loader.current(controller.signal);
        if (!controller.signal.aborted) setState({ key, data });
      } catch (cause) {
        if (!controller.signal.aborted) setState({ key, error: cause instanceof Error ? cause.message : String(cause) });
      } finally {
        busy = false;
      }
    };
    void run();
    const poll = () => {
      if (!document.hidden) void run();
    };
    const timer = interval ? window.setInterval(poll, interval) : undefined;
    if (interval) document.addEventListener("visibilitychange", poll);
    return () => {
      controller.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", poll);
    };
  }, [key, revision, attempt, interval]);
  return { data: state?.key === key ? state.data : undefined, error: state?.key === key ? state.error : undefined, reload };
}
