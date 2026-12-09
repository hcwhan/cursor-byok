//! Edits call filters without changing the current page until they are applied.
import { useState } from "react";
import { Button } from "../../shared/ui/Button";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { Modal } from "../../shared/ui/Modal";
import { Select } from "../../shared/ui/Select";
import { CALL_ERROR_KINDS, callErrorLabel } from "./callDiagnostics";
import { EMPTY_CALL_FILTERS, type CallFilters } from "./callPagination";
import styles from "./CallFiltersDialog.module.scss";

export function CallFiltersDialog({ filters, onApply, onClose }: {
  filters: CallFilters;
  onApply: (filters: CallFilters) => void;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState(filters);
  const timeConflict = Boolean(draft.from && draft.to && draft.from > draft.to);
  return <Modal open title={t("筛选调用记录")} onClose={onClose}
    submitLabel={t("应用筛选")} submitDisabled={timeConflict} onSubmit={() => onApply(draft)}
    banner={timeConflict && <span role="alert">{t("开始时间不得晚于结束时间")}</span>}
    secondaryAction={<Button onClick={() => setDraft({ ...EMPTY_CALL_FILTERS, status: draft.status })}>{t("重置")}</Button>}>
    <div className={styles.fields}>
      <FormField label={t("关键词")}>
        <TextInput type="search" placeholder={t("调用 ID、会话、模型或错误信息")} value={draft.q}
          onChange={event => setDraft({ ...draft, q: event.target.value })} />
      </FormField>
      <FormField label={t("模型 ID 或名称")}>
        <TextInput value={draft.model} onChange={event => setDraft({ ...draft, model: event.target.value })} />
      </FormField>
      <div className={styles.dates}>
        <FormField label={t("开始时间")}>
          <TextInput type="datetime-local" value={draft.from} onChange={event => setDraft({ ...draft, from: event.target.value })} />
        </FormField>
        <FormField label={t("结束时间")}>
          <TextInput type="datetime-local" value={draft.to} onChange={event => setDraft({ ...draft, to: event.target.value })} />
        </FormField>
      </div>
      <FormField label={t("错误分类")}>
        <Select ariaLabel={t("错误分类")} value={draft.error_kind} onChange={error_kind => setDraft({ ...draft, error_kind })}
          options={[{ value: "", label: t("全部分类") }, ...CALL_ERROR_KINDS.map(value => ({ value, label: callErrorLabel(value) ?? value }))]} />
      </FormField>
    </div>
  </Modal>;
}
