//! A local consent screen for the Pi demo; only the fake login nonce is shared.
import { useState } from "react";
import { createRoot } from "react-dom/client";
import { initializeI18n } from "../i18n/store";
import { applyTheme, type ThemeId } from "../shared/theme/theme";
import { Button } from "../shared/ui/Button";
import { Card } from "../shared/ui/Card";
import { FormField, TextInput } from "../shared/ui/FormControls";
import providerStyles from "../features/models/Providers.module.scss";
import { approveDemoPiLogin, demoPiCallbackUrl } from "./pi.ts";
import styles from "./PiAuthorization.module.scss";
import "../styles/globals.scss";

function PiAuthorization({ login }: { login: string }) {
  const [approved, setApproved] = useState(false);
  return <Card as="main" className={`${providerStyles.intro} ${styles.consent}`}>
    <strong>{t("Google AI Ultra 演示授权")}</strong>
    <span>{approved
      ? t("演示授权已完成，可以关闭此页面并返回 BYOK。")
      : t("此页面仅模拟授权，不会访问 Google 或要求填写账号。")}</span>
    {!approved && <Button variant="primary" onClick={() => setApproved(approveDemoPiLogin(login))}>{t("同意演示授权")}</Button>}
    <FormField label={t("演示回调链接")} hint={t("如果没有自动返回，请复制此链接并粘贴到 BYOK。")}>
      <TextInput value={demoPiCallbackUrl(login)} readOnly onFocus={event => event.target.select()} />
    </FormField>
  </Card>;
}

export function showDemoPiAuthorization(login: string, theme: ThemeId) {
  initializeI18n();
  applyTheme(theme);
  createRoot(document.getElementById("root")!).render(<PiAuthorization login={login} />);
}
