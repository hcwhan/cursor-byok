//! Dedicated Agent settings page hosting local_run policy.
import { PageContent } from "../../shell/layout/PageContent";
import { LocalRunSettingsCard } from "./LocalRunSettingsCard";
import styles from "./SettingsPage.module.scss";

export function AgentSettingsPage() {
  const content = (
    <div className={styles.page}>
      <LocalRunSettingsCard />
    </div>
  );

  return <PageContent title={t("Agent 设置")} sections={[{ key: "agent-settings", estimatedHeight: 720, content }]} />;
}
