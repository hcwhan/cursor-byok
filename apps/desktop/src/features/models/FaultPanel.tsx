//! Creates explicitly scoped, temporary provider drills and displays their live hit counters.
import { useState } from "react";
import { api, type FaultMode } from "../../shared/api";
import { useOperatorRevision } from "../../shared/store/operatorViews";
import { useOperatorAction } from "../../shared/store/useOperatorAction";
import { useResource } from "../../shared/store/useResource";
import { Button } from "../../shared/ui/Button";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { Modal } from "../../shared/ui/Modal";
import { Select } from "../../shared/ui/Select";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { Table } from "../../shared/ui/Table";
import { TextButton } from "../../shared/ui/TextButton";
import { ResourceState } from "../../shared/ui/ResourceState";
import { count, ms } from "../../shared/utils/measurements";
import ui from "../../styles/Operator.module.scss";

const modes: FaultMode[] = ["error", "timeout", "stall", "garbage"];
export function modeLabel(mode: string) {
  switch (mode) {
    case "error":
      return t("错误响应");
    case "timeout":
      return t("请求超时");
    case "stall":
      return t("响应停滞");
    case "garbage":
      return t("无效响应");
    default:
      return mode;
  }
}
export type DrillTarget = { model_hash: string; display_name: string };
export function FaultPanel({ models, onClose }: { models: DrillTarget[]; onClose: () => void }) {
  const revision = useOperatorRevision();
  const result = useResource("faults", api.faults, revision, 3000);
  const action = useOperatorAction();
  const [hash, setHash] = useState(models[0]?.model_hash ?? ""), [mode, setMode] = useState<FaultMode>("error");
  const [delay, setDelay] = useState("0"), [status, setStatus] = useState("503"), [message, setMessage] = useState("");
  const delayMs = Number(delay), code = Number(status);
  const valid = !!hash && models.some((m) => m.model_hash === hash) && /^\d+$/.test(delay) &&
    Number.isSafeInteger(delayMs) &&
    (mode !== "error" || (Number.isInteger(code) && code >= 400 && code <= 599));
  const save = () =>
    action.run(() =>
      api.saveFault({
        model_hash: hash,
        mode,
        after_ms: delayMs,
        status_code: mode === "error" ? code : 503,
        ...(message.trim() ? { message: message.trim() } : {}),
      })
    );
  return (
    <Modal
      open
      wide
      title={t("故障演练")}
      onClose={onClose}
      closeLabel={t("关闭")}
      busy={action.busy}
      secondaryAction={
        <Button
          disabled={action.busy || !result.data?.rules.length}
          onClick={() => void action.run(api.clearFaults)}
        >
          {t("清除全部演练")}
        </Button>
      }
      onSubmit={() => void save()}
      submitDisabled={!valid || !result.data}
      submitLabel={t("应用故障规则")}
    >
      <div className={ui.stack}>
        <p className={ui.warning}>{t("演练会影响所选模型的请求。验证完成后请清除；服务重启也会清除规则。")}</p>
        {action.error && <p role="alert" className={ui.error}>{action.error}</p>}
        <div className={ui.fields}>
          <FormField label={t("目标模型")}>
            <Select
              ariaLabel={t("目标模型")}
              value={hash}
              options={models.map((m) => ({ value: m.model_hash, label: m.display_name }))}
              onChange={setHash}
            />
          </FormField>
          <FormField label={t("故障类型")}>
            <Select
              ariaLabel={t("故障类型")}
              value={mode}
              options={modes.map((value) => ({ value, label: modeLabel(value) + " · " + value }))}
              onChange={(v) => setMode(v as FaultMode)}
            />
          </FormField>
          <FormField label={t("延迟（毫秒）")}>
            <TextInput type="number" min="0" step="1" value={delay} onChange={(e) => setDelay(e.target.value)} />
          </FormField>
          {mode === "error" && (
            <FormField label={t("HTTP 状态码")}>
              <TextInput type="number" min="400" max="599" value={status} onChange={(e) => setStatus(e.target.value)} />
            </FormField>
          )}
        </div>
        <FormField label={t("自定义错误消息（可选）")}>
          <TextInput value={message} onChange={(e) => setMessage(e.target.value)} />
        </FormField>
        {result.data
          ? (
            <Table
              label={t("活动演练")}
              rows={result.data.rules}
              rowKey={(r) => r.model_hash}
              empty={t("没有活动演练")}
              columns={[
                {
                  label: t("目标模型"),
                  cell: (r) => models.find((m) => m.model_hash === r.model_hash)?.display_name ?? r.model_hash,
                },
                {
                  label: t("故障类型"),
                  cell: (r) => (
                    <StatusBadge tone="warn">
                      {modeLabel(r.mode)}
                      {r.mode === "error" ? " " + (r.status_code ?? "") : ""}
                    </StatusBadge>
                  ),
                },
                { label: t("延迟"), cell: (r) => ms(r.after_ms), numeric: true },
                {
                  label: t("命中次数"),
                  cell: (r) => count(r.hit_count),
                  numeric: true,
                },
                {
                  label: t("操作"),
                  cell: (r) => (
                    <TextButton
                      disabled={action.busy}
                      onClick={() => void action.run(() => api.removeFault(r.model_hash))}
                    >
                      {t("清除")}
                    </TextButton>
                  ),
                },
              ]}
            />
          )
          : <ResourceState {...result} />}
      </div>
    </Modal>
  );
}
