//! The local Antigravity CLI as a provider: connect `agy acp`, choose which of its models Cursor offers, and test them.
import { EmptyState } from "../../shared/ui/EmptyState";
import { TextButton } from "../../shared/ui/TextButton";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, type AcpCatalog, type AcpCustomize, type Model } from "../../shared/api";
import { appStore } from "../../shared/store/appStore";
import { Card } from "../../shared/ui/Card";
import controls from "../../shared/ui/Controls.module.scss";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { Icon } from "../../shared/ui/Icon";
import { checkIcon, editIcon, searchIcon } from "../../shared/ui/icons";
import { Modal } from "../../shared/ui/Modal";
import { useMessage } from "../../shared/ui/message";
import { TruncatedButton } from "../../shared/ui/TruncatedButton";
import { PageActions } from "../../shell/PageActions";
import { Switch } from "../../shared/ui/Switch";
import { CursorModelTestResult, type CursorModelTestState } from "./CursorModelTestResult";
import { ACP_PROVIDER } from "./cursorProviders";
import { ModelCheck, ModelRow, ProviderIcon } from "./ProviderParts";
import styles from "./Providers.module.scss";

type AgentModel = AcpCatalog["models"][number];

const errorText = (cause: unknown) => cause instanceof Error ? cause.message : String(cause);

export const enabledAcpModels = (catalog: AcpCatalog) => catalog.models.filter(model => !catalog.disabled.includes(model.id));

export const acpGroupName = (catalog: AcpCatalog | null | undefined) => catalog?.group_name?.trim() || "Antigravity";
const acpModelName = (catalog: AcpCatalog, model: AgentModel) => catalog.aliases?.[model.id] || model.name || model.id;

const binaryLabel = (path: string | null | undefined) => {
  const trimmed = path?.trim();
  if (!trimmed) return t("自动发现");
  return trimmed.split(/[\\/]/).filter(Boolean).pop() ?? trimmed;
};

export const acpSummary = (catalog: AcpCatalog) =>
  `${binaryLabel(catalog.binary_path)} · ${t("已启用 {enabled} / {total} 个模型", { enabled: enabledAcpModels(catalog).length, total: catalog.models.length })} · ${catalog.native_agent !== false ? t("原生 Agent") : t("兼容模式")}`;

/** The Antigravity catalog: undefined while loading, null when the agent is not connected. */
export function useAcpCatalog() {
  const [catalog, setCatalog] = useState<AcpCatalog | null | undefined>(undefined);
  const message = useMessage();
  const reload = useCallback(() => api.acp().then(setCatalog, (cause: unknown) => {
    message(errorText(cause));
    setCatalog(null);
  }), [message]);
  useEffect(() => { void reload(); }, [reload]);
  return { catalog, setCatalog, reload };
}

