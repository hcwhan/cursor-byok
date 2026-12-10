//! Shows and exports a single server-generated operational snapshot, never a client-side dump of settings.
import { useNavigate } from "react-router-dom";
import { useKeepAliveContext } from "keepalive-for-react";
import { api, type Snapshot } from "../../shared/api";
import { callsLocation } from "../../shared/commands/registry";
import { useOperatorRevision } from "../../shared/store/operatorViews";
import { useResource } from "../../shared/store/useResource";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { ResourceState } from "../../shared/ui/ResourceState";
import { StatCard } from "../../shared/ui/StatCard";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { Table } from "../../shared/ui/Table";
import { TextButton } from "../../shared/ui/TextButton";
import { useMessage } from "../../shared/ui/message";
import { copyJson, downloadJson } from "../../shared/utils/jsonExport";
import { count, ms, percent } from "../../shared/utils/measurements";
import { PageContent } from "../../shell/layout/PageContent";
import { PageActions } from "../../shell/PageActions";
import { callErrorLabel } from "../calls/callDiagnostics";
import { modeLabel } from "../models/FaultPanel";
import ui from "../../styles/Operator.module.scss";

function uptime(ms: number) {
  const minutes = Math.floor(ms / 60000), hours = Math.floor(minutes / 60);
  if (hours >= 24) return t("{days} 天 {hours} 小时", { days: Math.floor(hours / 24), hours: hours % 24 });
  return t("{hours} 小时 {minutes} 分钟", { hours, minutes: minutes % 60 });
}
function gates(data: Snapshot) {
  return [
    [t("详细模式"), data.gates.detailed_logging],
    [t("语义搜索"), data.gates.semantic_search],
    [t("缓存预热"), data.gates.cache_warmup],
    [t("极简模式"), data.gates.minimal_mode],
    [t("外部 API"), data.gates.external_api],
  ] as const;
}
export function SnapshotPage() {
  const { active } = useKeepAliveContext(), navigate = useNavigate(), notify = useMessage();
  const resource = useResource(active ? "snapshot" : null, api.snapshot, useOperatorRevision(), 15000);
  const data = resource.data, a = data?.activity, service = data?.service;
  const copy = async () => {
    if (!data) return;
    try {
      await copyJson(data);
      notify(t("已复制 AI 态势 JSON"));
    } catch (e) {
      notify(e instanceof Error ? e.message : String(e));
    }
  };
  return (
    <>
      <PageActions>
        <Button size="small" disabled={!data} onClick={() => void copy()}>{t("复制 AI 态势 JSON")}</Button>
        <Button size="small" disabled={!data} onClick={() => data && downloadJson("snapshot-" + data.generated_at_ms, data)}>
          {t("导出 JSON")}
        </Button>
      </PageActions>
      <PageContent
        title={t("态势快照")}
        sections={!data || !a || !service
          ? [{ key: "state", estimatedHeight: 100, content: <ResourceState {...resource} /> }]
          : [
            {
              key: "health",
              estimatedHeight: 175,
              content: (
                <div className={ui.stack}>
                  <div className={ui.spread}>
                    <div className={ui.row}>
                      <StatusBadge tone="success">{t("服务在线")}</StatusBadge>
                      {!service.active_fault_rules && <StatusBadge>{t("没有活动演练")}</StatusBadge>}
                      <span>v{data.version}</span>
                    </div>
                    <time className={ui.caption} dateTime={new Date(data.generated_at_ms).toISOString()}>
                      {t("采集于 {time}", {
                        time: new Date(data.generated_at_ms).toLocaleString(document.documentElement.lang),
                      })}
                    </time>
                  </div>
                  {service.active_fault_rules > 0 && (
                    <div className={ui.warning}>
                      <strong>{t("有 {count} 条活动故障规则", { count: service.active_fault_rules })}</strong>
                      <TextButton onClick={() => navigate("/harness/cursor?panel=faults")}>{t("管理演练")}</TextButton>
                    </div>
                  )}
                  <div className={ui.stats}>
                    <StatCard
                      label={t("服务运行时间")}
                      value={uptime(service.uptime_ms)}
                      detail={t("远程设备：{count}", { count: service.remote_devices })}
                    />
                    <StatCard
                      label={t("运行中的任务")}
                      value={count(a.running_runs)}
                      detail={
                        <TextButton onClick={() => navigate("/calls?status=running")}>
                          {t("进行中的调用：{count}", { count: a.running_calls })}
                        </TextButton>
                      }
                    />
                    <StatCard
                      label={t("近 24 小时调用")}
                      value={count(a.calls_24h)}
                      detail={t("近 1 小时：{calls} 次 · {chats} 个会话", {
                        calls: a.calls_1h,
                        chats: a.active_conversations_1h,
                      })}
                    />
                    <StatCard
                      label={t("追踪丢帧")}
                      value={count(service.trace_dropped_events)}
                      detail={t("近 24 小时异常：{count}", { count: a.error_calls_24h })}
                      detailTone={a.error_calls_24h ? "warning" : "muted"}
                    />
                  </div>
                </div>
              ),
            },
            {
              key: "providers",
              estimatedHeight: 380,
              content: (
                <Card className={ui.panel}>
                  <Table
                    label={t("供应商健康（24 小时）")}
                    rows={data.providers}
                    rowKey={(p) => p.model_hash}
                    columns={[
                      {
                        label: t("供应商 / 模型"),
                        cell: (p) => (
                          <div className={ui.stack}>
                            <strong>{p.display_name}</strong>
                            <small>{p.group_name || p.provider_type}</small>
                            {p.fault_mode && <StatusBadge tone="warn">{modeLabel(p.fault_mode)}</StatusBadge>}
                          </div>
                        ),
                      },
                      { label: t("调用次数"), cell: (p) => count(p.calls_24h), numeric: true },
                      {
                        label: t("成功率"),
                        cell: (p) => percent(p.success_rate_24h),
                        numeric: true,
                      },
                      { label: "P50 TTFT", cell: (p) => ms(p.p50_ttft_ms_24h), numeric: true },
                      {
                        label: "P95 TTFT",
                        cell: (p) => ms(p.p95_ttft_ms_24h),
                        numeric: true,
                      },
                      { label: t("缓存命中率"), cell: (p) => percent(p.cache_read_ratio_24h), numeric: true },
                      {
                        label: t("总令牌"),
                        cell: (p) => count(p.total_tokens_24h),
                        numeric: true,
                      },
                    ]}
                  />
                </Card>
              ),
            },
            {
              key: "errors",
              estimatedHeight: 155,
              content: (
                <Card className={ui.panel}>
                  <Table
                    label={t("错误热点")}
                    rows={a.top_errors_24h}
                    rowKey={(e) => e.error_kind}
                    empty={t("近 24 小时没有错误")}
                    columns={[
                      { label: t("错误热点"), cell: (e) => callErrorLabel(e.error_kind) },
                      {
                        label: t("次数"),
                        cell: (e) => count(e.count),
                        numeric: true,
                      },
                      {
                        label: t("示例错误"),
                        cell: (e) => e.sample_message || "—",
                      },
                      {
                        label: t("示例调用"),
                        cell: (e) =>
                          e.sample_call_id
                            ? (
                              <TextButton onClick={() => navigate(callsLocation(e.sample_call_id, e.sample_call_id))}>
                                {e.sample_call_id}
                              </TextButton>
                            )
                            : "—",
                      },
                    ]}
                  />
                </Card>
              ),
            },
            {
              key: "gates",
              estimatedHeight: 255,
              content: (
                <Card className={ui.panel}>
                  <Table
                    label={t("功能开关")}
                    rows={[...gates(data), [t("手机遥控"), service.remote_enabled] as const]}
                    rowKey={(r) => r[0]}
                    columns={[
                      { label: t("功能开关"), cell: (r) => r[0] },
                      {
                        label: t("状态"),
                        cell: (r) => (
                          <StatusBadge tone={r[1] ? "success" : "neutral"}>{r[1] ? t("已开启") : t("已关闭")}</StatusBadge>
                        ),
                      },
                    ]}
                  />
                  <p className={ui.caption}>
                    {t("预设：{count} 个 · 当前：{active}", {
                      count: data.presets.total,
                      active: data.presets.active_preset_id ?? t("未激活"),
                    })}
                  </p>
                </Card>
              ),
            },
          ]}
      />
    </>
  );
}
