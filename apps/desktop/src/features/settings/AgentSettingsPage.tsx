//! Dedicated Agent settings page grouping minimal mode, semantic search, browser DevTools, and local_run policy.
import { useEffect, useState } from "react";
import { api } from "../../shared/api";
import { publishOperatorChange, useOperatorRevision } from "../../shared/store/operatorViews";
import { useResource } from "../../shared/store/useResource";
import { PageContent } from "../../shell/layout/PageContent";
import { Checkbox } from "../../shared/ui/Checkbox";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useMessage } from "../../shared/ui/message";
import { WorkspaceSearchEntry } from "../plugins/WorkspaceSearchEntry";
import { BrowserDevToolsCard } from "./BrowserDevToolsCard";
import { LocalRunSettingsCard } from "./LocalRunSettingsCard";
import styles from "./SettingsPage.module.scss";

export function AgentSettingsPage() {
  const message = useMessage();
  const minimal = useResource("settings-minimal", api.minimalModeSettings, useOperatorRevision());
  const minimalMode = minimal.data?.enabled ?? null;
  const [savingMinimalMode, setSavingMinimalMode] = useState(false);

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

  useEffect(() => {
    if (minimal.error) message(minimal.error);
  }, [minimal.error, message]);

  const content = (
    <div className={styles.page}>
      <TitledCard title={t("极简模式")}>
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
      <TitledCard title={t("语义检索")}>
        <WorkspaceSearchEntry embedded />
      </TitledCard>
      <BrowserDevToolsCard />
      <LocalRunSettingsCard />
    </div>
  );

  return <PageContent title={t("Agent 设置")} sections={[{ key: "agent-settings", estimatedHeight: 720, content }]} />;
}
