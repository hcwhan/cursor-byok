//! Invalidates operator views only after the management API acknowledges a change.
import { useSyncExternalStore } from "react";
let revision = 0;
const listeners = new Set<() => void>();
const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
};
export function refreshOperatorViews() {
  revision++;
  listeners.forEach((listener) => listener());
}
export function useOperatorRevision() {
  return useSyncExternalStore(subscribe, () => revision);
}
export async function publishOperatorChange<T>(request: Promise<T>): Promise<T> {
  const value = await request;
  refreshOperatorViews();
  return value;
}
