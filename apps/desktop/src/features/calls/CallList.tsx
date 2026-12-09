//! Lists calls newest first, one compact row each, expanding a row in place into its details.
import { EmptyState } from "../../shared/ui/EmptyState";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { useEffect, useState, type KeyboardEvent } from "react";
import type { LlmCall } from "../../shared/api";
import { Card } from "../../shared/ui/Card";
import { Icon } from "../../shared/ui/Icon";
import { TooltipTrigger } from "../../shared/ui/TooltipTrigger";
import { chevronRightIcon, providerIcon } from "../../shared/ui/icons";
import { modelLogo } from "../../shared/utils/brandIcons";
import { ConversationCostPanel } from "./ConversationCostPanel";
import { TextButton } from "../../shared/ui/TextButton";
import { flatColorSalesPerformanceIcon } from "../../shared/ui/icons";
import { CallDetails } from "./CallDetails";
import { TokenBar } from "./TokenBar";
import { agentLabel, compactTokens, duration, isFailed, outputSpeed, tokenTotal } from "./tokenParts";
import { callTokens } from "./callMetrics";
import { callErrorLabel, formatCallBytes } from "./callDiagnostics";
import styles from "./CallList.module.scss";

function when(ms: number) {
  const date = new Date(ms);
  const time = date.toLocaleTimeString(undefined, { hour12: false });
  return date.toDateString() === new Date().toDateString()
    ? time
    : `${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")} ${time.slice(0, 5)}`;
}

const count = (value: number | null) => value ? compactTokens(value) : "—";

export function CallList({ calls, dark, selected }: { calls: LlmCall[]; dark: boolean; selected?:string|null }) {
  const [open, setOpen] = useState<string | null>(selected ?? null);
  const [costId,setCostId] = useState<string|null>(null);
  useEffect(()=>setOpen(selected ?? null),[selected]);
  const scale = Math.max(0, ...calls.map(tokenTotal));

  if (calls.length === 0) return <Card className={styles.card}><EmptyState>{t("暂无调用记录")}</EmptyState></Card>;

  return <Card className={styles.card}>
    <div className={styles.list} role="list">
      <div className={[styles.grid, styles.header].join(" ")} aria-hidden>
        <span />
        <span>{t("时间")}</span>
        <span>{t("代理")}</span>
        <span>{t("模型")}</span>
        <span className={styles.barColumn}>{t("Token 构成")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("输入")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("缓存读取")}</span>
        <span className={[styles.number, styles.mid].join(" ")}>{t("输出")}</span>
        <span className={[styles.number, styles.wide].join(" ")}>{t("首字")}</span>
        <span className={styles.number}>{t("耗时")}</span>
        <span className={[styles.number, styles.wide].join(" ")}>{t("速度")}</span>
        <span />
        <span className={styles.number}>{t("合计")}</span>
      </div>
      {calls.map(call => <CallRow key={call.call_id} call={call} scale={scale} dark={dark}
        open={open === call.call_id} onCost={()=>setCostId(call.conversation_id)} onToggle={() => setOpen(current => current === call.call_id ? null : call.call_id)} />)}
    </div>
    {costId && <ConversationCostPanel id={costId} onClose={()=>setCostId(null)} />}
  </Card>;
}

function CallRow({ call, scale, dark, open, onToggle, onCost }: { call: LlmCall; scale: number; dark: boolean; open: boolean; onToggle: () => void; onCost:()=>void }) {
  const failed = isFailed(call);
  const running = call.status === "running";
  const category = callErrorLabel(call.error_kind ?? (failed ? call.status : null));
  const io = t("排队 {queue} · 请求 {request} · 响应 {response} · 事件 {events}", {
    queue: duration(call.queue_ms ?? null),
    request: formatCallBytes(call.request_bytes),
    response: formatCallBytes(call.response_bytes),
    events: call.stream_event_count?.toLocaleString() ?? "—",
  });
  const tokens = callTokens(call);
  const speed = outputSpeed(call);
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    onToggle();
  };
  const bar = <TokenBar call={call} scale={scale} dark={dark} />;
  return <div role="listitem" className={[styles.item, open && styles.open].filter(Boolean).join(" ")}>
    <div className={styles.summaryRow}>
    <div role="button" tabIndex={0} aria-expanded={open} className={[styles.grid, styles.row].join(" ")} onClick={onToggle} onKeyDown={onKeyDown}>
      <span className={styles.lead}>
        {running ? <span className={styles.pulse} /> : <Icon icon={chevronRightIcon} size="1em" className={styles.chevron} />}
      </span>
      <span className={styles.muted}>{when(call.created_at_ms)}</span>
      <span><StatusBadge tone={call.run_kind === "subagent" ? "accent" : "neutral"}>{agentLabel(call)}</StatusBadge></span>
      <span className={styles.model}>
        <span className={styles.modelLine} title={call.model_id}>
          <Icon className={styles.modelLogo} mask={modelLogo({ model_id: call.model_id, base_url: call.provider_url })} icon={providerIcon} size="1em" />
          <span className={styles.modelName}>{call.display_name}</span>
          {call.route === "cursor_official" && <span className={styles.route}>{t("Cursor 官方")}</span>}
          <span className={styles.faint}>{call.conversation_id?.slice(0, 8)}</span>
        </span>
        <span className={styles.inlineBar}>{bar}</span>
      </span>
      <span className={styles.barColumn}>{bar}</span>
      <span className={[styles.number, styles.mid].join(" ")}>{count(tokens.input)}</span>
      <span className={[styles.number, styles.mid].join(" ")}>{count(tokens.read)}</span>
      <span className={[styles.number, styles.mid].join(" ")}>{count(tokens.output)}</span>
      <span className={[styles.number, styles.wide].join(" ")}>{duration(call.ttft_ms)}</span>
      <span className={styles.number}>{duration(call.duration_ms)}</span>
      <span className={[styles.number, styles.wide].join(" ")}>{speed === null ? "—" : speed.toFixed(0)}</span>
      <span className={styles.mark}>
        {failed && <TooltipTrigger label={[category, call.http_status && `HTTP ${call.http_status}`, call.error_message].filter(Boolean).join("\n")}>
          <span className={styles.errorDot} role="img" aria-label={t("失败")} />
        </TooltipTrigger>}
      </span>
      <span className={[styles.number, styles.total].join(" ")}>{count(tokenTotal(call))}</span>
      <span className={styles.diagnostics}>
        {category && <span className={styles.category}>{category}</span>}
        <span>{io}</span>
      </span>
    </div>
    <span className={styles.costAction}>{call.conversation_id && <TooltipTrigger label={t("会话成本剖析")}>
      <TextButton aria-label={t("剖析会话 {id}",{id:call.conversation_id})} onClick={onCost}><Icon icon={flatColorSalesPerformanceIcon} size="1.1em" /></TextButton>
    </TooltipTrigger>}</span></div>
    {open && <CallDetails call={call} dark={dark} />}
  </div>;
}
