//! The Pi channel in Cursor settings: set up access, customize the catalog, and test enabled models.
import { useState } from "react";
import type { Model, PiCatalog, PiCustomize } from "../../shared/api";
import { PageActions } from "../../shell/PageActions";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import controls from "../../shared/ui/Controls.module.scss";
import { EmptyState } from "../../shared/ui/EmptyState";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { Icon } from "../../shared/ui/Icon";
import { editIcon, searchIcon } from "../../shared/ui/icons";
import { Modal } from "../../shared/ui/Modal";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { Switch } from "../../shared/ui/Switch";
import { TruncatedButton } from "../../shared/ui/TruncatedButton";
import { CursorModelTestResult, type CursorModelTestState } from "./CursorModelTestResult";
import { PI_PROVIDER } from "./cursorProviders";
import { PiAccessAction, PiAccessDetails, PiBadge, piSession, startPiSignIn, type PiView } from "./PiAccess";
import { enabledPiModels, piStage } from "./piSession";
import { ModelRow, ProviderIcon } from "./ProviderParts";
import styles from "./Providers.module.scss";

export { usePiStatus } from "./PiAccess";
export { enabledPiModels } from "./piSession";

type PiModel = PiCatalog["models"][number];
const defaultGroupName = "Google AI Ultra (Pi)";
export const piGroupName = (catalog: PiCatalog | null | undefined) => catalog?.group_name?.trim() || defaultGroupName;
export const piSummary = (catalog: PiCatalog) =>
  t("已启用 {enabled} / {total} 个模型", { enabled: enabledPiModels(catalog).length, total: catalog.models.length });

const piModelName = (catalog: PiCatalog, model: PiModel) => catalog.aliases[model.id] || model.name || model.id;
const binaryHint = () => t("留空则优先使用内置托管版，再自动发现本机 Pi");

export function PiPage({ pi, models, busy: pageBusy, testing, testResults, batchTesting, onTest, onTestAll }: {
  pi: PiView;
  models: Model[];
  busy: boolean;
  testing: Set<string>;
  testResults: Map<string, CursorModelTestState>;
  batchTesting: boolean;
  onTest: (model: Model) => void;
  onTestAll: (models: Model[]) => void;
}) {
  const [query, setQuery] = useState("");
  const [settings, setSettings] = useState(false);
  const [editing, setEditing] = useState<PiModel | null>(null);
  const [binaryDraft, setBinaryDraft] = useState("");
  const stage = piStage(pi.status);
  const catalog = stage === "connected" ? pi.status?.catalog : null;
  const disabled = !!pi.busy;
  const needle = query.trim().toLowerCase();
  const visible = catalog?.models.filter(model =>
    `${model.id} ${model.name ?? ""} ${piModelName(catalog, model)}`.toLowerCase().includes(needle),
  ) ?? [];
  const registered = new Map(models.map(model => [model.model_id, model]));
  const testable = catalog ? enabledPiModels(catalog).flatMap(model => {
    const registeredModel = registered.get(model.id);
    return registeredModel ? [registeredModel] : [];
  }) : [];

  return <>
    {catalog ? <>
      <PageActions>
        <label className={styles.search}>
          <Icon icon={searchIcon} size="1em" />
          <input value={query} placeholder={t("搜索模型名称或 ID")} aria-label={t("搜索模型名称或 ID")} onChange={event => setQuery(event.target.value)} />
        </label>
        <div className={styles.segmented}>
          <button type="button" disabled={disabled} onClick={() => void piSession.connect()}>{t("同步模型")}</button>
          <button type="button" disabled={disabled} onClick={() => setSettings(true)}>{t("设置")}</button>
          <button type="button" disabled={!batchTesting && (disabled || pageBusy || !testable.length || testing.size > 0)} onClick={() => onTestAll(testable)}>
            {batchTesting ? t("取消全部测试") : t("测试全部")}
          </button>
          <button type="button" disabled={disabled} onClick={() => void piSession.disconnect()}>{t("断开连接")}</button>
        </div>
      </PageActions>
      {!settings && !editing && <PiAccessDetails pi={pi} />}
      <Card className={styles.list}>
        {visible.length === 0 ? <EmptyState>{t("没有匹配的模型")}</EmptyState> : visible.map(model => {
          const on = !catalog.disabled.includes(model.id);
          const target = on ? registered.get(model.id) : undefined;
          const running = !!target && testing.has(target.model_hash);
          const name = piModelName(catalog, model);
          return <ModelRow
            key={model.id}
            modelId={model.id}
            name={name}
            fallback={<ProviderIcon provider={PI_PROVIDER} />}
            muted={!on}
            badges={[...(model.efforts.length ? [t("推理")] : []), ...(model.supports_images ? [t("图片")] : [])]}
            context={model.context_window ?? null}
            leading={<Switch checked={on} disabled={disabled || running} label={t("启用 {model}", { model: name })}
              onChange={enabled => void piSession.setModelEnabled(model.id, enabled)} />}
            trailing={<div className={styles.actions}>
              <button type="button" className={controls.iconButton} disabled={disabled} aria-label={t("编辑 {model}", { model: name })}
                onClick={() => setEditing(model)}><Icon icon={editIcon} size="1em" /></button>
              {target && <>
                <CursorModelTestResult compact state={testResults.get(target.model_hash)} testing={running} />
                <TruncatedButton size="small" disabled={(pageBusy || disabled) && !running}
                  label={running ? t("取消测试") : t("测试")} onClick={() => onTest(target)} />
              </>}
            </div>}
          />;
        })}
      </Card>
    </> : <Card className={styles.list}>
      <div className={styles.intro}>
        <ProviderIcon provider={PI_PROVIDER} size="3em" />
        <strong>{piGroupName(pi.status?.catalog)}</strong>
        <PiBadge pi={pi} />
        {!settings && <PiAccessDetails pi={pi} />}
        {stage === "ready" ? <>
          <FormField label={t("Pi 可执行文件")} hint={binaryHint()}>
            <TextInput value={binaryDraft} placeholder={t("自动发现")} disabled={disabled} onChange={event => setBinaryDraft(event.target.value)} />
          </FormField>
          <Button variant="primary" disabled={disabled} onClick={() => {
            const path = binaryDraft.trim();
            void piSession.connect(path ? { binary_path: path } : undefined);
          }}>{pi.busy === "connect" ? t("处理中…") : t("连接并同步模型")}</Button>
        </> : !settings && <PiAccessAction pi={pi} />}
      </div>
    </Card>}
    {settings && <PiSettingsModal pi={pi} onClose={() => setSettings(false)} />}
    {catalog && editing && <PiAliasModal pi={pi} catalog={catalog} model={editing} onClose={() => setEditing(null)} />}
  </>;
}