export function AcpPage({ catalog, setCatalog, models, busy: pageBusy, testing, testResults, batchTesting, onTest, onTestAll }: {
  catalog: AcpCatalog | null | undefined;
  setCatalog: (catalog: AcpCatalog | null) => void;
  /** Antigravity's models as Cursor sees them: the enabled ones, keyed by agent id in `model_id`. */
  models: Model[];
  busy: boolean;
  testing: Set<string>;
  testResults: Map<string, CursorModelTestState>;
  batchTesting: boolean;
  onTest: (model: Model) => void;
  onTestAll: (models: Model[]) => void;
}) {
  const [query, setQuery] = useState("");
  const [busy, setBusy] = useState(false);
  const [settings, setSettings] = useState(false);
  const [customizing, setCustomizing] = useState<AgentModel | null>(null);
  const [binaryDraft, setBinaryDraft] = useState("");
  const saving = useRef(Promise.resolve());
  const message = useMessage();
  const cursorModels = useMemo(() => new Map(models.map(model => [model.model_id, model])), [models]);

  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    try { await action(); } catch (cause) { message(errorText(cause)); } finally { setBusy(false); }
  };
  const connect = (binaryPath: string | null) => run(async () => {
    await api.connectAcp({ binary_path: binaryPath });
    setCatalog(await api.acp());
    await appStore.refresh();
  });
  const disconnect = () => run(async () => {
    await api.disconnectAcp();
    setCatalog(null);
    await appStore.refresh();
  });
  // A choice applies at once; saves run one after another so the last click is the one that stays.
  const select = (ids: string[], on: boolean) => {
    if (!catalog) return;
    const enabled = new Set(enabledAcpModels(catalog).map(model => model.id));
    for (const id of ids) {
      if (on) enabled.add(id);
      else enabled.delete(id);
    }
    setCatalog({ ...catalog, disabled: catalog.models.map(model => model.id).filter(id => !enabled.has(id)) });
    saving.current = saving.current.then(async () => {
      try {
        await api.selectAcpModels([...enabled]);
        await appStore.refresh();
      } catch (cause) {
        message(errorText(cause));
        setCatalog(await api.acp());
      }
    });
  };

  // Names change how Cursor registers the models, so the model list reloads after each save.
  const customize = async (input: AcpCustomize) => {
    const next = await api.customizeAcp(input);
    setCatalog(next);
    await appStore.refresh();
  };

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return (catalog?.models ?? []).filter(model => {
      if (!needle) return true;
      const name = catalog ? acpModelName(catalog, model) : model.id;
      return `${model.id} ${name}`.toLowerCase().includes(needle);
    });
  }, [catalog, query]);

  if (catalog === undefined) return <Card className={styles.list}><EmptyState>{t("正在读取 Antigravity 状态…")}</EmptyState></Card>;

  if (catalog === null) {
    return <Card className={styles.list}>
      <div className={styles.intro}>
        <ProviderIcon provider={ACP_PROVIDER} size="3em" />
        <strong>{t("连接本机 Antigravity")}</strong>
        <span>{t("在这台电脑上安装并登录 Antigravity CLI（agy），BYOK 会通过它的 ACP 通道同步可用模型。")}</span>
        <ul>
          <li><Icon icon={checkIcon} size="1em" />{t("自动发现 agy / antigravity 可执行文件，无需 API Key")}</li>
          <li><Icon icon={checkIcon} size="1em" />{t("每个模型自动带出它的思考档位（thought level）")}</li>
          <li><Icon icon={checkIcon} size="1em" />{t("独立于手动添加的供应商，互不影响")}</li>
        </ul>
        <FormField label={t("agy 可执行文件")} hint={t("留空自动发现；只有安装位置不标准时才需要填写完整路径")}>
          <TextInput value={binaryDraft} placeholder="/opt/homebrew/bin/agy" onChange={event => setBinaryDraft(event.target.value)} />
        </FormField>
        <button type="button" className={controls.primary} disabled={busy} onClick={() => void connect(binaryDraft.trim() || null)}>{busy ? t("处理中…") : t("连接 Antigravity")}</button>
      </div>
    </Card>;
  }

  const ids = filtered.map(model => model.id);
  const enabled = ids.filter(id => !catalog.disabled.includes(id)).length;
  const all = enabled === ids.length;
  const fallback = <ProviderIcon provider={ACP_PROVIDER} />;
  return <>
    <PageActions>
      <label className={styles.search}>
        <Icon icon={searchIcon} size="1em" />
        <input value={query} placeholder={t("搜索模型名称或 ID")} aria-label={t("搜索模型名称或 ID")} onChange={event => setQuery(event.target.value)} />
      </label>
      <div className={styles.segmented}>
        <button type="button" disabled={pageBusy || models.length === 0} onClick={() => onTestAll(models)}>{batchTesting ? t("取消全部测试") : t("一键测试")}</button>
        <button type="button" disabled={busy} onClick={() => void connect(catalog.binary_path ?? null)}>{t("同步目录")}</button>
        <button type="button" disabled={busy} onClick={() => setSettings(true)}>{t("设置")}</button>
        <button type="button" disabled={busy} onClick={() => void disconnect()}>{t("断开连接")}</button>
      </div>
    </PageActions>
    {filtered.length === 0 ? <Card className={styles.list}><EmptyState>{t("没有匹配的模型")}</EmptyState></Card> : <Card className={styles.list}>
      <div className={styles.groupHeader}>
        <strong>{acpGroupName(catalog)}</strong>
        <span className={styles.groupCount}>{enabled} / {ids.length}</span>
        <TextButton  onClick={() => select(ids, !all)}>{all ? t("全不选") : t("全选")}</TextButton>
      </div>
      {filtered.map(model => {
        const on = !catalog.disabled.includes(model.id);
        const name = acpModelName(catalog, model);
        const cursorModel = on ? cursorModels.get(model.id) : undefined;
        const running = cursorModel ? testing.has(cursorModel.model_hash) : false;
        return <ModelRow
          key={model.id}
          modelId={model.id}
          name={name}
          fallback={fallback}
          muted={!on}
          badges={[...(model.efforts.length > 0 ? [t("推理")] : []), ...(model.supports_images ? [t("图片")] : [])]}
          context={model.context_window ?? null}
          leading={<ModelCheck checked={on} label={t("启用 {model}", { model: name })} onChange={checked => select([model.id], checked)} />}
          trailing={<div className={styles.actions}>
            <button type="button" className={controls.iconButton} aria-label={t("编辑 {model}", { model: name })} onClick={() => setCustomizing(model)}><Icon icon={editIcon} size="1em" /></button>
            {cursorModel && <>
              <CursorModelTestResult compact state={testResults.get(cursorModel.model_hash)} testing={running} />
              <TruncatedButton size="small" disabled={pageBusy && !running} label={running ? t("取消测试") : t("测试")} onClick={() => onTest(cursorModel)} />
            </>}
          </div>}
        />;
      })}
    </Card>}
    <ChannelSettingsModal open={settings} catalog={catalog} busy={busy} onClose={() => setSettings(false)} onSubmit={async (name, binaryPath, nativeAgent) => {
      await run(async () => {
        await customize({ group_name: name, binary_path: binaryPath, native_agent: nativeAgent });
        setSettings(false);
      });
    }} />
    {customizing && <CustomizeModelModal
      catalog={catalog}
      model={customizing}
      busy={busy}
      onClose={() => setCustomizing(null)}
      onSubmit={async (alias) => {
        await run(async () => {
          await customize({ aliases: { [customizing.id]: alias } });
          setCustomizing(null);
        });
      }}
    />}
  </>;
}

