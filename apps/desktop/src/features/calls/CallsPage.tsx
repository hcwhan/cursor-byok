//! Loads a server-filtered page and full-scope summary of call records, refreshing while visible.
import { useLocation } from "react-router-dom";
import { useEffect, useRef, useState } from "react";
import { useKeepAliveContext } from "keepalive-for-react";
import { CallFiltersDialog } from "./CallFiltersDialog";
import { CallList } from "./CallList";
import { CallTimeline } from "./CallTimeline";
import { ModelPricesCard } from "./ModelPricesCard";
import {
  callPageQuery,
  callSummaryQuery,
  EMPTY_CALL_FILTERS,
  readCallPage,
  type CallFilters,
  type CallRangePreset,
} from "./callPagination";
import { PageActions } from "../../shell/PageActions";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { Select, type SelectOption } from "../../shared/ui/Select";
import { PageContent } from "../../shell/layout/PageContent";
import { api, type CallFilterAgent, type CallScopeSummary, type CallStatus, type LlmCall } from "../../shared/api";
import { appStore, useAppStore } from "../../shared/store/appStore";
import styles from "./CallList.module.scss";

const CALL_REFRESH_INTERVAL_MS = 2_000;
const STATUSES: CallStatus[] = ["all", "failed", "success", "error", "interrupted", "cancelled", "running"];

type View = { filters: CallFilters; page: number; cutoff?: number };
type Page = { view: View; calls: LlmCall[]; summary: CallScopeSummary | null; hasMore: boolean; cutoff: number };

function agentOptionLabel(agent: CallFilterAgent): string {
  if (agent.run_kind === "subagent") {
    return `${agent.subagent_kind || t("子代理")} (${agent.calls})`;
  }
  if (agent.run_kind === "root") {
    return `${t("主代理")} (${agent.calls})`;
  }
  return `${t("未记录代理")} (${agent.calls})`;
}

