//! Formats the context chart's tooltip heading without interpreting model names as HTML.
import { format } from "echarts/core";

export function callTimelineHeading(timestamp: number, model: string) {
  const time = new Date(timestamp).toLocaleTimeString(undefined, { hour12: false });
  return format.encodeHTML(`${time} · ${model}`);
}
