//! Manages named, ordered selections of configured models; activating a preset keeps the remaining models.
import { useState } from "react";
import { api, type Model, type ProviderPreset } from "../../shared/api";
import { appStore } from "../../shared/store/appStore";
import { useOperatorRevision } from "../../shared/store/operatorViews";
import { useResource } from "../../shared/store/useResource";
import { useOperatorAction } from "../../shared/store/useOperatorAction";
import { Button } from "../../shared/ui/Button";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { Modal } from "../../shared/ui/Modal";
import { ResourceState } from "../../shared/ui/ResourceState";
import { Select } from "../../shared/ui/Select";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { Table } from "../../shared/ui/Table";
import { TextButton } from "../../shared/ui/TextButton";
import ui from "../../styles/Operator.module.scss";

type Draft = { id: string | null; name: string; note: string; model_hashes: string[] };
export function PresetsPanel({ models, onClose }: { models: Model[]; onClose: () => void }) {
  const result = useResource("presets", api.presets, useOperatorRevision());
  const action = useOperatorAction();
  const [draft, setDraft] = useState<Draft | null>(null), [remove, setRemove] = useState<ProviderPreset | null>(null);
  const modelName = (hash: string) => models.find((m) => m.model_hash === hash)?.display_name ?? hash;
  const edit = (next: Draft | null) => {
    action.reset();
    setDraft(next);
    setRemove(null);
  };
  const close = () => {
    if (draft || remove) edit(null);
    else onClose();
  };
  const save = () => {
    if (!draft) return;
    const input = { name: draft.name.trim(), note: draft.note.trim(), model_hashes: draft.model_hashes };
    void action.run(() => draft.id ? api.updatePreset(draft.id, input) : api.createPreset(input), () => edit(null));
  };
  const move = (i: number, d: number) => {
    if (!draft) return;
    const next = [...draft.model_hashes];
    [next[i], next[i + d]] = [next[i + d], next[i]];
    setDraft({ ...draft, model_hashes: next });
  };
  return (
    <Modal
      open
      wide={Boolean(!remove)}
      title={remove ? t("删除预设") : draft ? (draft.id ? t("编辑预设") : t("新建预设")) : t("供应商预设")}
      closeLabel={draft || remove ? t("返回") : t("关闭")}
      onClose={close}
      busy={action.busy}
      submitLabel={remove ? t("删除") : t("保存")}
      submitDisabled={!!draft &&
        (!draft.name.trim() || !draft.model_hashes.length ||
          draft.model_hashes.some((h) => !models.some((m) => m.model_hash === h)))}
      onSubmit={remove
        ? () => void action.run(() => api.deletePreset(remove.id), () => edit(null))
        : draft
        ? save
        : undefined}
      secondaryAction={!draft && !remove && (
        <Button
          size="small"
          disabled={action.busy || !result.data}
          onClick={() => edit({ id: null, name: "", note: "", model_hashes: [] })}
        >
          {t("新建预设")}
        </Button>
      )}
    >
      <div className={ui.stack}>
        {action.error && <p role="alert" className={ui.error}>{action.error}</p>}
        {remove ? <p>{t("删除预设「{name}」？模型配置不会被删除。", { name: remove.name })}</p> : draft
          ? (
            <>
              <div className={ui.fields}>
                <FormField label={t("预设名称")}>
                  <TextInput value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
                </FormField>
                <FormField label={t("备注")}>
                  <TextInput value={draft.note} onChange={(e) => setDraft({ ...draft, note: e.target.value })} />
                </FormField>
              </div>
              <Select
                ariaLabel={t("添加到预设")}
                value=""
                options={[
                  { value: "", label: t("选择要添加的模型") },
                  ...models.filter((m) => !draft.model_hashes.includes(m.model_hash)).map((m) => ({
                    value: m.model_hash,
                    label: m.display_name,
                  })),
                ]}
                disabled={action.busy}
                onChange={(hash) => hash && setDraft({ ...draft, model_hashes: [...draft.model_hashes, hash] })}
              />
              <p className={ui.caption}>{t("激活后，所选模型按此顺序置顶，其余模型保持原顺序。")}</p>
              <Table
                label={t("模型顺序")}
                rows={draft.model_hashes}
                rowKey={(h) => h}
                empty={t("尚未选择模型")}
                columns={[
                  { label: t("顺序"), cell: (h) => draft.model_hashes.indexOf(h) + 1 },
                  { label: t("模型"), cell: modelName },
                  {
                    label: t("操作"),
                    cell: (h) => {
                      const i = draft.model_hashes.indexOf(h);
                      return (
                        <div className={ui.row}>
                          <TextButton
                            aria-label={t("上移 {model}", { model: modelName(h) })}
                            disabled={!i || action.busy}
                            onClick={() => move(i, -1)}
                          >
                            ↑
                          </TextButton>
                          <TextButton
                            aria-label={t("下移 {model}", { model: modelName(h) })}
                            disabled={i === draft.model_hashes.length - 1 || action.busy}
                            onClick={() => move(i, 1)}
                          >
                            ↓
                          </TextButton>
                          <TextButton
                            disabled={action.busy}
                            onClick={() => setDraft({ ...draft, model_hashes: draft.model_hashes.filter((id) => id !== h) })}
                          >
                            {t("移除")}
                          </TextButton>
                        </div>
                      );
                    },
                  },
                ]}
              />
            </>
          )
          : result.data
          ? (
            <Table
              label={t("供应商预设")}
              rows={result.data.presets}
              rowKey={(p) => p.id}
              empty={t("尚无预设，可新建一个常用模型组合")}
              columns={[
                {
                  label: t("预设名称"),
                  cell: (p) => (
                    <div className={ui.stack}>
                      <strong>{p.name}</strong>
                      {p.note && <small>{p.note}</small>}
                      {p.id === result.data!.active_preset_id && <StatusBadge tone="success">{t("已激活")}</StatusBadge>}
                    </div>
                  ),
                },
                { label: t("模型顺序"), cell: (p) => p.model_hashes.map(modelName).join(" → ") },
                {
                  label: t("操作"),
                  cell: (p) => (
                    <div className={ui.row}>
                      <TextButton
                        disabled={action.busy || p.id === result.data!.active_preset_id}
                        onClick={() =>
                          void action.run(async () => {
                            await api.activatePreset(p.id);
                            await appStore.refresh();
                          })}
                      >
                        {t("激活")}
                      </TextButton>
                      <TextButton
                        disabled={action.busy}
                        onClick={() => edit({ ...p })}
                      >
                        {t("编辑")}
                      </TextButton>
                      <TextButton
                        disabled={action.busy}
                        onClick={() => {
                          action.reset();
                          setRemove(p);
                        }}
                      >
                        {t("删除")}
                      </TextButton>
                    </div>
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
