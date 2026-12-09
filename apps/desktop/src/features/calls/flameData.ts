//! Splits a measured first-event milestone and groups inter-chunk gaps without estimating missing times.
import type { FlameChunk, FlamePhase } from "../../shared/moonshot";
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
export const chunkLimits = [10, 50, 100, 500, Infinity];
export function chunkBuckets(chunks: Pick<FlameChunk, "delta_ms">[]) {
  const counts = chunkLimits.map(() => 0);
  for (const { delta_ms } of chunks) {
    if (Number.isFinite(delta_ms) && delta_ms >= 0) counts[chunkLimits.findIndex((limit) => delta_ms <= limit)]++;
  }
  return counts;
}
