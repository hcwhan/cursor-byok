//! Warns about a stale http2 agent-host daemon that breaks BYOK models, then stops it on request.
import { useEffect, useId, useRef, useState } from "react";
import { api, type AgentHostStatus, type AgentHostStopPhase } from "../../shared/api";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { Icon } from "../../shared/ui/Icon";
import { Modal } from "../../shared/ui/Modal";
import { useMessage } from "../../shared/ui/message";
import { refreshIcon } from "../../shared/ui/icons";
import controls from "../../shared/ui/Controls.module.scss";
import styles from "./StaleDaemonPrompt.module.scss";

const STATUS_POLL_MS = 3_000;
const STOP_POLL_MS = 1_000;

const phaseText: Record<AgentHostStopPhase, (cause: string | null) => string> = {
  idle: () => t("正在关闭 Cursor"),
  prompted: () => t("正在关闭 Cursor"),
  closing: () => t("正在关闭 Cursor"),
  stopping: () => t("正在停止 daemon"),
  done: () => t("已完成，请重新打开 Cursor"),
  failed: (cause) => cause ? t("未完成：{reason}", { reason: cause }) : t("未完成"),
};

function errorText(cause: unknown) {
  return cause instanceof Error ? cause.message : String(cause);
}

export function StaleDaemonPrompt() {
  const message = useMessage();
  const descriptionId = useId();
  const failureId = useId();
  const [agentHost, setAgentHost] = useState<AgentHostStatus | null>(null);
  const [promptOpen, setPromptOpen] = useState(false);
  const [executing, setExecuting] = useState(false);
  const [stopError, setStopError] = useState<string | null>(null);
  const [failureOpen, setFailureOpen] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const promptHandled = useRef(false);
  const failureHandled = useRef(false);
  const stale = agentHost?.stale_daemon_http2 === true;
  const phase: AgentHostStopPhase = agentHost?.stop_phase ?? "idle";
  const finished = stopError !== null || phase === "done" || phase === "failed";
  const runObserved = agentHost?.stale_daemon_reason === "run_observed";

  useEffect(() => {
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refresh = async () => {
      try {
        const status = await api.cursorHarness();
        if (!disposed) setAgentHost(status.agent_host);
      } catch {
        // A local-server restart between polls recovers on the next one.
      }
      if (!disposed) timer = setTimeout(() => void refresh(), executing && !finished ? STOP_POLL_MS : STATUS_POLL_MS);
    };
    void refresh();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [executing, finished]);

  // The elapsed seconds and the stop attempt come from the server; this clock
  // only advances the count between status polls.
  useEffect(() => {
    if (!executing || finished) return;
    const timer = setInterval(() => setNow(Date.now()), 1_000);
    return () => clearInterval(timer);
  }, [executing, finished]);

  // The server raises this phase for each prompted risk and lowers it after a
  // stop or dismissal; the local flag only keeps one poll from reopening it.
  useEffect(() => {
    if (executing) return;
    if (stale && phase === "prompted") {
      if (promptHandled.current || promptOpen) return;
      promptHandled.current = true;
      setPromptOpen(true);
      return;
    }
    promptHandled.current = false;
    setPromptOpen(false);
  }, [executing, phase, promptOpen, stale]);

  // A stop that fails while the execution dialog is open reports there. A watch
  // failure happens after that dialog is gone, so it opens its own notice.
  useEffect(() => {
    if (phase !== "failed") {
      failureHandled.current = false;
      setFailureOpen(false);
      return;
    }
    if (executing) {
      failureHandled.current = true;
      return;
    }
    if (!failureHandled.current) {
      failureHandled.current = true;
      setFailureOpen(true);
    }
  }, [executing, phase]);

  const stop = () => {
    setPromptOpen(false);
    setStopError(null);
    setExecuting(true);
    void api.stopStaleDaemon().catch((cause) => setStopError(errorText(cause)));
  };
  const dismiss = () => {
    setPromptOpen(false);
    void api.dismissStaleDaemon().catch((cause) => message(errorText(cause)));
  };
  const closeExecution = () => {
    if (!finished) return;
    setExecuting(false);
    setStopError(null);
  };
  const displayPhase: AgentHostStopPhase = stopError ? "failed" : phase;
  const failureCause = stopError ?? agentHost?.last_stop?.error ?? agentHost?.last_stop?.reason ?? null;
  const startedAt = agentHost?.stop_started_at ?? null;
  const seconds = startedAt === null ? null : Math.max(0, Math.floor((now - startedAt) / 1_000));
  const attempt = agentHost?.stop_attempt ?? 0;
  const stageText = stopError
    ? phaseText.failed(failureCause)
    : displayPhase === "closing" && seconds !== null
      ? t("正在关闭 Cursor（已等待 {seconds} 秒，最多 30 秒）", { seconds })
      : displayPhase === "stopping"
        ? attempt > 0 && seconds !== null
          ? t("正在停止 daemon（第 {attempt} 次重试，已等待 {seconds} 秒，最多 60 秒）", { attempt, seconds })
          : t("正在停止 daemon")
        : phaseText[displayPhase](failureCause);

  return <>
    <ConfirmDialog
      open={promptOpen}
      title={t("检测到 http2 daemon")}
      cancelLabel={t("稍后")}
      confirmLabel={t("关闭 Cursor 并停止 daemon")}
      onCancel={dismiss}
      onConfirm={stop}
    >
      {runObserved && <p>{t("检测到 http2 请求，")}</p>}
      <p>{t("http2 daemon 会让 BYOK 模型不可用。即将关闭 Cursor 并停止 daemon，请先保存未提交内容。")}</p>
    </ConfirmDialog>
    <Modal
      open={executing}
      title={t("检测到 http2 daemon")}
      role="alertdialog"
      ariaDescribedBy={descriptionId}
      busy={!finished}
      showFooter={finished}
      closeLabel={t("关闭")}
      onClose={closeExecution}
    >
      <div id={descriptionId} className={styles.stage} role="status">
        {!finished && <Icon className={controls.spin} icon={refreshIcon} size="1.1em" />}
        <span>{stageText}</span>
      </div>
    </Modal>
    <Modal
      open={failureOpen}
      title={t("停止 daemon 失败")}
      role="alertdialog"
      ariaDescribedBy={failureId}
      closeLabel={t("关闭")}
      onClose={() => setFailureOpen(false)}
    >
      <div id={failureId}>
        {agentHost?.last_stop?.error && <p>{agentHost.last_stop.error}</p>}
        <p>{t("请重新打开 Cursor 后再试。")}</p>
      </div>
    </Modal>
  </>;
}
