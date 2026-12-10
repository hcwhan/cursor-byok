//! Install and Google AI Ultra login controls shared by the plugin card and the Pi provider page.
import { useEffect, useState, useSyncExternalStore } from "react";
import { useKeepAliveContext } from "keepalive-for-react";
import { api, type PiRuntimeStatus } from "../../shared/api";
import { appStore } from "../../shared/store/appStore";
import { Button } from "../../shared/ui/Button";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { StatusBadge, type Tone } from "../../shared/ui/StatusBadge";
import { message } from "../../shared/ui/message";
import { formatBytes } from "../../shared/utils/formatBytes";
import styles from "../plugins/PluginManagementPage.module.scss";
import { createPiSession, piPollDelay, piStage } from "./piSession";

export const piSession = createPiSession(api, appStore.refresh);

export function usePiStatus() {
  const { active } = useKeepAliveContext();
  const snapshot = useSyncExternalStore(piSession.subscribe, piSession.getSnapshot);
  const delay = piPollDelay(snapshot.status);
  useEffect(() => {
    if (active) void piSession.reload();
  }, [active]);
  useEffect(() => {
    if (!active || !delay || snapshot.busy) return;
    const timer = window.setInterval(piSession.reload, delay);
    return () => window.clearInterval(timer);
  }, [active, delay, snapshot.busy]);
  return snapshot;
}

export type PiView = ReturnType<typeof usePiStatus>;

export function piStateLabel(pi: PiView) {
  switch (piStage(pi.status)) {
    case "reading": return pi.readError ? t("读取失败") : t("读取中…");
    case "uninitialized": return pi.status?.runtime.upgrade_available ? t("版本过低") : t("未安装");
    case "initializing": return t("安装中");
    case "failed": return t("安装失败");
    case "unsupported": return t("暂不支持");
    case "logged_out": return t("未登录");
    case "logging_in": return t("登录中");
    case "invalid": return t("登录已失效");
    case "ready": return t("已登录");
    case "connected": return t("已连接");
  }
}

export function PiBadge({ pi }: { pi: PiView }) {
  const stage = piStage(pi.status);
  const outdated = stage === "uninitialized" && !!pi.status?.runtime.upgrade_available;
  const tone: Tone = stage === "connected" || stage === "ready" ? "success"
    : stage === "failed" || (!pi.status && pi.readError) ? "danger"
    : stage === "invalid" || outdated ? "warn"
    : stage === "initializing" || stage === "logging_in" ? "accent"
    : "neutral";
  return <StatusBadge tone={tone}>{piStateLabel(pi)}</StatusBadge>;
}

async function openAuthorization(url: string) {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "https:" && parsed.protocol !== "http:") throw new Error("Invalid authorization URL");
    if ("__TAURI_INTERNALS__" in window) await api.openExternalUrl(url);
    else window.open(url, "_blank", "noopener,noreferrer");
  } catch {
    message(t("无法打开授权网页，请复制链接后在浏览器打开"), { duration: 5000 });
  }
}

export function startPiSignIn() {
  return piSession.startLogin(url => void openAuthorization(url));
}

export function PiAccessAction({ pi }: { pi: PiView }) {
  const disabled = !!pi.busy;
  const upgrade = !!pi.status?.runtime.upgrade_available;
  switch (piStage(pi.status)) {
    case "uninitialized":
    case "failed":
      return <Button size="small" variant="primary" disabled={disabled} onClick={() => void piSession.install()}>
        {pi.busy === "install" ? t("处理中…") : upgrade ? t("升级 Pi") : t("安装 Pi")}
      </Button>;
    case "initializing":
      return <Button size="small" disabled={disabled} onClick={() => void piSession.cancelInstall()}>{t("取消")}</Button>;
    case "logged_out":
    case "invalid":
      return <Button size="small" variant="primary" disabled={disabled} onClick={() => void startPiSignIn()}>
        {pi.busy === "login" ? t("处理中…") : t("登录 Google AI Ultra")}
      </Button>;
    case "logging_in":
      return <Button size="small" disabled={disabled} onClick={() => void piSession.cancelLogin()}>{t("取消登录")}</Button>;
    default: return null;
  }
}

