//! Downloads an in-memory response without navigating away or leaking the diagnostic data to another origin.
import { api } from "../api.ts";
export function downloadJson(name: string, value: unknown) {
  const blob = new Blob([JSON.stringify(value, null, 2)], { type: "application/json" });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = name.replace(/[^\w.-]/g, "_").slice(0, 160) + ".json";
  document.body.append(link);
  try {
    link.click();
  } finally {
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  }
}
export async function exportDiagnosticPack(id: string) {
  const pack = await api.diagnosticPack(id);
  if (pack.redacted !== true || pack.conversation_id !== id) throw new Error(t("诊断包未通过脱敏或会话校验，已取消导出"));
  downloadJson("diagnostic-" + id, pack);
}
export function copyJson(value: unknown) {
  const text = JSON.stringify(value, null, 2);
  return "__TAURI_INTERNALS__" in window ? api.copyCursorText(text) : navigator.clipboard.writeText(text);
}
