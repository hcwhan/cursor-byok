//! Expands one call in place: its facts, token makeup, and the recorded request and response.
import { TextButton } from "../../shared/ui/TextButton";
import { useEffect, useState } from "react";
import { api, type CallDetail, type LlmCall } from "../../shared/api";
import { Icon } from "../../shared/ui/Icon";
import { JsonEditor, formatStructuredText } from "../../shared/ui/JsonEditor";
import { copyIcon } from "../../shared/ui/icons";
import { useMessage } from "../../shared/ui/message";
import { CallFlamePanel } from "./CallFlamePanel";
import { Tabs } from "../../shared/ui/Tabs";
import ui from "../../styles/Operator.module.scss";
import { TokenBar } from "./TokenBar";
import { callErrorLabel, callStatusLabel, formatCallBytes } from "./callDiagnostics";
import { agentLabel, duration, isFailed, outputSpeed, tokenColors, tokenLabel, tokenParts, tokenTotal } from "./tokenParts";
import styles from "./CallDetails.module.scss";

type Preview = "headers" | "body" | "response" | "trace";

const joined = (...parts: Array<string | number | null | undefined | false>) =>
  parts.filter(part => part !== null && part !== undefined && part !== false && part !== "").join(" · ");
const grouped = (value: number | null) => value === null ? null : value.toLocaleString();
function useCopyCallText() {
  const showMessage = useMessage();
  return async (text: string) => {
    try {
      if (navigator.clipboard && !("__TAURI_INTERNALS__" in window)) {
        await navigator.clipboard.writeText(text);
      } else {
        await api.copyCursorText(text);
      }
      showMessage(t("已复制"));
    } catch (cause) {
      showMessage(cause instanceof Error ? cause.message : String(cause));
    }
  };
}

export function CallDetails({call,dark}:{call:LlmCall;dark:boolean}) {
  return <div className={[styles.root, isFailed(call) && styles.failed].filter(Boolean).join(" ")}><Tabs items={[
    {value:"facts",label:t("调用详情"),content:<CallFacts call={call} dark={dark}/>},
    {value:"flame",label:t("火焰图 / TTFT"),content:<CallFlamePanel call={call} dark={dark}/>},
  ]}/></div>;
}

function CallFacts({ call, dark }: { call: LlmCall; dark: boolean }) {
  const [detail, setDetail] = useState<CallDetail | null>(null);
  const [error, setError] = useState<string | null>(null);

  // Refetch when a running call settles so its recorded response is complete.
  useEffect(() => {
    let cancelled = false;
    setError(null);
    void api.call(call.call_id).then(value => { if (!cancelled) setDetail(value); })
      .catch(cause => { if (!cancelled) setError(cause instanceof Error ? cause.message : String(cause)); });
    return () => { cancelled = true; };
  }, [call.call_id, call.status]);

  const copy = useCopyCallText();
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
    [t("运行"), joined(call.run_id, `#${call.provider_call_index}`)],
    ["TTFB / TTFR", joined(duration(call.ttfb_ms), duration(call.ttfr_ms))],
    [t("首字 / 耗时"), joined(duration(call.ttft_ms), duration(call.duration_ms))],
    [t("输出速度"), speed === null ? null : `${speed.toFixed(1)} tok/s`],
    [t("排队耗时"), duration(call.queue_ms ?? null)],
    [call.route === "cursor_official" ? t("首个 Bidi 请求大小") : t("请求大小"), formatCallBytes(call.request_bytes)],
    [t("响应大小"), formatCallBytes(call.response_bytes)],
    [call.route === "cursor_official" ? t("响应分块数") : t("流事件数"), call.stream_event_count?.toLocaleString() ?? "—"],
    [t("推理 Token"), grouped(call.reasoning_tokens)],
    [t("消息 / 工具"), t("{messages} 条消息 · {tools} 个工具定义 · 发起 {launched} 次", {
      messages: call.message_count, tools: call.tool_count, launched: call.launched_tool_count ?? "—" })],
    ["Call ID", call.call_id],
    [t("错误分类"), category, true],
    [t("错误"), call.error_message, true],
  ];
  const parts = tokenParts(call).filter(({ value }) => value > 0);
  const total = tokenTotal(call);
  const colors = tokenColors(dark);

  return <div className={ui.stack}>
    <dl className={styles.facts}>
      {facts.filter(([, value]) => value).map(([label, value, danger]) => <div key={label}>
        <dt>{label}</dt>
        <dd className={danger ? styles.danger : undefined}>{value}</dd>
      </div>)}
    </dl>

    {total > 0 && <section className={styles.section}>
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

    <section className={styles.section}>
      <div className={styles.toolbar}>
        <h4>{t("请求与响应")}</h4>
        <span className={styles.spacer} />
        {detail && <>
          <TextButton
            onClick={() => void copy(JSON.stringify(detail, null, 2))}>
            <Icon icon={copyIcon} size="1em" />{t("复制诊断 JSON")}
          </TextButton>
          <TextButton href={api.callDiagnosticUrl(call.call_id)} download>
            {t("下载诊断 JSON")}
          </TextButton>
        </>}
      </div>
      {error ? <div className={styles.note}>{error}</div>
        : detail ? <TracePreview detail={detail} />
          : <div className={styles.note}>{t("正在加载记录…")}</div>}
    </section>
  </div>;
}

