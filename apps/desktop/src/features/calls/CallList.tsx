//! Lists calls newest first, one compact row each, expanding a row in place into its details.
import { useEffect, useMemo, useState, type KeyboardEvent } from "react";
import type { LlmCall, ModelPrice } from "../../shared/api";
import { useAppStore } from "../../shared/store/appStore";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { EmptyState } from "../../shared/ui/EmptyState";
import { Icon } from "../../shared/ui/Icon";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { TextButton } from "../../shared/ui/TextButton";
import { TooltipTrigger } from "../../shared/ui/TooltipTrigger";
import { chevronRightIcon, flatColorSalesPerformanceIcon, providerIcon } from "../../shared/ui/icons";
import { modelLogo } from "../../shared/utils/brandIcons";
import { formatMoney } from "../../shared/utils/numberFormat";
import { CallDetails } from "./CallDetails";
import { ConversationCostPanel } from "./ConversationCostPanel";
import { TokenBar } from "./TokenBar";
import { callErrorLabel } from "./callDiagnostics";
import { callCost } from "./modelPrices";
import { agentBadgeLabel, agentBadgeTooltip, compactTokens, duration, isFailed, outputSpeed, tokenParts, tokenTotal } from "./tokenParts";
import styles from "./CallList.module.scss";

function when(ms: number) {
  const date = new Date(ms);
  const time = date.toLocaleTimeString(undefined, { hour12: false });
  return date.toDateString() === new Date().toDateString()
    ? time
    : `${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")} ${time.slice(0, 5)}`;
}

const count = (value: number | null) => value == null ? "—" : compactTokens(value);

type PaginationProps = {
  page: number;
  hasMore: boolean;
  total: number | null;
  onPrev: () => void;
  onNext: () => void;
};

export function CallList({ calls, dark, selected, pagination }: {
  calls: LlmCall[];
  dark: boolean;
  selected?: string | null;
  pagination?: PaginationProps;
}) {
  const { modelPrices } = useAppStore();
  const [open, setOpen] = useState<string | null>(selected ?? null);
  const [costId, setCostId] = useState<string | null>(null);
  useEffect(() => setOpen(selected ?? null), [selected]);
  const scale = Math.max(0, ...calls.map(call => tokenTotal(call) ?? 0));
  const priceMap = useMemo(() => {
    const map = new Map<string, ModelPrice>();
    for (const entry of modelPrices) {
      if (entry.price) map.set(`${entry.provider_url}\0${entry.model_id}`, entry.price);
    }
    return map;
  }, [modelPrices]);

  if (calls.length === 0) return <Card className={styles.card}><EmptyState>{t("暂无调用记录")}</EmptyState></Card>;

  const showPager = pagination && (pagination.page > 1 || pagination.hasMore || (pagination.total ?? 0) > calls.length);

  return <Card className={styles.card}>
    <div className={styles.list} role="list">
      <div className={[styles.grid, styles.header].join(" ")} aria-hidden>
        <span />
        <span>{t("时间")}</span>
        <span>{t("代理")}</span>
        <span>{t("模型")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("输入")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("缓存读取")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("输出")}</span>
        <span className={[styles.number, styles.wide].join(" ")}>{t("首字")}</span>
        <span className={styles.number}>{t("耗时")}</span>
        <span className={[styles.number, styles.wide].join(" ")}>{t("速度")}</span>
        <span />
        <span className={styles.number}>{t("合计")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("费用")}</span>
      </div>
      {calls.map(call => {
        const price = priceMap.get(`${call.provider_url}\0${call.model_id}`) ?? null;
        return <CallRow
          key={call.call_id}
          call={call}
          price={price}
          scale={scale}
          dark={dark}
          open={open === call.call_id}
          onCost={() => setCostId(call.conversation_id)}
          onToggle={() => setOpen(current => current === call.call_id ? null : call.call_id)}
        />;
      })}
    </div>
    {showPager && <div className={styles.pager}>
      <span className={styles.pageInfo} aria-live="polite">
        {pagination.total !== null
          ? t("第 {page} 页 · 共 {total} 条", { page: pagination.page, total: pagination.total.toLocaleString() })
          : t("第 {page} 页", { page: pagination.page })}
      </span>
      <div className={styles.pagerButtons}>
        <Button size="small" disabled={pagination.page === 1} onClick={pagination.onPrev}>{t("上一页")}</Button>
        <Button size="small" disabled={!pagination.hasMore} onClick={pagination.onNext}>{t("下一页")}</Button>
      </div>
    </div>}
    {costId && <ConversationCostPanel id={costId} onClose={() => setCostId(null)} />}
  </Card>;
}

