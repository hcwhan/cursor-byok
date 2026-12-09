//! Displays measured request phases and, when recorded, individual response chunk intervals.
import type { EChartsCoreOption } from "echarts/core";
import { useMemo } from "react";
import { useNavigate } from "react-router-dom";
import { api, type CallFlame, type LlmCall } from "../../shared/api";
import { useResource } from "../../shared/store/useResource";
import { EmptyState } from "../../shared/ui/EmptyState";
import { ResourceState } from "../../shared/ui/ResourceState";
import { StatCard } from "../../shared/ui/StatCard";
import { Table } from "../../shared/ui/Table";
import { TextButton } from "../../shared/ui/TextButton";
import { count, ms, percent } from "../../shared/utils/measurements";
import { useChartTheme } from "../../shared/theme/useChartTheme";
import { EChart } from "../home/charts/EChart";
import { chunkBuckets, waterfall } from "./flameData";
import ui from "../../styles/Operator.module.scss";

function phaseName(name: string) {
  switch (name) {
    case "queue":
      return t("排队");
    case "ttfb":
      return t("首字节");
    case "first_event":
      return t("首个事件");
    case "first_valid":
      return t("首个有效响应");
    case "ttft":
      return t("首个文本 Token");
    case "stream":
      return t("流式输出");
    default:
      return name;
  }
}

export function CallFlamePanel({ call, dark }: { call: LlmCall; dark: boolean }) {
  const result = useResource(
    call.call_id + ":" + call.status,
    (signal) => api.flame(call.call_id, signal),
    0,
    call.status === "running" ? 3000 : 0,
  );
  return result.data ? <FlameView flame={result.data} dark={dark} /> : <ResourceState {...result} />;
}
function FlameView({ flame, dark }: { flame: CallFlame; dark: boolean }) {
  const navigate = useNavigate();
  const rows = useMemo(() => waterfall(flame.phases, flame.first_event_ms), [flame]);
  const { muted: ink, accent, grid: line } = useChartTheme(dark);
  const common = {
    darkMode: dark,
    animation: false,
    aria: { enabled: true },
    textStyle: { color: ink },
    grid: { left: 6, right: 25, top: 16, bottom: 6, containLabel: true },
    tooltip: { trigger: "axis", renderMode: "richText", confine: true },
  };
  const phases: EChartsCoreOption = {
    ...common,
    aria: { enabled: true, label: { description: t("阶段时间轴") } },
    xAxis: {
      type: "value",
      min: 0,
      axisLabel: { formatter: "{value} ms", color: ink },
      splitLine: { lineStyle: { color: line } },
    },
    yAxis: {
      type: "category",
      inverse: true,
      data: rows.map((p) => phaseName(p.name)),
      axisLabel: { color: ink },
      axisTick: { show: false },
      axisLine: { show: false },
    },
    tooltip: {
      ...common.tooltip,
      formatter: (params: unknown) => {
        const i = (params as { dataIndex: number }[])[0]?.dataIndex, p = rows[i];
        return p ? `${phaseName(p.name)}  ${ms(p.duration_ms)}\n${ms(p.start_ms)} → ${ms(p.end_ms)}` : "";
      },
    },
    series: [{
      type: "bar",
      stack: "phase",
      silent: true,
      barMaxWidth: 12,
      itemStyle: { color: "transparent" },
      emphasis: { disabled: true },
      data: rows.map((p) => p.start_ms),
    }, {
      type: "bar",
      stack: "phase",
      barMaxWidth: 12,
      itemStyle: { color: accent, borderRadius: [0, 4, 4, 0] },
      data: rows.map((p) => p.duration_ms),
    }],
  };
  const buckets = useMemo(() => chunkBuckets(flame.chunks), [flame.chunks]);
  const distribution: EChartsCoreOption = {
    ...common,
    aria: { enabled: true, label: { description: t("响应分块间隔") } },
    xAxis: {
      type: "category",
      data: ["≤10 ms", "10–50 ms", "50–100 ms", "100–500 ms", ">500 ms"],
      axisLabel: { color: ink, hideOverlap: true },
    },
    yAxis: { type: "value", minInterval: 1, axisLabel: { color: ink }, splitLine: { lineStyle: { color: line } } },
    series: [{
      name: t("分块数"),
      type: "bar",
      barMaxWidth: 18,
      itemStyle: { color: accent, borderRadius: [4, 4, 0, 0] },
      data: buckets,
    }],
  };
  return (
    <div className={ui.stack}>
      <div className={ui.stats}>
        <StatCard
          label={t("首字耗时")}
          value={ms(flame.ttft_ms)}
          detail={t("总耗时：{time}", { time: ms(flame.duration_ms) })}
        />
        <StatCard
          label={t("缓存命中率")}
          value={percent(flame.cache_hit_ratio)}
          detail={t("缓存读取：{tokens}", { tokens: count(flame.cache_read_tokens) })}
        />
        <StatCard
          label={t("首个有效响应")}
          value={ms(flame.ttfr_ms)}
          detail={t("首个事件：{time}", { time: ms(flame.first_event_ms) })}
        />
      </div>
      {rows.length ? <EChart option={phases} /> : <EmptyState>{t("没有可用的阶段时间")}</EmptyState>}
      <Table
        label={t("阶段时间轴")}
        rows={rows}
        rowKey={(r) => r.name}
        columns={[
          { label: t("阶段"), cell: (r) => phaseName(r.name) },
          { label: t("开始"), cell: (r) => ms(r.start_ms), numeric: true },
          { label: t("结束"), cell: (r) => ms(r.end_ms), numeric: true },
          { label: t("耗时"), cell: (r) => ms(r.duration_ms), numeric: true },
        ]}
      />
      <h4 className={ui.title}>{t("响应分块间隔")}</h4>
      {!flame.detailed
        ? (
          <EmptyState action={<TextButton onClick={() => navigate("/settings")}>{t("系统设置")}</TextButton>}>
            {t("此调用仅记录阶段时间。开启详细模式后，新调用会记录逐块耗时。")}
          </EmptyState>
        )
        : !flame.chunks.length
        ? <EmptyState>{t("尚无响应分块")}</EmptyState>
        : (
          <>
            <EChart option={distribution} />
            <Table
              label={t("逐块耗时")}
              rows={flame.chunks}
              rowKey={(r) => r.seq}
              columns={[
                { label: t("分块序号"), cell: (r) => count(r.seq) },
                { label: t("到达时间"), cell: (r) => ms(r.offset_ms), numeric: true },
                { label: t("间隔"), cell: (r) => ms(r.delta_ms), numeric: true },
                { label: t("字节"), cell: (r) => count(r.bytes), numeric: true },
              ]}
            />
          </>
        )}
    </div>
  );
}