function headerLines(headers: unknown): Array<[string, string]> {
  if (Array.isArray(headers)) return headers.map(entry => Array.isArray(entry) ? [String(entry[0]), String(entry[1])] : ["", JSON.stringify(entry)]);
  if (headers && typeof headers === "object") return Object.entries(headers).map(([key, value]) => [key, typeof value === "string" ? value : JSON.stringify(value)]);
  return [];
}

function TracePreview({ detail }: { detail: CallDetail }) {
  const { request, response_chunks: chunks, cursor_trace: trace } = detail;
  const headers = headerLines(request?.headers);
  const tabs: Array<{ value: Preview; label: string }> = [
    ...(request ? [{ value: "headers" as const, label: t("请求头 {count}", { count: headers.length }) }, { value: "body" as const, label: t("请求体") }] : []),
    { value: "response", label: t("响应流") },
    ...(trace ? [{ value: "trace" as const, label: t("Grok Build 追踪") }] : []),
  ];
  const [tab, setTab] = useState<Preview>(tabs.find(item => item.value === "body") ? "body" : "response");
  const [raw, setRaw] = useState(false);
  const copy = useCopyCallText();

  const responseText = chunks.map(chunk => chunk.data).join("");
  const responseBytes = chunks.reduce((sum, chunk) => sum + chunk.byte_count, 0);
  const source = tab === "headers" ? headers.map(([key, value]) => `${key}: ${value}`).join("\n")
    : tab === "body" ? JSON.stringify(request?.body)
      : tab === "response" ? responseText
        : JSON.stringify(trace);
  const meta = tab === "headers" || tab === "body" ? request && formatCallBytes(request.byte_count)
    : tab === "response" ? chunks.length > 0 && joined(t("{count} 个分块", { count: chunks.length }), formatCallBytes(responseBytes),
      t("末块 +{time}", { time: duration(chunks.at(-1)?.received_offset_ms ?? null) }))
      : trace && joined(trace.trace.request_id, t("{count} 个工件", { count: trace.artifacts.length }));
  const text = raw ? source : formatStructuredText(source);
  const json = /^\s*[{[]/.test(source);
  const empty = tab === "response" ? chunks.length === 0 : tab !== "trace" && !request;

  return <div className={styles.preview}>
    <div className={styles.toolbar}>
      <div className={styles.segments} role="tablist">
        {tabs.map(item => <button key={item.value} type="button" role="tab" aria-selected={item.value === tab}
          onClick={() => { setTab(item.value); setRaw(false); }}>{item.label}</button>)}
      </div>
      {meta && <span className={styles.meta}>{meta}</span>}
      <span className={styles.spacer} />
      {!empty && tab !== "headers" && <TextButton onClick={() => setRaw(value => !value)}>
        {raw ? t("格式化") : t("原文")}
      </TextButton>}
      {!empty && <TextButton onClick={() => void copy(text)}>
        <Icon icon={copyIcon} size="1em" />{t("复制")}
      </TextButton>}
    </div>
    {tab === "trace" && trace?.artifacts.some(artifact => artifact.encoding === "omitted") &&
      <div className={styles.note}>{t("二进制载荷可能包含凭据，已省略原始内容，保留事件信息。")}</div>}
    {empty ? <div className={styles.emptyBody}>{t("未记录该内容。开启「详细记录」后，新的调用会保存请求与响应。")}</div>
      : tab === "headers" ? <div className={styles.headers}>
        {headers.map(([key, value], index) => <div key={`${key}-${index}`}><span>{key}</span><code>{value}</code></div>)}
      </div>
        : <JsonEditor key={`${tab}-${raw}`} ariaLabel={tabs.find(item => item.value === tab)?.label ?? ""} value={text}
          readOnly autoFormat={false} language={json ? "json" : "plaintext"}
          height={Math.min(420, Math.max(72, text.split("\n").length * 18 + 28))} />}
  </div>;
}
