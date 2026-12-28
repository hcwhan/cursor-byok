//! Splits a measured first-event milestone without estimating missing times.
import type { FlamePhase } from "../../shared/moonshot";
export function waterfall(phases: FlamePhase[], firstEvent: number | null): FlamePhase[] {
  if (firstEvent === null || phases.some((p) => p.name === "first_event")) return phases;
  return phases.flatMap((p) =>
    p.name === "first_valid" && firstEvent > p.start_ms && firstEvent < p.end_ms
      ? [{ name: "first_event", start_ms: p.start_ms, end_ms: firstEvent, duration_ms: firstEvent - p.start_ms }, {
        ...p,
        start_ms: firstEvent,
        duration_ms: p.end_ms - firstEvent,
      }]
      : [p]
  );
}
