//! Summarizes the full filtered scope of calls and charts context input in time order.
import type { EChartsCoreOption } from "echarts/core";
import { useMemo } from "react";
import type { CallScopeSummary, LlmCall } from "../../shared/api";
import { StatCard } from "../../shared/ui/StatCard";
import { EmptyState } from "../../shared/ui/EmptyState";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useChartTheme } from "../../shared/theme/useChartTheme";
import { EChart } from "../home/charts/EChart";
import { cacheMetrics, callTokens, median } from "./callMetrics";
import { compactTokens, duration, isFailed, outputSpeed, tokenColors, tokenLabel, type TokenPart } from "./tokenParts";
import { callTimelineHeading } from "./callTimelineTooltip";
import styles from "./CallTimeline.module.scss";

const rate = (count: number, total: number) => total > 0 ? `${(count / total * 100).toFixed(1)}%` : "—";
type InputPart = Exclude<TokenPart, "output">;
const INPUT_PARTS: InputPart[] = ["read", "input", "write"];
// Past this many bars, rounded ends and gaps blur into noise; draw flat, gapless columns.
const DENSE_BARS = 120;

type TooltipItem = { dataIndex: number };

type ChartSample = {
  created_at_ms: number;
  display_name: string;
  read: number;
  input: number;
  write: number;
  totalInput: number;
};

