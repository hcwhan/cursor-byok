//! Inspects one conversation and exports only its server-redacted diagnostic response.
import { useState } from "react";
import { api, type ConversationCost } from "../../shared/api";
import { useResource } from "../../shared/store/useResource";
import { Button } from "../../shared/ui/Button";
import { Modal } from "../../shared/ui/Modal";
import { ResourceState } from "../../shared/ui/ResourceState";
import { StatCard } from "../../shared/ui/StatCard";
import { Table } from "../../shared/ui/Table";
import { useMessage } from "../../shared/ui/message";
import { exportDiagnosticPack } from "../../shared/utils/jsonExport";
import { count, money, ms, percent } from "../../shared/utils/measurements";
import ui from "../../styles/Operator.module.scss";

export function ConversationCostPanel({ id, onClose }: { id: string; onClose: () => void }) {
  const resource = useResource(id, (signal) => api.conversationCost(id, signal));
  const [busy, setBusy] = useState(false);
  const message = useMessage();
  const download = async () => {
    setBusy(true);
    try {
      await exportDiagnosticPack(id);
      message(t("已导出脱敏诊断包"));
    } catch (e) {
      message(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Modal
      open
      wide
      title={t("会话成本剖析")}
      onClose={onClose}
      closeLabel={t("关闭")}
      secondaryAction={
        <Button disabled={busy || !resource.data} onClick={() => void download()}>{t("导出脱敏诊断包")}</Button>
      }
    >
      {resource.data ? <CostView data={resource.data} /> : <ResourceState {...resource} />}
    </Modal>
  );
}
function CostView({ data }: { data: ConversationCost }) {
  return (
    <div className={ui.stack}>
      <p className={ui.caption}>{data.conversation_id}</p>
      <div className={ui.stats}>
        <StatCard
          label={t("调用次数")}
          value={count(data.call_count)}
          detail={t("{count} 次运行", { count: data.run_count })}
        />
        <StatCard
          label={t("输入 Token")}
          value={count(data.total_input_tokens)}
          detail={t("输出：{tokens}", { tokens: count(data.total_output_tokens) })}
        />
        <StatCard
          label={t("缓存命中率")}
          value={percent(data.cache_hit_ratio)}
          detail={t("读取 {read} · 写入 {write}", {
            read: count(data.total_cache_read_tokens),
            write: count(data.total_cache_write_tokens),
          })}
        />
        {data.costs_by_currency.map((c) => (
          <StatCard
            key={c.currency}
            label={t("估算费用")}
            value={money(c.total_cost, c.currency)}
            detail={t("按币种独立统计")}
          />
        ))}
      </div>
      {!data.costs_by_currency.length && <p className={ui.caption}>{t("该会话没有已定价的调用")}</p>}
      <Table
        label={t("模型热点")}
        rows={data.by_model}
        rowKey={(r) => JSON.stringify([r.model_hash, r.display_name, r.currency])}
        columns={[
          { label: t("模型热点"), cell: (r) => r.display_name },
          { label: t("调用次数"), cell: (r) => count(r.calls), numeric: true },
          { label: t("输入 Token"), cell: (r) => count(r.input_tokens), numeric: true },
          { label: t("缓存读取"), cell: (r) => count(r.cache_read_tokens), numeric: true },
          {
            label: t("缓存命中率"),
            cell: (r) => percent(r.input_tokens ? r.cache_read_tokens / r.input_tokens : null),
            numeric: true,
          },
          { label: t("输出 Token"), cell: (r) => count(r.output_tokens), numeric: true },
          { label: t("平均首字"), cell: (r) => ms(r.avg_ttft_ms), numeric: true },
          { label: t("费用"), cell: (r) => money(r.total_cost, r.currency), numeric: true },
        ]}
      />
      <Table
        label={t("工具热点")}
        rows={data.tool_hotspots}
        rowKey={(r) => r.tool_name}
        empty={t("此会话没有工具调用")}
        columns={[
          { label: t("工具热点"), cell: (r) => r.tool_name },
          { label: t("调用次数"), cell: (r) => count(r.invocations), numeric: true },
          { label: t("结果字节数"), cell: (r) => count(r.total_result_bytes), numeric: true },
          { label: t("平均耗时"), cell: (r) => ms(r.avg_duration_ms), numeric: true },
        ]}
      />
      <Table
        label={t("会话内调用")}
        rows={data.calls}
        rowKey={(r) => r.call_id}
        columns={[
          { label: t("会话内调用"), cell: (r) => r.call_id },
          { label: t("模型"), cell: (r) => r.model_display_name },
          { label: t("耗时"), cell: (r) => ms(r.duration_ms), numeric: true },
          { label: t("费用"), cell: (r) => money(r.estimated_cost, r.currency), numeric: true },
        ]}
      />
    </div>
  );
}