export function CallsPage() {
  const { theme } = useAppStore();
  const { active } = useKeepAliveContext();
  const location = useLocation();
  const previousRouteQuery = useRef("");
  const params = new URLSearchParams(location.search);
  const selected = params.get("call");
  const dark = theme === "default-dark";
  const [view, setView] = useState<View>({ filters: EMPTY_CALL_FILTERS, page: 1 });
  const [data, setData] = useState<Page | null>(null);
  const [failure, setFailure] = useState<{ view: View; message: string } | null>(null);
  const [editing, setEditing] = useState(false);

  useEffect(() => {
    if (!active || location.pathname !== "/calls") return;
    const p = new URLSearchParams(location.search);
    const q = p.get("q") ?? p.get("call") ?? "";
    const status = STATUSES.find(s => s === p.get("status")) ?? "all";
    const routeFilter = p.has("q") || p.has("call") || p.has("status");
    const reset = Boolean(previousRouteQuery.current);
    previousRouteQuery.current = routeFilter ? location.search : "";
    if (routeFilter || reset) {
      setView({
        filters: { ...EMPTY_CALL_FILTERS, range: routeFilter ? "all" : "today", q, status },
        page: 1,
      });
    }
  }, [location.key, location.pathname, location.search, active]);

  useEffect(() => void appStore.refreshModelPrices(), []);

  useEffect(() => {
    if (!active) return;
    const controller = new AbortController();
    let inFlight = false;
    const refresh = async () => {
      if (inFlight || controller.signal.aborted || document.visibilityState !== "visible") return;
      inFlight = true;
      const cutoff = view.cutoff ?? Date.now();
      const pageQuery = callPageQuery(view.filters, view.page, cutoff);
      const summaryQuery = callSummaryQuery(view.filters, cutoff);
      const emptyWindow = pageQuery.from_ms != null && pageQuery.to_ms != null && pageQuery.from_ms > pageQuery.to_ms;
      try {
        const [rows, summary] = emptyWindow
          ? [[], null]
          : await Promise.all([
            api.calls(pageQuery, controller.signal),
            api.callsSummary(summaryQuery, controller.signal),
          ]);
        if (!controller.signal.aborted) {
          setData({ view, cutoff, summary, ...readCallPage(rows) });
          setFailure(null);
        }
      } catch (cause) {
        if (!controller.signal.aborted) {
          setFailure({ view, message: cause instanceof Error ? cause.message : String(cause) });
        }
      } finally {
        inFlight = false;
      }
    };

    void refresh();
    const interval = view.page === 1 ? window.setInterval(refresh, CALL_REFRESH_INTERVAL_MS) : undefined;
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      controller.abort();
      window.clearInterval(interval);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [active, view]);

  const current = data?.view === view ? data : null;
  const error = failure?.view === view ? failure.message : null;
  const calls = current?.calls ?? [];
  const summary = current?.summary ?? data?.summary ?? null;
  const advancedCount = [
    view.filters.status !== "all" ? view.filters.status : "",
    view.filters.range === "custom" ? (view.filters.from || view.filters.to) : "",
    view.filters.error_kind,
    view.filters.q.trim(),
  ].filter(Boolean).length;

  const apply = (filters: CallFilters) => {
    setView({ filters, page: 1 });
    setEditing(false);
  };

  const rangeOptions: SelectOption[] = [
    { value: "today", label: t("今天") },
    { value: "7d", label: t("近 7 天") },
    { value: "30d", label: t("近 30 天") },
    { value: "all", label: t("全部时间") },
    ...(view.filters.range === "custom" ? [{ value: "custom", label: t("自定义") }] : []),
  ];

  const modelOptions: SelectOption[] = [
    { value: "", label: t("全部模型") },
    ...(summary?.models ?? []).map(item => ({
      value: item.model_id,
      label: `${item.display_name} (${item.calls})`,
    })),
  ];
  if (view.filters.model && !modelOptions.some(option => option.value === view.filters.model)) {
    modelOptions.push({ value: view.filters.model, label: view.filters.model });
  }

  const conversationOptions: SelectOption[] = [
    { value: "", label: t("全部会话") },
    ...(summary?.conversations ?? []).map(item => ({
      value: item.conversation_id,
      label: `${item.conversation_id.slice(0, 8)} · ${t("{count} 次", { count: item.calls })}`,
    })),
  ];
  if (view.filters.conversation_id && !conversationOptions.some(option => option.value === view.filters.conversation_id)) {
    conversationOptions.push({
      value: view.filters.conversation_id,
      label: view.filters.conversation_id.slice(0, 12),
    });
  }

  const agentOptions: SelectOption[] = [
    { value: "", label: t("全部代理") },
    ...(summary?.agents ?? []).map(item => ({
      value: item.value,
      label: agentOptionLabel(item),
    })),
  ];
  if (view.filters.agent && !agentOptions.some(option => option.value === view.filters.agent)) {
    agentOptions.push({ value: view.filters.agent, label: view.filters.agent });
  }

  return <>
    <PageActions>
      <Select
        value={view.filters.range}
        ariaLabel={t("时间范围")}
        onChange={value => {
          const range = value as CallRangePreset;
          if (range === "custom") {
            setEditing(true);
            return;
          }
          apply({ ...view.filters, range, from: "", to: "" });
        }}
        options={rangeOptions}
      />
      <Select
        value={view.filters.model}
        ariaLabel={t("筛选模型")}
        onChange={model => apply({ ...view.filters, model })}
        options={modelOptions}
      />
      <Select
        value={view.filters.conversation_id}
        ariaLabel={t("筛选会话")}
        onChange={conversation_id => apply({ ...view.filters, conversation_id })}
        options={conversationOptions}
      />
      <Select
        value={view.filters.agent}
        ariaLabel={t("筛选代理")}
        onChange={agent => apply({ ...view.filters, agent })}
        options={agentOptions}
      />
      <Button size="small" aria-haspopup="dialog" onClick={() => setEditing(true)}>
        {advancedCount ? t("筛选（{count}）", { count: advancedCount }) : t("筛选")}
      </Button>
    </PageActions>
    {editing && active && <CallFiltersDialog filters={view.filters} onApply={apply} onClose={() => setEditing(false)} />}
    <PageContent key={JSON.stringify(view)} title={t("调用")} sections={[
      ...((summary?.total_calls ?? calls.length) > 0
        ? [{ key: "timeline", estimatedHeight: 400, content: <CallTimeline calls={calls} summary={current?.summary ?? null} dark={dark} /> }]
        : []),
      ...(error ? [{ key: "error", estimatedHeight: 75, content: <Card className={styles.empty}><span role="alert">{error}</span></Card> }] : []),
      ...(current || !error ? [{
        key: "calls",
        estimatedHeight: 2_500,
        content: current
          ? <CallList
            calls={calls}
            dark={dark}
            selected={selected}
            pagination={{
              page: view.page,
              hasMore: current.hasMore,
              total: current.summary?.total_calls ?? null,
              onPrev: () => setView({ ...view, page: view.page - 1, cutoff: view.page === 2 ? undefined : view.cutoff }),
              onNext: () => setView({ ...view, page: view.page + 1, cutoff: current.cutoff }),
            }}
          />
          : <Card className={styles.empty}><span role="status">{t("正在加载记录…")}</span></Card>,
      }] : []),
      { key: "prices", estimatedHeight: 220, content: <ModelPricesCard calls={calls} /> },
    ]} />
  </>;
}
