//! Loads a server-filtered page of call records and refreshes the newest page while visible.
import { useLocation } from "react-router-dom";
import { useEffect, useRef, useState } from "react";
import { useKeepAliveContext } from "keepalive-for-react";
import { CallFiltersDialog } from "./CallFiltersDialog";
import { CallList } from "./CallList";
import { CallTimeline } from "./CallTimeline";
import { ModelPricesCard } from "./ModelPricesCard";
import { callStatusLabel } from "./callDiagnostics";
import { callPageQuery, EMPTY_CALL_FILTERS, readCallPage, type CallFilters } from "./callPagination";
import { PageActions } from "../../shell/PageActions";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { Select } from "../../shared/ui/Select";
import { PageContent } from "../../shell/layout/PageContent";
import { api, type CallStatus, type LlmCall } from "../../shared/api";
import { appStore, useAppStore } from "../../shared/store/appStore";
import styles from "./CallList.module.scss";

const CALL_REFRESH_INTERVAL_MS = 2_000;
const STATUSES: CallStatus[] = ["all", "failed", "success", "error", "interrupted", "cancelled", "running"];

type View = { filters: CallFilters; page: number; cutoff?: number };
type Page = { view: View; calls: LlmCall[]; hasMore: boolean; cutoff: number };

export function CallsPage() {
  const { theme } = useAppStore();
  const { active } = useKeepAliveContext();
  const location=useLocation();
  const previousRouteQuery=useRef("");
  const params=new URLSearchParams(location.search);
  const selected=params.get("call");
  const dark = theme === "default-dark";
  const [view, setView] = useState<View>({ filters: EMPTY_CALL_FILTERS, page: 1 });
  const [data, setData] = useState<Page | null>(null);
  const [failure, setFailure] = useState<{ view: View; message: string } | null>(null);
  const [editing, setEditing] = useState(false);

  useEffect(()=>{
    if (!active || location.pathname !== "/calls") return;
    const p=new URLSearchParams(location.search);
    const q=p.get("q") ?? p.get("call") ?? "";
    const status=STATUSES.find(s=>s===p.get("status")) ?? "all";
    const routeFilter=p.has("q") || p.has("call") || p.has("status");
    const reset=Boolean(previousRouteQuery.current);
    previousRouteQuery.current=routeFilter?location.search:"";
    if (routeFilter || reset) setView({filters:{...EMPTY_CALL_FILTERS,q,status},page:1});
  },[location.key,location.pathname,location.search,active]);

  useEffect(() => void appStore.refreshModelPrices(), []);

  useEffect(() => {
    if (!active) return;
    const controller = new AbortController();
    let inFlight = false;
    const refresh = async () => {
      if (inFlight || controller.signal.aborted || document.visibilityState !== "visible") return;
      inFlight = true;
      const cutoff = view.cutoff ?? Date.now();
      const query = callPageQuery(view.filters, view.page, cutoff);
      try {
        const rows = query.from_ms != null && query.to_ms != null && query.from_ms > query.to_ms
          ? [] : await api.calls(query, controller.signal);
        if (!controller.signal.aborted) {
          setData({ view, cutoff, ...readCallPage(rows) });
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
  const advancedCount = [view.filters.from, view.filters.to, view.filters.model.trim(), view.filters.error_kind, view.filters.q.trim()].filter(Boolean).length;
  const apply = (filters: CallFilters) => {
    setView({ filters, page: 1 });
    setEditing(false);
  };

  return <>
    <PageActions>
      <Select value={view.filters.status} ariaLabel={t("筛选状态")} onChange={status => apply({ ...view.filters, status: status as CallStatus })}
        options={STATUSES.map(value => ({ value, label: value === "failed" ? t("仅异常") : callStatusLabel(value) }))} />
      <Button size="small" aria-haspopup="dialog" onClick={() => setEditing(true)}>
        {advancedCount ? t("筛选（{count}）", { count: advancedCount }) : t("筛选")}
      </Button>
      <Button size="small" disabled={view.page === 1}
        onClick={() => setView({ ...view, page: view.page - 1, cutoff: view.page === 2 ? undefined : view.cutoff })}>{t("上一页")}</Button>
      <span className={styles.pageNumber} aria-live="polite">{t("第 {page} 页", { page: view.page })}</span>
      <Button size="small" disabled={!current?.hasMore}
        onClick={() => current && setView({ ...view, page: view.page + 1, cutoff: current.cutoff })}>{t("下一页")}</Button>
    </PageActions>
    {editing && active && <CallFiltersDialog filters={view.filters} onApply={apply} onClose={() => setEditing(false)} />}
    <PageContent key={JSON.stringify(view)} title={t("调用")} sections={[
      ...(calls.length ? [{ key: "timeline", estimatedHeight: 400, content: <CallTimeline calls={calls} dark={dark} /> }] : []),
      ...(error ? [{ key: "error", estimatedHeight: 75, content: <Card className={styles.empty}><span role="alert">{error}</span></Card> }] : []),
      ...(current || !error ? [{ key: "calls", estimatedHeight: 2_500, content: current
        ? <CallList calls={calls} dark={dark} selected={selected} />
        : <Card className={styles.empty}><span role="status">{t("正在加载记录…")}</span></Card> }] : []),
      { key: "prices", estimatedHeight: 220, content: <ModelPricesCard calls={calls} /> },
    ]} />
  </>;
}
