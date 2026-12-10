//! Built-in Google AI Ultra plugin card; setup stays here and model management opens the Pi provider.
import { useNavigate } from "react-router-dom";
import { PI_PROVIDER } from "../models/cursorProviders";
import { PiAccessAction, PiAccessDetails, PiBadge, piSession, usePiStatus } from "../models/PiAccess";
import { piGroupName, piSummary } from "../models/PiProvider";
import { piStage } from "../models/piSession";
import { ProviderIcon } from "../models/ProviderParts";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import styles from "./PluginManagementPage.module.scss";

export function PiEntry() {
  const navigate = useNavigate();
  const pi = usePiStatus();
  const stage = piStage(pi.status);
  const catalog = pi.status?.catalog;
  return <Card className={styles.pluginCard}>
    <div className={styles.pluginCardTop}>
      <span className={styles.pluginIcon} aria-hidden><ProviderIcon provider={PI_PROVIDER} size="2.6em" /></span>
      <div className={styles.pluginIdentity}>
        <span className={styles.pluginTitle}>
          <span className={styles.pluginName}>{piGroupName(catalog)}</span>
          <span className={styles.builtinTag}>{t("内置")}</span>
        </span>
        <span className={styles.pluginDescription}>{t("官方 Pi RPC 通道，支持 Google AI Ultra 登录并将全部工具转发给 BYOK 执行")}</span>
      </div>
      <div className={styles.pluginState}><PiBadge pi={pi} /></div>
    </div>
    <PiAccessDetails pi={pi} />
    <div className={styles.cardFooter}>
      <span className={styles.footerNote}>{stage === "connected" && catalog ? piSummary(catalog) : null}</span>
      <div className={styles.footerActions}>
        <PiAccessAction pi={pi} />
        {stage === "ready" && <Button size="small" variant="primary" disabled={!!pi.busy} onClick={() => void piSession.connect()}>
          {pi.busy === "connect" ? t("处理中…") : t("连接模型")}
        </Button>}
        {(stage === "connected" || stage === "ready") && <Button size="small" onClick={() => navigate(`/harness/cursor?open=${PI_PROVIDER}`)}>{t("管理模型")}</Button>}
      </div>
    </div>
  </Card>;
}
