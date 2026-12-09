//! Names call outcomes and formats measurements consistently across rows and details.
export const CALL_ERROR_KINDS = [
  "authentication", "rate_limit", "context_overflow", "stream_interrupted",
  "cancelled", "interrupted", "timeout", "protocol", "provider", "cursor_official",
  "store", "internal",
] as const;

export function callErrorLabel(kind: string | null) {
  switch (kind) {
    case "authentication": return t("鉴权失败");
    case "rate_limit": return t("上游限流");
    case "context_overflow": return t("超出上下文窗口");
    case "stream_interrupted": return t("响应流中途断开");
    case "cancelled": return t("已取消");
    case "interrupted": return t("已中断");
    case "timeout": return t("请求超时");
    case "protocol": return t("响应协议错误");
    case "provider": return t("上游错误");
    case "cursor_official": return t("Cursor 官方上游错误");
    case "store": return t("存储错误");
    case "internal": return t("内部错误");
    default: return kind ? t("未分类错误") : null;
  }
}

export function callStatusLabel(status: string) {
  switch (status) {
    case "all": return t("全部状态");
    case "failed": return t("失败");
    case "completed":
    case "success": return t("成功");
    case "error": return t("错误");
    case "interrupted": return t("已中断");
    case "cancelled": return t("已取消");
    case "running": return t("运行中");
    default: return status;
  }
}

export function formatCallBytes(value: number | null | undefined) {
  if (value == null) return "—";
  if (value < 1024) return `${value} B`;
  if (value < 1024 ** 2) return `${(value / 1024).toFixed(1)} KB`;
  return `${(value / 1024 ** 2).toFixed(2)} MB`;
}
