//! Serializes edits from one dialog and leaves a failed draft open for correction.
import { useRef, useState } from "react";
import { publishOperatorChange } from "./operatorViews";
export function useOperatorAction() {
  const pending = useRef(false);
  const [busy, setBusy] = useState(false), [error, setError] = useState("");
  const run = async (action: () => Promise<unknown>, onSuccess?: () => void) => {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setError("");
    try {
      await publishOperatorChange(action());
      onSuccess?.();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      pending.current = false;
      setBusy(false);
    }
  };
  return { busy, error, run, reset: () => setError("") };
}
