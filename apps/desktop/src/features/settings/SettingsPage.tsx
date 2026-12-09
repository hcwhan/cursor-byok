import { TextButton } from "../../shared/ui/TextButton";
import { useEffect, useState } from "react";
import { api, type ProxySettings, type ProxySettingsInput, type RetentionPolicy, type RetentionSettings, type StatisticsStorage, type StatisticsStorageScope, type TabSettings } from "../../shared/api";
import { publishOperatorChange, useOperatorRevision } from "../../shared/store/operatorViews";
import { useResource } from "../../shared/store/useResource";
import { PageContent } from "../../shell/layout/PageContent";
import { LegacyModelImport } from "../models/LegacyModelImport";
import { MigrationSettingsCard } from "./MigrationSettingsCard";
import { AppLifecycleSettingsCard } from "./AppLifecycleSettingsCard";
import { BrowserDevToolsCard } from "./BrowserDevToolsCard";
import { LocalRunSettingsCard } from "./LocalRunSettingsCard";
import { RemoteControlCard } from "./RemoteControlCard";
import { VisionSettingsCard } from "./VisionSettingsCard";
import { CommitSettingsCard } from "./CommitSettingsCard";
import { ExternalApiSettingsCard } from "./ExternalApiSettingsCard";
import { ProxySettingsCard } from "./ProxySettingsCard";
import { TabSettingsCard } from "./TabSettingsCard";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { FormField, TextInput } from "../../shared/ui/FormControls";
import { Select } from "../../shared/ui/Select";
import { TitledCard } from "../../shared/ui/TitledCard";
import { setLocalePreference, useI18n, type LocalePreference } from "../../i18n/store";
import { useMessage } from "../../shared/ui/message";
import { appStore, useAppStore } from "../../shared/store/appStore";
import { themeOptions } from "../../shared/theme/theme";
import styles from "./SettingsPage.module.scss";