export function CallTimeline({ calls, summary, dark }: {
  calls: LlmCall[];
  summary: CallScopeSummary | null;
  dark: boolean;
}) {
  const fallbackMetrics = useMemo(() => cacheMetrics(calls), [calls]);
  const fallbackPoints = useMemo<ChartSample[]>(() => [...calls].reverse().flatMap(call => {
    const tokens = callTokens(call);
    if (tokens.totalInput === null) return [];
    return [{
      created_at_ms: call.created_at_ms,
      display_name: call.display_name,
      read: tokens.read,
      input: tokens.input ?? 0,
      write: tokens.write,
      totalInput: tokens.totalInput,
    }];
  }), [calls]);

  const samples = useMemo<ChartSample[]>(() => summary
    ? summary.points.map(point => ({
      created_at_ms: point.created_at_ms,
      display_name: point.display_name,
      read: point.read,
      input: point.input,
      write: point.write,
      totalInput: point.total_input,
    }))
    : fallbackPoints, [summary, fallbackPoints]);

  const hits = summary ? summary.cache_hit_calls : fallbackMetrics.hits;
  const reported = summary ? summary.cache_reported_calls : fallbackMetrics.reported;
  const cacheRead = summary ? summary.cache_read_tokens : fallbackMetrics.read;
  const totalInput = summary ? summary.total_input_tokens : fallbackMetrics.input;
  const firstText = summary
    ? summary.ttft_p50_ms
    : median(calls.flatMap(call => call.ttft_ms === null ? [] : [call.ttft_ms]));
  const totalDuration = summary
    ? summary.duration_p50_ms
    : median(calls.flatMap(call => call.duration_ms === null ? [] : [call.duration_ms]));
  const totalCalls = summary ? summary.total_calls : calls.length;
  const failures = summary ? summary.failed_calls : calls.filter(isFailed).length;
  const toolTotal = summary
    ? summary.launched_tool_calls
    : (() => {
      const counts = calls.flatMap(call => call.launched_tool_count === null ? [] : [call.launched_tool_count]);
      return counts.length > 0 ? counts.reduce((sum, value) => sum + value, 0) : null;
    })();
  const speed = summary
    ? summary.output_speed_p50
    : median(calls.filter(call => call.status !== "running").flatMap(call => outputSpeed(call) ?? []));
  const peak = summary
    ? summary.peak_context_tokens
    : (samples.length ? Math.max(...samples.map(sample => sample.totalInput)) : null);
  const latest = summary
    ? summary.latest_context_tokens
    : (samples.at(-1)?.totalInput ?? null);
  const pointsTruncated = summary !== null && summary.points_total > summary.points.length;

  const tiles: Array<[string, string, string]> = [
    [t("有缓存读取的请求"), rate(hits, reported), `${hits} / ${reported}`],
    [t("缓存输入占比"), rate(cacheRead, totalInput), `${compactTokens(cacheRead)} / ${compactTokens(totalInput)}`],
    [t("首字 P50"), duration(firstText), t("总耗时 P50 {time}", { time: duration(totalDuration) })],
    [t("最新上下文"), latest == null ? "—" : compactTokens(latest), t("峰值 {count}", { count: peak == null ? "—" : compactTokens(peak) })],
    [t("总请求"), totalCalls.toLocaleString(), t("失败 {count}", { count: failures })],
    [t("已发起工具调用"), toolTotal !== null ? toolTotal.toLocaleString() : "—",
      speed === null ? t("输出速度 —") : t("输出速度 {speed} tok/s", { speed: speed.toFixed(1) })],
  ];

  const colors = tokenColors(dark);
  const { muted, pointer, grid, line, uiFont } = useChartTheme(dark);
  const dense = samples.length > DENSE_BARS;
  const option = useMemo<EChartsCoreOption>(() => ({
    animation: false,
    textStyle: { fontFamily: uiFont },
    grid: { top: 34, left: 8, right: 8, bottom: 4, containLabel: true },
    legend: {
      top: 0, right: 0, itemWidth: 10, itemHeight: 10, itemGap: 16, icon: "roundRect",
      textStyle: { color: muted },
    },
    tooltip: {
      trigger: "axis",
      confine: true,
      backgroundColor: "var(--vscode-editorHoverWidget-background)",
      borderColor: "var(--vscode-editorHoverWidget-border)",
      textStyle: { color: "var(--vscode-foreground)" },
      extraCssText: "border-radius: 8px; box-shadow: var(--oa-tooltip-shadow); line-height: 1.6; font-size: var(--call-chart-tooltip-font-size);",
      axisPointer: { type: "shadow", shadowStyle: { color: pointer } },
      formatter: (params: unknown) => {
        const index = (params as TooltipItem[])[0]?.dataIndex;
        if (index === undefined || !samples[index]) return "";
        const sample = samples[index];
        const rows = INPUT_PARTS.map(part => {
          const value = sample[part] ?? 0;
          return `<div style="display:flex;gap:16px;justify-content:space-between"><span><span style="display:inline-block;width:8px;height:8px;border-radius:2px;margin-right:6px;background:${colors[part]}"></span>${tokenLabel(part)}</span><b>${value.toLocaleString()}</b></div>`;
        }).join("");
        return `<div style="opacity:.7">${callTimelineHeading(sample.created_at_ms, sample.display_name)}</div>`
          + rows
          + `<div style="display:flex;justify-content:space-between;margin-top:4px;padding-top:4px;border-top:1px solid ${line}"><span>${t("上下文")}</span><b>${sample.totalInput.toLocaleString()}</b></div>`;
      },
    },
    xAxis: {
      type: "category",
      data: samples.map(sample => new Date(sample.created_at_ms).toLocaleTimeString(undefined, { hour12: false, hour: "2-digit", minute: "2-digit" })),
      axisTick: { show: false },
      axisLine: { lineStyle: { color: line } },
      axisLabel: { color: muted, hideOverlap: true, margin: 10 },
    },
    yAxis: {
      type: "value",
      splitNumber: 4,
      axisLabel: { color: muted, formatter: (value: number) => compactTokens(value) },
      splitLine: { lineStyle: { color: grid } },
    },
    series: INPUT_PARTS.map((part, index) => ({
      name: tokenLabel(part),
      type: "bar",
      stack: "context",
      barCategoryGap: dense ? "0%" : "30%",
      barMaxWidth: 22,
      large: dense,
      color: colors[part],
      itemStyle: { borderRadius: !dense && index === INPUT_PARTS.length - 1 ? [3, 3, 0, 0] : 0 },
      emphasis: { focus: "series" },
      data: samples.map(sample => sample[part] ?? 0),
    })),
  }), [colors, dense, grid, line, muted, pointer, samples, uiFont]);

  const chartTitle = pointsTruncated
    ? t("上下文走势（最近 {shown} / {total} 次）", { shown: samples.length, total: summary.points_total })
    : t("上下文走势");

  return <div className={styles.root}>
    <div className={styles.tiles}>{tiles.map(([label, value, detail]) =>
      <StatCard key={label} label={label} value={value} detail={detail} />)}</div>
    <TitledCard title={chartTitle}>
      {samples.length > 0
        ? <EChart option={option} className={styles.chart} />
        : <EmptyState>{t("暂无上下文数据")}</EmptyState>}
    </TitledCard>
  </div>;
}
