//! Configures per-SSH-host auto-approval for desktop `local_run` commands.
import { useEffect, useState } from "react";
import { api, type LocalRunSettingsView } from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import { TextInput } from "../../shared/ui/FormControls";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useMessage } from "../../shared/ui/message";
import styles from "./LocalRunSettingsCard.module.scss";

export function LocalRunSettingsCard() {
  const message = useMessage();
  const [settings, setSettings] = useState<LocalRunSettingsView | null>(null);
  const [saving, setSaving] = useState(false);
  const [draftHost, setDraftHost] = useState("");

  useEffect(() => {
    void api.localRunSettings().then(setSettings, () => setSettings(null));
  }, []);

  const isAllowed = (host: string) =>
    settings?.auto_allow_ssh_hosts.some((item) => item.toLowerCase() === host.toLowerCase()) ?? false;

  const saveHosts = async (nextHosts: string[], feedback?: string) => {
    setSaving(true);
    try {
      const saved = await api.setLocalRunSettings(nextHosts);
      setSettings(saved);
      if (feedback) message(feedback);
    } catch (cause) {
      message(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSaving(false);
    }
  };

  const toggleHost = (host: string, checked: boolean) => {
    if (!settings) return;
    const lower = host.toLowerCase();
    const filtered = settings.auto_allow_ssh_hosts.filter((item) => item.toLowerCase() !== lower);
    const next = checked ? [...filtered, host] : filtered;
    void saveHosts(next);
  };

  const addHost = () => {
    const trimmed = draftHost.trim();
    if (!trimmed || !settings) return;
    if (isAllowed(trimmed)) {
      setDraftHost("");
      return;
    }
    setDraftHost("");
    void saveHosts([...settings.auto_allow_ssh_hosts, trimmed], t("已允许 {host} 直接执行本机命令", { host: trimmed }));
  };

  return (
    <TitledCard title={t("本机命令 (local_run)")}>
      <div className={styles.content}>
        <div className={styles.intro}>
          <strong>{t("SSH 主机直通")}</strong>
          <small>
            {t("默认每个对话首次调用本机命令时确认一次，允许后该对话内后续命令自动放行。勾选下方 SSH 主机后，来自该主机的对话可直接执行本机命令，无需弹窗确认。")}
          </small>
        </div>
        {settings === null ? (
          <span className={styles.empty}>{t("加载中…")}</span>
        ) : settings.known_ssh_hosts.length > 0 ? (
          <div className={styles.hosts}>
            {settings.known_ssh_hosts.map((host) => (
              <div key={host} className={styles.hostRow}>
                <span className={styles.hostName}>{host}</span>
                <Checkbox
                  label={t("允许直接执行")}
                  checked={isAllowed(host)}
                  disabled={saving}
                  onChange={(checked) => toggleHost(host, checked)}
                />
              </div>
            ))}
          </div>
        ) : (
          <span className={styles.empty}>{t("暂未检测到已配置的 SSH 主机，可手动添加别名。")}</span>
        )}
        <div className={styles.addRow}>
          <div className={styles.addInput}>
            <TextInput
              value={draftHost}
              placeholder={t("输入 SSH 主机别名，例如 linux-server")}
              disabled={saving || settings === null}
              onChange={(event) => setDraftHost(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  addHost();
                }
              }}
            />
          </div>
          <Button size="small" disabled={saving || settings === null || !draftHost.trim()} onClick={addHost}>
            {t("添加并允许")}
          </Button>
        </div>
      </div>
    </TitledCard>
  );
}