function PiSettingsModal({ pi, onClose }: { pi: PiView; onClose: () => void }) {
  const catalog = pi.status?.catalog;
  const [name, setName] = useState(catalog?.group_name ?? "");
  const [path, setPath] = useState(catalog?.binary_path ?? "");
  const signedIn = pi.status?.auth.state === "ready";
  const save = async () => {
    const next: PiCustomize = {};
    const groupName = name.trim();
    const binaryPath = path.trim();
    if (groupName !== (catalog?.group_name ?? "")) next.group_name = groupName || null;
    if (binaryPath !== (catalog?.binary_path ?? "")) next.binary_path = binaryPath;
    if (!Object.keys(next).length || await piSession.customize(next)) onClose();
  };
  return <Modal open title={t("渠道设置")} busy={!!pi.busy} submitDisabled={!signedIn} onClose={onClose} onSubmit={() => void save()}>
    <PiAccessDetails pi={pi} />
    <div className={styles.piAccount}>
      <strong>{t("Google AI Ultra 账号")}</strong>
      {signedIn ? <StatusBadge tone="success">{t("已登录")}</StatusBadge> : <PiBadge pi={pi} />}
      {signedIn ? <>
        <Button size="small" disabled={!!pi.busy} onClick={() => void startPiSignIn()}>{t("重新登录")}</Button>
        <Button size="small" disabled={!!pi.busy} onClick={() => void piSession.logout()}>{t("退出登录")}</Button>
      </> : <PiAccessAction pi={pi} />}
    </div>
    <FormField label={t("渠道名称")}>
      <TextInput value={name} placeholder={defaultGroupName} disabled={!!pi.busy} onChange={event => setName(event.target.value)} />
    </FormField>
    <FormField label={t("Pi 可执行文件")} hint={binaryHint()}>
      <TextInput value={path} placeholder={t("自动发现")} disabled={!!pi.busy} onChange={event => setPath(event.target.value)} />
    </FormField>
  </Modal>;
}

function PiAliasModal({ pi, catalog, model, onClose }: { pi: PiView; catalog: PiCatalog; model: PiModel; onClose: () => void }) {
  const [alias, setAlias] = useState(catalog.aliases[model.id] ?? "");
  const name = model.name || model.id;
  return <Modal open title={t("编辑 {model}", { model: name })} busy={!!pi.busy} onClose={onClose} onSubmit={() => {
    void piSession.customize({ aliases: { [model.id]: alias.trim() } }).then(ok => { if (ok) onClose(); });
  }}>
    <PiAccessDetails pi={pi} />
    <FormField label={t("显示名称")} hint={t("留空恢复原本的名称")}>
      <TextInput value={alias} placeholder={name} onChange={event => setAlias(event.target.value)} />
    </FormField>
  </Modal>;
}
