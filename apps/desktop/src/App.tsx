import { lazy, Suspense, useEffect, useRef, type ReactElement } from "react";
import { HashRouter, Navigate, Route, Routes } from "react-router-dom";
import { TooltipProvider } from "./shared/ui/Tooltip";
import { MessageProvider } from "./shared/ui/MessageProvider";
import { useMessage } from "./shared/ui/message";
import { AppFrame } from "./shell/AppFrame";
import { AppLayout } from "./shell/AppLayout";
import { HomePage } from "./features/home/HomePage";
import { StaleDaemonPrompt } from "./features/models/StaleDaemonPrompt";
import { useAppStore } from "./shared/store/appStore";
import { updateStore } from "./shared/store/updateStore";

import { EmptyState } from "./shared/ui/EmptyState";

const SnapshotPage=lazy(()=>import("./features/snapshot/SnapshotPage").then(m=>({default:m.SnapshotPage})));
const CallsPage=lazy(()=>import("./features/calls/CallsPage").then(m=>({default:m.CallsPage})));
const CursorSettingsPage=lazy(()=>import("./features/models/CursorSettingsPage").then(m=>({default:m.CursorSettingsPage})));
const PluginManagementPage=lazy(()=>import("./features/plugins/PluginManagementPage").then(m=>({default:m.PluginManagementPage})));
const AgentSettingsPage=lazy(()=>import("./features/settings/AgentSettingsPage").then(m=>({default:m.AgentSettingsPage})));
const SettingsPage=lazy(()=>import("./features/settings/SettingsPage").then(m=>({default:m.SettingsPage})));

function deferred(page:ReactElement) { return <Suspense fallback={<EmptyState>{t("正在加载…")}</EmptyState>}>{page}</Suspense>; }

const AUTO_UPDATE_CHECK_INTERVAL_MS = 6 * 60 * 60 * 1_000;

export function App() {
  return (
    <TooltipProvider>
      <HashRouter>
        <Routes>
          <Route element={<AppFrame />}>
            <Route element={<AppLayout />}>
              <Route index element={<HomePage />} />
              <Route path="snapshot" element={deferred(<SnapshotPage />)} />
              <Route path="calls" element={deferred(<CallsPage />)} />
              <Route path="harness/cursor" element={deferred(<CursorSettingsPage />)} />
              <Route path="agent" element={deferred(<AgentSettingsPage />)} />
              <Route path="plugins" element={deferred(<PluginManagementPage />)} />
              <Route path="settings" element={deferred(<SettingsPage />)} />
            </Route>
            <Route path="*" element={<Navigate to="/" replace />} />
          </Route>
        </Routes>
      </HashRouter>
      <AppMessages />
      <StaleDaemonPrompt />
    </TooltipProvider>
  );
}

function AppMessages() {
  const { error } = useAppStore();
  const previousError = useRef<string | null>(null);
  const lastAutomaticUpdateCheckAt = useRef(0);
  const showMessage = useMessage();

  useEffect(() => {
    if (error && error !== previousError.current) showMessage(error);
    previousError.current = error;
  }, [error, showMessage]);

  useEffect(() => {
    let disposed = false;
    const checkAutomatically = () => {
      const now = Date.now();
      if (now - lastAutomaticUpdateCheckAt.current < AUTO_UPDATE_CHECK_INTERVAL_MS) return;
      lastAutomaticUpdateCheckAt.current = now;
      const previousVersion = updateStore.getSnapshot().availableVersion;
      void updateStore.check().then((version) => {
        if (disposed || !version || version === previousVersion) return;
        showMessage(t("发现新版本 {version}，可在设置中安装", { version }), { duration: 6_000 });
      }).catch(() => {
        if (!disposed) lastAutomaticUpdateCheckAt.current = 0;
        // Automatic checks are best-effort; manual checks in Settings report errors.
      });
    };
    const checkWhenVisible = () => {
      if (document.visibilityState === "visible") checkAutomatically();
    };

    checkAutomatically();
    window.addEventListener("focus", checkAutomatically);
    window.addEventListener("online", checkAutomatically);
    document.addEventListener("visibilitychange", checkWhenVisible);
    const timer = window.setInterval(checkAutomatically, AUTO_UPDATE_CHECK_INTERVAL_MS);
    return () => {
      disposed = true;
      window.removeEventListener("focus", checkAutomatically);
      window.removeEventListener("online", checkAutomatically);
      document.removeEventListener("visibilitychange", checkWhenVisible);
      window.clearInterval(timer);
    };
  }, [showMessage]);

  return <MessageProvider />;
}