function CallRow({ call, price, scale, dark, open, onToggle, onCost }: {
  call: LlmCall;
  price: ModelPrice | null;
  scale: number;
  dark: boolean;
  open: boolean;
  onToggle: () => void;
  onCost: () => void;
}) {
  const failed = isFailed(call);
  const running = call.status === "running";
  const category = callErrorLabel(call.error_kind ?? (failed ? call.status : null));
  const parts = tokenParts(call);
  const tokenValue = (part: "input" | "read" | "output") => parts.find(item => item.part === part)?.value ?? null;
  const speed = outputSpeed(call);
  const cost = price ? formatMoney(price.currency, callCost(call, price)) : "—";
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    onToggle();
  };
  const bar = <TokenBar call={call} scale={scale} dark={dark} />;
  const agentBadge = <StatusBadge tone={call.run_kind === "subagent" ? "accent" : "neutral"}>{agentBadgeLabel(call)}</StatusBadge>;
  const subagentName = agentBadgeTooltip(call);
  return <div role="listitem" className={[styles.item, open && styles.open].filter(Boolean).join(" ")}>
    <div className={styles.summaryRow}>
      <div role="button" tabIndex={0} aria-expanded={open} className={[styles.grid, styles.row].join(" ")} onClick={onToggle} onKeyDown={onKeyDown}>
        <span className={styles.lead}>
          {running ? <span className={styles.pulse} /> : <Icon icon={chevronRightIcon} size="1em" className={styles.chevron} />}
        </span>
        <span className={styles.muted}>{when(call.created_at_ms)}</span>
        <span>
          {subagentName
            ? <TooltipTrigger label={subagentName}><span tabIndex={0}>{agentBadge}</span></TooltipTrigger>
            : agentBadge}
        </span>
        <span className={styles.model}>
          <span className={styles.modelLine} title={call.model_id}>
            <Icon className={styles.modelLogo} mask={modelLogo({ model_id: call.model_id, base_url: call.provider_url })} icon={providerIcon} size="1em" />
            <span className={styles.modelName}>{call.display_name}</span>
            {call.route === "cursor_official" && <span className={styles.route}>{t("官方上游")}</span>}
            {failed && category && <span className={styles.category}>{category}</span>}
            <span className={styles.faint}>{call.conversation_id?.slice(0, 8)}</span>
          </span>
          <span className={styles.inlineBar}>{bar}</span>
        </span>
        <span className={[styles.number, styles.mid].join(" ")}>{count(tokenValue("input"))}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{count(tokenValue("read"))}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{count(tokenValue("output"))}</span>
        <span className={[styles.number, styles.wide].join(" ")}>{duration(call.ttft_ms)}</span>
        <span className={styles.number}>{duration(call.duration_ms)}</span>
        <span className={[styles.number, styles.wide].join(" ")}>{speed === null ? "—" : speed.toFixed(0)}</span>
        <span className={styles.mark}>
          {failed && <TooltipTrigger label={[category, call.http_status && `HTTP ${call.http_status}`, call.error_message].filter(Boolean).join("\n")}>
            <span className={styles.errorDot} role="img" aria-label={t("失败")} />
          </TooltipTrigger>}
        </span>
        <span className={[styles.number, styles.total].join(" ")}>{count(tokenTotal(call))}</span>
        <span className={[styles.number, styles.mid, styles.cost].join(" ")}>{cost}</span>
      </div>
      <span className={styles.costAction}>{call.conversation_id && <TooltipTrigger label={t("会话成本剖析")}>
        <TextButton aria-label={t("剖析会话 {id}", { id: call.conversation_id })} onClick={onCost}><Icon icon={flatColorSalesPerformanceIcon} size="1.1em" /></TextButton>
      </TooltipTrigger>}</span>
    </div>
    {open && <CallDetails call={call} dark={dark} />}
  </div>;
}
