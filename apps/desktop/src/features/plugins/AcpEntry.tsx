//! Built-in Antigravity entry in the plugin list: the local `agy acp` agent needs no install from us, it is discovered and synced by the app.
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { useEffect, useState } from "react";
import { useKeepAliveContext } from "keepalive-for-react";
import { useNavigate } from "react-router-dom";
import { api, type AcpCatalog } from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { Icon } from "../../shared/ui/Icon";
import { providerIcon } from "../../shared/ui/icons";
import { brandIconUrl } from "../../shared/utils/brandIcons";
import styles from "./PluginManagementPage.module.scss";

export function AcpEntry() {
  const navigate = useNavigate();
  const [catalog, setCatalog] = useState<AcpCatalog | null | undefined>(undefined);
  // The page is kept alive, so a connection made on the Cursor page only shows
  // up here when this entry reloads as the page becomes active again.
  const { active } = useKeepAliveContext();

  useEffect(() => {
    if (!active) return;
    let cancelled = false;
    void api.acp().then(value => {
      if (!cancelled) setCatalog(value);
    }, () => {
      if (!cancelled) setCatalog(null);
    });
    return () => { cancelled = true; };
  }, [active]);

  const enabled = catalog?.models.filter(model => !catalog.disabled.includes(model.id)).length ?? 0;
  const stateBadge = catalog === undefined
    ? <StatusBadge>{t("读取中…")}</StatusBadge>
    : catalog === null
      ? <StatusBadge>{t("未连接")}</StatusBadge>
      : <StatusBadge tone="success">{t("已连接")}</StatusBadge>;
  const note = catalog === undefined
    ? ""
    : catalog === null
      ? t("未检测到本机 Antigravity CLI，安装登录后自动连接")
      : t("已启用 {enabled} / {total} 个模型", { enabled, total: catalog.models.length });

  return (
    <Card className={styles.pluginCard}>
      <div className={styles.pluginCardTop}>
        <span className={styles.pluginIcon} aria-hidden>
          <Icon mask={brandIconUrl("google")} icon={providerIcon} size="2.6em" />
        </span>
        <div className={styles.pluginIdentity}>
          <span className={styles.pluginTitle}>
            <span className={styles.pluginName}>{catalog?.group_name?.trim() || "Antigravity"}</span>
            <span className={styles.builtinTag}>{t("内置")}</span>
          </span>
          <span className={styles.pluginDescription}>{t("本机 ACP 代理，无需 API Key；自动发现 agy 并同步模型目录")}</span>
        </div>
        <div className={styles.pluginState}>{stateBadge}</div>
      </div>
      <div className={styles.cardFooter}>
        <span className={styles.footerNote}>{note}</span>
        <div className={styles.footerActions}>
          <Button onClick={() => navigate("/harness/cursor?open=acp")}>{t("管理模型")}</Button>
        </div>
      </div>
    </Card>
  );
}