function ChannelSettingsModal({ open, catalog, busy, onClose, onSubmit }: {
  open: boolean;
  catalog: AcpCatalog;
  busy: boolean;
  onClose: () => void;
  onSubmit: (name: string, binaryPath: string, nativeAgent: boolean) => void;
}) {
  const [name, setName] = useState(acpGroupName(catalog));
  const [binaryPath, setBinaryPath] = useState(catalog.binary_path ?? "");
  const [nativeAgent, setNativeAgent] = useState(catalog.native_agent !== false);
  useEffect(() => {
    if (open) {
      setName(acpGroupName(catalog));
      setBinaryPath(catalog.binary_path ?? "");
      setNativeAgent(catalog.native_agent !== false);
    }
  }, [open, catalog]);
  return <Modal open={open} title={t("渠道设置")} busy={busy} onClose={onClose} onSubmit={() => onSubmit(name, binaryPath.trim(), nativeAgent)}>
    <FormField label={t("渠道名称")} hint={t("这个渠道下的模型在 Grok Build 里都归到这个组名下；清空或填 Antigravity 恢复默认")}>
      <TextInput value={name} placeholder="Antigravity" onChange={event => setName(event.target.value)} />
    </FormField>
    <FormField label={t("agy 可执行文件")} hint={t("留空自动发现；换路径后新开的会话使用新程序")}>
      <TextInput value={binaryPath} placeholder="/opt/homebrew/bin/agy" onChange={event => setBinaryPath(event.target.value)} />
    </FormField>
    <FormField label={t("原生 Agent 模式")} hint={t("在本地工作区使用 agy 官方 ACP 会话与原生工具（同官方 CLI，防封号）；外部 OpenAI/Anthropic API 与 SSH 远端工作区自动走兼容模式")}>
      <Switch label={t("原生 Agent 模式")} checked={nativeAgent} onChange={setNativeAgent} />
    </FormField>
  </Modal>;
}

function CustomizeModelModal({ catalog, model, busy, onClose, onSubmit }: {
  catalog: AcpCatalog;
  model: AgentModel;
  busy: boolean;
  onClose: () => void;
  onSubmit: (alias: string) => void;
}) {
  const [alias, setAlias] = useState(catalog.aliases?.[model.id] ?? "");
  const originalName = model.name || model.id;
  return <Modal
    open
    title={t("编辑 {model}", { model: originalName })}
    busy={busy}
    onClose={onClose}
    onSubmit={() => onSubmit(alias.trim())}
  >
    <FormField label={t("显示名称")} hint={t("留空恢复原本的名称")}>
      <TextInput value={alias} placeholder={originalName} onChange={event => setAlias(event.target.value)} />
    </FormField>
  </Modal>;
}
