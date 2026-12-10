//! Shows whether a browser is connected; the extension connects by itself.
import { useEffect, useState } from "react";
import { api } from "../../shared/api";
import { TitledCard } from "../../shared/ui/TitledCard";
import { watchBrowserConnection } from "./browserConnection";
import styles from "./CommitSettingsCard.module.scss";

const REFRESH_INTERVAL_MS = 3_000;

export function BrowserDevToolsCard() {
  const [connected, setConnected] = useState<boolean | null>(null);
  useEffect(() => watchBrowserConnection(api.browserDevTools, setConnected, REFRESH_INTERVAL_MS), []);
  return <TitledCard title={t("浏览器 DevTools")}>
    <div className={styles.content}>
      <div className={styles.row}>
        <div className={styles.details}>
          <strong>{t("Chrome 扩展")}</strong>
          <small>{t("安装浏览器插件，Grok Build 接管你的 Chrome/Edge，享受极致的开发体验。")}</small>
        </div>
        <span className={styles.value}>{connected === null ? t("加载中…") : connected ? t("已连接") : t("未连接")}</span>
      </div>
    </div>
  </TitledCard>;
}