export function PiAccessDetails({ pi }: { pi: PiView }) {
  const { status, busy } = pi;
  const stage = piStage(status);
  const error = pi.actionError || pi.readError || status?.runtime.error || status?.auth.error ||
    (status?.auth.state === "invalid" ? status.auth.reason : null);
  const upgradeNote = status && stage !== "initializing" && status.runtime.upgrade_available
    ? (status.runtime.installed_version
      ? t("检测到旧版 Pi {current}，需要升级到 {target}", { current: status.runtime.installed_version, target: status.runtime.version })
      : t("检测到旧版 Pi，需要升级到 {target}", { target: status.runtime.version }))
    : null;
  return <>
    {upgradeNote && <div className={styles.footerNote} role="status">{upgradeNote}</div>}
    {error && <div className={styles.entryError} role="alert">{error}</div>}
    {pi.readError && <div><Button size="small" disabled={!!busy} onClick={() => void piSession.reload()}>{t("重试")}</Button></div>}
    {status && stage === "initializing" && <InstallProgress runtime={status.runtime} />}
    {status && stage === "logging_in" && <LoginPrompt url={status.auth.auth_url} busy={!!busy} />}
  </>;
}

function InstallProgress({ runtime }: { runtime: PiRuntimeStatus }) {
  const { phase, total_bytes: total, downloaded_bytes: downloaded } = runtime;
  const percent = total && total > 0 ? Math.max(0, Math.min(100, Math.round(downloaded / total * 100))) : undefined;
  const stages = {
    checking: t("正在检查 Pi 运行时"),
    downloading: t("正在下载 Pi"),
    verifying: t("正在验证 Pi 下载文件"),
    installing: t("正在安装 Pi"),
    validating: t("正在验证 Pi 运行时"),
  };
  return <div className={styles.progressContent}>
    <strong role="status">{stages[phase ?? "checking"]}</strong>
    {phase === "downloading" && <>
      <div className={styles.progressBar} role="progressbar" aria-label={t("下载进度")} aria-valuenow={percent}>
        <div className={styles.progressFill} style={{ width: `${percent ?? 100}%` }} />
      </div>
      <span>{total
        ? t("已下载 {downloaded} / {total}", { downloaded: formatBytes(downloaded), total: formatBytes(total) })
        : t("已下载 {downloaded}", { downloaded: formatBytes(downloaded) })}</span>
    </>}
  </div>;
}

function LoginPrompt({ url, busy }: { url?: string | null; busy: boolean }) {
  const [callback, setCallback] = useState("");
  const copy = async (link: string) => {
    try {
      if ("__TAURI_INTERNALS__" in window) await api.copyCursorText(link);
      else await navigator.clipboard.writeText(link);
      message(t("已复制授权链接"));
    } catch {
      message(t("复制授权链接失败"), { duration: 5000 });
    }
  };
  return <div className={styles.progressContent}>
    <span>{t("请在浏览器完成授权。如果没有自动返回，请粘贴完整的回调链接。")}</span>
    {url && <div className={styles.piActions}>
      <Button size="small" onClick={() => void openAuthorization(url)}>{t("打开授权网页")}</Button>
      <Button size="small" onClick={() => void copy(url)}>{t("复制授权链接")}</Button>
    </div>}
    <form className={styles.piCallback} onSubmit={event => {
      event.preventDefault();
      const value = callback.trim();
      if (busy || !value) return;
      setCallback("");
      void piSession.submitCallback(value);
    }}>
      <FormField label={t("手动粘贴回调链接")}>
        <TextInput type="password" autoComplete="off" spellCheck={false} disabled={busy} value={callback} onChange={event => setCallback(event.target.value)} />
      </FormField>
      <Button size="small" type="submit" disabled={busy || !callback.trim()}>{t("提交")}</Button>
    </form>
  </div>;
}