export function SettingsPage() {
  const { detailed, ports, theme } = useAppStore();
  const { preference, locale } = useI18n();
  const message = useMessage();
  const [proxyPort, setProxyPort] = useState(String(ports.proxy_port));
  const [servicePort, setServicePort] = useState(String(ports.service_port));
  const [editingPorts, setEditingPorts] = useState(false);
  const [savingPorts, setSavingPorts] = useState(false);
  const [storage, setStorage] = useState<StatisticsStorage | null>(null);
  const [confirmClear, setConfirmClear] = useState(false);
  const [clearScope, setClearScope] = useState<StatisticsStorageScope>("details");
  const [clearing, setClearing] = useState(false);
  const [compacting, setCompacting] = useState(false);
  const [retention, setRetention] = useState<RetentionSettings | null>(null);
  const [retentionDraft, setRetentionDraft] = useState<RetentionSettings | null>(null);
  const [savingRetention, setSavingRetention] = useState(false);
  const [outboundProxy, setOutboundProxy] = useState<ProxySettings | null>(null);
  const [proxyDraft, setProxyDraft] = useState<ProxySettingsInput>({ mode: "default", address: "", auth_enabled: false, username: "", password: "" });
  const [editingProxy, setEditingProxy] = useState(false);
  const [savingProxy, setSavingProxy] = useState(false);
  const [tabSettings, setTabSettings] = useState<TabSettings | null>(null);
  const [tabDraft, setTabDraft] = useState<TabSettings>({ mode: "public", address: "" });
  const [editingTab, setEditingTab] = useState(false);
  const [savingTab, setSavingTab] = useState(false);
  const [cacheWarmup, setCacheWarmup] = useState<boolean | null>(null);
  const [savingCacheWarmup, setSavingCacheWarmup] = useState(false);
  const minimal = useResource("settings-minimal",api.minimalModeSettings,useOperatorRevision());
  const minimalMode = minimal.data?.enabled ?? null;
  const [savingMinimalMode, setSavingMinimalMode] = useState(false);
  useEffect(() => {
    const report = (cause: unknown) => message(cause instanceof Error ? cause.message : String(cause));
    void api.statisticsStorage().then(setStorage).catch(report);
    void api.retentionSettings().then((next) => { setRetention(next); setRetentionDraft(next); }).catch(report);
    void api.cacheWarmupSettings().then(({ enabled }) => setCacheWarmup(enabled)).catch(report);
    void api.proxySettings().then((next) => {
      setOutboundProxy(next);
      setProxyDraft({ mode: next.mode, address: next.address, auth_enabled: next.auth_enabled, username: next.username, password: "" });
    }).catch(report);
    void api.tabSettings().then((next) => {
      setTabSettings(next);
      setTabDraft(next);
    }).catch(report);
  }, [message]);
  useEffect(() => {
    setProxyPort(String(ports.proxy_port));
    setServicePort(String(ports.service_port));
  }, [ports.proxy_port, ports.service_port]);

  const parsePort = (value: string, label: string) => {
    const port = Number(value);
    if (!Number.isInteger(port) || port < 0 || port > 65_535) {
      throw new Error(`${label}${t("必须是 0–65535 之间的整数")}`);
    }
    return port;
  };
  const savePorts = async () => {
    try {
      const next = {
        ...ports,
        proxy_port: parsePort(proxyPort, t("代理端口")),
        service_port: parsePort(servicePort, t("服务端口")),
      };
      setSavingPorts(true);
      if (await appStore.updatePorts(next)) {
        setEditingPorts(false);
        message(t("端口设置已保存，重启软件后生效"), { duration: 4_000 });
      }
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSavingPorts(false);
    }
  };
  const editPorts = () => {
    setProxyPort(String(ports.proxy_port));
    setServicePort(String(ports.service_port));
    setEditingPorts(true);
  };
  const cancelPortEdit = () => {
    setProxyPort(String(ports.proxy_port));
    setServicePort(String(ports.service_port));
    setEditingPorts(false);
  };
  const clearStorage = async () => {
    try {
      setClearing(true);
      setStorage(await api.clearStatisticsStorage(clearScope));
      setConfirmClear(false);
      await appStore.refresh();
      message(clearScope === "all" ? t("全部统计数据已清理") : t("详细记录已清理"));
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setClearing(false);
    }
  };
  const saveRetention = async () => {
    if (!retentionDraft) return;
    try {
      setSavingRetention(true);
      const saved = await api.setRetentionSettings(retentionDraft);
      setRetention(saved);
      setRetentionDraft(saved);
      setStorage(await api.statisticsStorage());
      message(t("保留策略已保存"));
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSavingRetention(false);
    }
  };
  const compactStorage = async () => {
    try {
      setCompacting(true);
      const { bytes_before, bytes_after } = await api.compactStorage();
      const mb = (bytes: number) => (bytes / 1_048_576).toFixed(1);
      message(bytes_after < bytes_before
        ? t("数据库已压缩：{before} MB → {after} MB", { before: mb(bytes_before), after: mb(bytes_after) })
        : t("数据库已压缩，当前没有可回收的空间"));
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setCompacting(false);
    }
  };
  const editProxy = () => {
    if (!outboundProxy) return;
    setProxyDraft({ mode: outboundProxy.mode, address: outboundProxy.address, auth_enabled: outboundProxy.auth_enabled, username: outboundProxy.username, password: "" });
    setEditingProxy(true);
  };
  const cancelProxyEdit = () => {
    if (outboundProxy) {
      setProxyDraft({ mode: outboundProxy.mode, address: outboundProxy.address, auth_enabled: outboundProxy.auth_enabled, username: outboundProxy.username, password: "" });
    }
    setEditingProxy(false);
  };
  const saveProxy = async () => {
    try {
      setSavingProxy(true);
      const saved = await api.setProxySettings({ ...proxyDraft, password: proxyDraft.password || undefined });
      setOutboundProxy(saved);
      setProxyDraft({ mode: saved.mode, address: saved.address, auth_enabled: saved.auth_enabled, username: saved.username, password: "" });
      setEditingProxy(false);
      message(t("代理设置已保存"));
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSavingProxy(false);
    }
  };
  const editTab = () => {
    if (!tabSettings) return;
    setTabDraft(tabSettings);
    setEditingTab(true);
  };
  const cancelTabEdit = () => {
    if (tabSettings) setTabDraft(tabSettings);
    setEditingTab(false);
  };
  const saveTab = async () => {
    try {
      if (tabDraft.mode === "custom" && !tabDraft.address.trim()) throw new Error(t("TAB 服务地址不能为空"));
      setSavingTab(true);
      const saved = await api.setTabSettings({ ...tabDraft, address: tabDraft.address.trim() });
      setTabSettings(saved);
      setTabDraft(saved);
      setEditingTab(false);
      message(t("TAB 设置已保存"));
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSavingTab(false);
    }
  };
  const updateCacheWarmup = async (enabled: boolean) => {
    setSavingCacheWarmup(true);
    try {
      setCacheWarmup((await api.setCacheWarmup(enabled)).enabled);
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSavingCacheWarmup(false);
    }
  };
  const updateMinimalMode = async (enabled: boolean) => {
    setSavingMinimalMode(true);
    try {
      await publishOperatorChange(api.setMinimalMode(enabled));
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSavingMinimalMode(false);
    }
  };
  useEffect(()=>{if(minimal.error)message(minimal.error);},[minimal.error,message]);
  const clearTitle = clearScope === "all" ? t("确定要清理全部统计数据吗？") : t("确定要清理详细记录吗？");
  const clearDescription = clearScope === "all"
    ? t("所有调用汇总、详细内容和追踪记录都会被删除。模型配置、CA 和应用设置不会受到影响，此操作无法撤销。")
    : t("仅删除请求、响应和追踪附件等详细内容，保留调用汇总、统计指标和配置。");
  const content = (
    <div className={styles.page}>
      <TitledCard title={t("Agent 设置")}>
        <div className={styles.settingRow}>
          <div>
            <strong>{t("极简模式")}</strong>
            <small>{t("从下一轮 Agent 请求开始使用精简提示词，仅保留 Shell 和可用的代码检索、浏览器工具。")}</small>
          </div>
          <Checkbox
            label={t("极简模式")}
            checked={minimalMode === true}
            disabled={minimalMode === null || savingMinimalMode}
            onChange={(checked) => void updateMinimalMode(checked)}
          />
        </div>
      </TitledCard>
      <TitledCard title={t("调用观测")}>
        <div className={styles.settingRow}>
          <div>
            <strong>{t("详细模式")}</strong>
            <small>
              {t("额外保存完整请求和流响应；默认只保存时间、状态与用量。")}
            </small>
          </div>
          <Checkbox
            label={t("详细模式")}
            checked={detailed}
            onChange={(checked) => void appStore.updateDetailed(checked)}
          />
        </div>
      </TitledCard>
      <TitledCard title={t("缓存补热")}>
        <div className={styles.settingRow}>
          <div>
            <strong>{t("空闲后补热")}</strong>
            <small>{t("本地接管的长对话空闲 15 分钟后最多重放一次请求。补热可能产生额外费用，不会向对话添加消息。")}</small>
          </div>
          <Checkbox label={t("空闲后补热")} checked={cacheWarmup === true} disabled={cacheWarmup === null || savingCacheWarmup} onChange={(checked) => void updateCacheWarmup(checked)} />
        </div>
      </TitledCard>
      <TitledCard title={t("端口设置")} action={editingPorts ? (
        <div className={styles.cardActions}>
          <Button size="small" disabled={savingPorts} onClick={cancelPortEdit}>{t("取消")}</Button>
          <Button variant="primary" size="small" disabled={savingPorts} onClick={() => void savePorts()}>{savingPorts ? t("保存中…") : t("保存")}</Button>
        </div>
      ) : (
        <TextButton  onClick={editPorts}>{t("编辑")}</TextButton>
      )}>
        <div className={styles.portSettings}>
          <div className={styles.portFields}>
            {editingPorts ? <><FormField
              label={t("代理端口")}
              hint={t("Cursor 使用的本地代理端口；填写 0 时启动时随机选择。")}
            >
              <TextInput
                type="number"
                min={0}
                max={65535}
                step={1}
                value={proxyPort}
                onChange={(event) => setProxyPort(event.target.value)}
              />
            </FormField>
            <FormField
              label={t("服务端口")}
              hint={t(
                "桌面前端连接的本地管理服务端口；填写 0 时启动时随机选择。",
              )}
            >
              <TextInput
                type="number"
                min={0}
                max={65535}
                step={1}
                value={servicePort}
                onChange={(event) => setServicePort(event.target.value)}
              />
            </FormField></> : <>
              <div className={styles.portValue}><strong>{t("代理端口")}</strong><span>{ports.proxy_port}</span></div>
              <div className={styles.portValue}><strong>{t("服务端口")}</strong><span>{ports.service_port}</span></div>
            </>}
          </div>
          <div className={styles.portFooter}>
            <small>
              {t(
                "端口被占用时会自动选择新的随机端口并保存。修改后需要重启软件才会生效。",
              )}
            </small>
          </div>
        </div>
      </TitledCard>
      <ExternalApiSettingsCard />
      <ProxySettingsCard settings={outboundProxy} draft={proxyDraft} editing={editingProxy} saving={savingProxy} onDraftChange={setProxyDraft} onEdit={editProxy} onCancel={cancelProxyEdit} onSave={() => void saveProxy()} />
      <TabSettingsCard settings={tabSettings} draft={tabDraft} editing={editingTab} saving={savingTab} onDraftChange={setTabDraft} onEdit={editTab} onCancel={cancelTabEdit} onSave={() => void saveTab()} />
      <VisionSettingsCard />
      <BrowserDevToolsCard />
      <LocalRunSettingsCard />
      <RemoteControlCard />
      <CommitSettingsCard />
      <AppLifecycleSettingsCard />
      <MigrationSettingsCard />
      <LegacyModelImport>{({ busy, previewing, open }) => <TitledCard title={t("导入")}>
        <div className={styles.importRow}>
          <div>
            <strong>{t("旧版配置")}</strong>
            <small>{t("从本机旧版配置读取模型；确认前会显示新增和已存在的模型。")}</small>
          </div>
          <Button size="small" disabled={busy} onClick={open}>
            {previewing ? t("读取中…") : t("查看并导入")}
          </Button>
        </div>
      </TitledCard>}</LegacyModelImport>
      <TitledCard title={t("语言")}>
        <div className={styles.settingRow}>
          <div>
            <strong>{t("界面语言")}</strong>
            <small>{t("默认跟随操作系统；不支持的系统语言使用英文。当前：{language}", { language: locale === "zh-CN" ? "简体中文" : locale === "pt-BR" ? "Português (Brasil)" : "English" })}</small>
          </div>
          <div className={styles.languageControl}>
            <Select
              value={preference}
              ariaLabel={t("界面语言")}
              options={[
                { value: "system", label: t("跟随系统") },
                { value: "zh-CN", label: "简体中文" },
                { value: "en-US", label: "English" },
                { value: "pt-BR", label: "Português (Brasil)" },
              ]}
              onChange={(value) => setLocalePreference(value as LocalePreference)}
            />
          </div>
        </div>
      </TitledCard>
      <TitledCard title={t("主题")}>
        <div className={styles.themeActions}>
          {themeOptions.map(({ id }) => (
            <button
              className={theme === id ? styles.selected : ""}
              key={id}
              onClick={() => appStore.selectTheme(id)}
            >
              {id === "default-dark" ? t("默认暗色") : t("默认亮色")}
            </button>
          ))}
        </div>
      </TitledCard>
      <TitledCard title={t("存储管理")}>
        <div className={styles.storageRow}>
          <div>
            <strong>{t("统计数据")}</strong>
            <small>{storage ? t("调用记录 {calls} 条 · 追踪记录 {traces} 条", { calls: storage.call_count, traces: storage.trace_count }) : t("计算中…")}</small>
          </div>
          <TextButton


            onClick={() => { setClearScope("details"); setConfirmClear(true); }}
          >
            {t("清理存储空间")}
          </TextButton>
        </div>
        <div className={styles.storageRow}>
          <div>
            <strong>{t("数据保留")}</strong>
            <small>{retention ? t("超过保留期的模型调用记录(含请求、响应和追踪附件)会被自动删除(当前保留 {days} 天)。对话和设置不受影响。", { days: retention.policy === "unlimited" ? t("全部") : retention.policy === "custom" ? String(retention.custom_days) : retention.policy === "180_days" ? "180" : "90" }) : t("超过保留期的模型调用记录(含请求、响应和追踪附件)会被自动删除。对话和设置不受影响。")}</small>
          </div>
          <div className={styles.retentionControls}>
            <Select
              value={retentionDraft?.policy ?? "90_days"}
              ariaLabel={t("数据保留时长")}
              options={[
                { value: "90_days", label: t("90 天(默认)") },
                { value: "180_days", label: t("180 天") },
                { value: "custom", label: t("自定义") },
                { value: "unlimited", label: t("无限制") },
              ]}
              onChange={(value) => setRetentionDraft((draft) => draft && { ...draft, policy: value as RetentionPolicy })}
            />
            {retentionDraft?.policy === "custom" && (
              <TextInput
                type="number"
                min={1}
                max={3650}
                aria-label={t("自定义天数")}
                value={String(retentionDraft.custom_days)}
                onChange={(event) => {
                  const custom_days = Number(event.target.value) || 0;
                  setRetentionDraft((draft) => draft && { ...draft, custom_days });
                }}
              />
            )}
            <TextButton


              disabled={savingRetention || !retentionDraft}
              onClick={() => void saveRetention()}
            >
              {savingRetention ? t("保存中…") : t("保存")}
            </TextButton>
          </div>
        </div>
        <div className={styles.storageRow}>
          <div>
            <strong>{t("压缩数据库")}</strong>
            <small>{t("把已删除数据占用的空间还给磁盘。压缩期间数据库会被独占，通常只需要几秒。")}</small>
          </div>
          <TextButton


            disabled={compacting}
            onClick={() => void compactStorage()}
          >
            {compacting ? t("压缩中…") : t("压缩")}
          </TextButton>
        </div>
      </TitledCard>
      <ConfirmDialog
        open={confirmClear}
        title={clearTitle}
        busy={clearing}
        cancelLabel={t("取消")}
        confirmLabel={t("确认清理")}
        onCancel={() => setConfirmClear(false)}
        onConfirm={() => void clearStorage()}
      >
        <div className={styles.confirmContent}>
          <Select
            value={clearScope}
            ariaLabel={t("清理范围")}
            options={[
              { value: "details", label: t("仅清理详细记录") },
              { value: "all", label: t("清理全部统计数据") },
            ]}
            onChange={(value) => setClearScope(value as StatisticsStorageScope)}
          />
          <small>{clearDescription}</small>
        </div>
      </ConfirmDialog>
    </div>
  );
  return <PageContent title={t("设置")} sections={[{ key: "settings", estimatedHeight: 1200, content }]} />;
}
