//! Expands one call in place into recorded facts, token makeup, and timing.
import type { LlmCall } from "../../shared/api";
import { CallFlamePanel } from "./CallFlamePanel";
import { Tabs } from "../../shared/ui/Tabs";
import ui from "../../styles/Operator.module.scss";
import { TokenBar } from "./TokenBar";
import { callErrorLabel, callStatusLabel, formatCallBytes } from "./callDiagnostics";
import { agentLabel, duration, isFailed, outputSpeed, positiveTokenParts, tokenColors, tokenLabel, tokenTotal } from "./tokenParts";
import styles from "./CallDetails.module.scss";

const joined = (...parts: Array<string | number | null | undefined | false>) =>
  parts.filter(part => part !== null && part !== undefined && part !== false && part !== "").join(" · ");
const grouped = (value: number | null) => value === null ? null : value.toLocaleString();

export function CallDetails({call,dark}:{call:LlmCall;dark:boolean}) {
  return <div className={[styles.root, isFailed(call) && styles.failed].filter(Boolean).join(" ")}><Tabs items={[
    {value:"facts",label:t("调用详情"),content:<CallFacts call={call} dark={dark}/>},
    {value:"flame",label:t("火焰图 / TTFT"),content:<CallFlamePanel call={call} dark={dark}/>},
  ]}/></div>;
}

function CallFacts({ call, dark }: { call: LlmCall; dark: boolean }) {
  const speed = outputSpeed(call);
  const category = callErrorLabel(call.error_kind ?? (isFailed(call) ? call.status : null));
  const facts: Array<[string, string | null, boolean?]> = [
    [t("时间"), new Date(call.created_at_ms).toLocaleString(undefined, {
      year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit", fractionalSecondDigits: 3, hour12: false })],
    [t("状态"), joined(callStatusLabel(call.status), call.finish_reason, call.http_status && `HTTP ${call.http_status}`)],
    [t("模型"), call.display_name === call.model_id ? call.model_id : `${call.display_name} → ${call.model_id}`],
    [t("思考强度"), joined(call.reasoning_effort, call.fast && "fast")],
    [t("上游"), joined(call.provider_type, call.provider_url)],
    [t("最终请求"), joined(call.request_type, call.request_url)],
    [t("路由"), call.route === "cursor_official" ? t("官方上游") : "BYOK"],
    [t("代理"), agentLabel(call)],
    [t("会话"), call.conversation_id],
    [t("运行"), call.route === "cursor_official" ? call.run_id : joined(call.run_id, `#${call.provider_call_index}`)],
    ["TTFB / TTFR", joined(duration(call.ttfb_ms), duration(call.ttfr_ms))],
    [t("首字 / 耗时"), joined(duration(call.ttft_ms), duration(call.duration_ms))],
    [t("输出速度"), speed === null ? null : `${speed.toFixed(1)} tok/s`],
    [t("排队耗时"), duration(call.queue_ms ?? null)],
    [call.route === "cursor_official" ? t("首个 Bidi 请求大小") : t("请求大小"), formatCallBytes(call.request_bytes)],
    [t("响应大小"), formatCallBytes(call.response_bytes)],
    [t("响应分块数"), call.stream_event_count?.toLocaleString() ?? "—"],
    [t("推理 Token"), grouped(call.reasoning_tokens)],
    [t("消息 / 工具"), call.route === "cursor_official" ? null : t("{messages} 条消息 · {tools} 个工具定义 · 发起 {launched} 次", {
      messages: call.message_count, tools: call.tool_count, launched: call.launched_tool_count ?? "—" })],
    ["Call ID", call.call_id],
    [t("错误分类"), category, true],
    [t("错误"), call.error_message, true],
  ];
  const parts = positiveTokenParts(call);
  const total = tokenTotal(call);
  const colors = tokenColors(dark);

  return <div className={ui.stack}>
    <dl className={styles.facts}>
      {facts.filter(([, value]) => value).map(([label, value, danger]) => <div key={label}>
        <dt>{label}</dt>
        <dd className={danger ? styles.danger : undefined}>{value}</dd>
      </div>)}
    </dl>

    {total !== null && total > 0 && parts.length > 0 && <section className={styles.section}>
      <h4>{t("Token 构成")}</h4>
      <TokenBar call={call} scale={total} dark={dark} thick />
      <div className={styles.legend}>
        {parts.map(({ part, value }) => <span key={part}>
          <i style={{ background: colors[part] }} />{tokenLabel(part)}
          <strong>{value.toLocaleString()}</strong>
          <small>{Math.round(value / total * 100)}%</small>
        </span>)}
      </div>
    </section>}
  </div>;
}
