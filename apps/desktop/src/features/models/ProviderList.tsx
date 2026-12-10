//! The Cursor provider list, including local gateways and agents; a row opens its page.
import type { ReactNode } from "react";
import type { AcpCatalog, MagpieCatalog } from "../../shared/api";
import { Card } from "../../shared/ui/Card";
import controls from "../../shared/ui/Controls.module.scss";
import { Icon } from "../../shared/ui/Icon";
import { addIcon, chevronRightIcon } from "../../shared/ui/icons";
import { acpGroupName, acpSummary } from "./AcpProvider";
import type { CursorModelTestState } from "./CursorModelTestResult";
import { ACP_PROVIDER, MAGPIE_PROVIDER, PI_PROVIDER, testStatus, type CursorProvider, type ProviderStatus } from "./cursorProviders";
import { magpieGroupName, magpieSummary } from "./MagpieProvider";
import { piStateLabel, type PiView } from "./PiAccess";
import { piGroupName, piSummary } from "./PiProvider";
import { piStage } from "./piSession";
import { ProviderIcon } from "./ProviderParts";
import styles from "./Providers.module.scss";

export function protocolLabel(provider: CursorProvider) {
  if (provider.kind === "plugin") return t("插件");
  return provider.types.map(type => type === "anthropic" ? "Anthropic" : "OpenAI").join(" / ");
}

export function ProviderList({ providers, magpie, magpieHashes, acp, acpHashes, pi, piHashes, testResults, busy, previewingImport, onOpen, onAdd, onImport }: {
  providers: CursorProvider[];
  magpie: MagpieCatalog | null | undefined;
  magpieHashes: string[];
  acp: AcpCatalog | null | undefined;
  acpHashes: string[];
  pi: PiView;
  piHashes: string[];
  testResults: Map<string, CursorModelTestState>;
  busy: boolean;
  previewingImport: boolean;
  onOpen: (key: string) => void;
  onAdd: () => void;
  onImport: () => void;
}) {
  const magpieStatus: ProviderStatus = !magpie ? "off" : testStatus(magpieHashes, testResults) === "failed" ? "failed" : "ready";
  const magpieDetail = magpie === undefined
    ? t("正在读取状态…")
    : magpie
      ? magpieSummary(magpie)
      : t("未连接 · 自动发现本机网关，无需 API Key");
  const acpStatus: ProviderStatus = !acp ? "off" : testStatus(acpHashes, testResults) === "failed" ? "failed" : "ready";
  const acpDetail = acp === undefined
    ? t("正在读取状态…")
    : acp
      ? acpSummary(acp)
      : t("未连接 · 自动发现本机 agy 代理，无需 API Key");
  const piCatalog = pi.status?.catalog;
  const piConnected = piStage(pi.status) === "connected";
  const piStatus: ProviderStatus = piConnected ? testStatus(piHashes, testResults) === "failed" ? "failed" : "ready" : "off";

  return <Card className={`${styles.list} ${styles.providerList}`}>
    {providers.map(provider => {
      const ids = provider.kind === "manual" ? provider.models.map(model => model.model_hash) : provider.models.map(model => model.id);
      const count = t("{count} 个模型", { count: provider.models.length });
      return <ProviderRow
        key={provider.key}
        icon={<ProviderIcon provider={provider} size="1.6em" />}
        name={provider.name}
        badge={protocolLabel(provider)}
        detail={provider.kind === "manual" && provider.host !== provider.name ? `${provider.host} · ${count}` : count}
        status={testStatus(ids, testResults)}
        onOpen={() => onOpen(provider.key)}
      />;
    })}
    <ProviderRow
      icon={<ProviderIcon provider={MAGPIE_PROVIDER} size="1.6em" />}
      name={magpieGroupName(magpie)}
      badge={t("本机网关")}
      detail={magpieDetail}
      status={magpieStatus}
      readyLabel={t("已连接本机 Magpie")}
      onOpen={() => onOpen(MAGPIE_PROVIDER)}
    />
    <ProviderRow
      icon={<ProviderIcon provider={ACP_PROVIDER} size="1.6em" />}
      name={acpGroupName(acp)}
      badge={t("本机 ACP")}
      detail={acpDetail}
      status={acpStatus}
      readyLabel={t("已连接本机 Antigravity")}
      onOpen={() => onOpen(ACP_PROVIDER)}
    />
    <ProviderRow
      icon={<ProviderIcon provider={PI_PROVIDER} size="1.6em" />}
      name={piGroupName(piCatalog)}
      badge={t("本机 Pi RPC")}
      detail={piConnected && piCatalog ? piSummary(piCatalog) : piStateLabel(pi)}
      status={piStatus}
      readyLabel={t("已连接")}
      onOpen={() => onOpen(PI_PROVIDER)}
    />
    <div className={`${styles.row} ${styles.providerFooter}`}>
      <div className={styles.text}>
        <span className={styles.name}>{providers.some(provider => provider.kind === "manual") ? t("添加自定义供应商") : t("还没有自定义供应商")}</span>
        <span className={styles.detail}>{t("填写 OpenAI 或 Anthropic 兼容接口的地址、API Key 和模型。")}</span>
      </div>
      <div className={styles.actions}>
        <button type="button" className={controls.secondary} disabled={busy} onClick={onImport}>{previewingImport ? t("读取中…") : t("导入旧版配置")}</button>
        <button type="button" className={controls.primary} disabled={busy} onClick={onAdd}><Icon icon={addIcon} size="1em" />{t("添加供应商")}</button>
      </div>
    </div>
  </Card>;
}

function ProviderRow({ icon, name, badge, detail, status, readyLabel = t("测试通过"), onOpen }: {
  icon: ReactNode;
  name: string;
  badge: string;
  detail: string;
  status: ProviderStatus;
  readyLabel?: string;
  onOpen: () => void;
}) {
  return <button type="button" className={`${styles.row} ${styles.clickable}`} onClick={onOpen}>
    {icon}
    <span className={styles.text}>
      <span className={styles.name}>{name}</span>
      <span className={styles.detail} title={detail}>{badge} · {detail}</span>
    </span>
    {(status === "ready" || status === "failed") && <span
      className={styles.dot}
      data-status={status}
      role="img"
      aria-label={status === "failed" ? t("测试失败") : readyLabel}
    />}
    <Icon className={styles.chevron} icon={chevronRightIcon} size="1.1em" />
  </button>;
}
