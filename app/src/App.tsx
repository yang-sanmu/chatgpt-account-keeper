import { useEffect, useState } from "react";
import { useKeeperStore } from "@/store/keeperStore";
import { useShallow } from "zustand/react/shallow";
import { applyTheme, watchSystemTheme } from "@/lib/theme";
import { TooltipProvider } from "@/components/ui/tooltip";
import { GlobalOverlays } from "@/components/overlays";
import { AppShell } from "@/components/layout/app-shell";
import { PagePlaceholder } from "@/pages/placeholder";
import { AccountsPage } from "@/pages/accounts/accounts-page";
import { OverviewPage } from "@/pages/overview/overview-page";
import { OperationsPage } from "@/pages/operations/operations-page";
import { HistoryPage } from "@/pages/history/history-page";
import { ProxiesPage } from "@/pages/proxies/proxies-page";
import { ConversationsPage } from "@/pages/conversations/conversations-page";
import { ProfilesPage } from "@/pages/profiles/profiles-page";
import { SettingsPage } from "@/pages/settings/settings-page";
import { VpsDeployPage } from "@/pages/vps-deploy/vps-deploy-page";
import { DoPoolPage } from "@/pages/do-pool/do-pool-page";
import { NetworkPage } from "@/pages/network/network-page";
import { TemporaryWindowsPage } from "@/pages/temporary-windows/temporary-windows-page";
import { IcloudPage } from "@/pages/icloud/icloud-page";
import { FirstRunWizard } from "@/pages/first-run/first-run-wizard";
import { Card, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Button } from "@/components/ui/button";
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { exitAll } from "@/ipc/bridge";
import { AlertTriangle, KeyRound, Loader2 } from "lucide-react";

const RESETTABLE_KEY_ERROR_CODES = new Set([
  "KEY_MISSING",
  "KEY_CORRUPTED",
  "KEY_UNREADABLE",
]);

function CoreStartupRecoveryCard() {
  const { startupInfo, resetCoreKeyAndSecrets } = useKeeperStore(
    useShallow((state) => ({
      startupInfo: state.startupInfo,
      resetCoreKeyAndSecrets: state.resetCoreKeyAndSecrets,
    }))
  );
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [resetting, setResetting] = useState(false);

  const coreError = startupInfo?.coreError;
  if (!startupInfo || !coreError) return null;

  const canResetKey = RESETTABLE_KEY_ERROR_CODES.has(coreError.code);

  const handleConfirmReset = async () => {
    if (resetting) return;
    setResetting(true);
    try {
      await resetCoreKeyAndSecrets();
      setConfirmOpen(false);
    } finally {
      setResetting(false);
    }
  };

  return (
    <div className="flex h-screen w-full items-center justify-center bg-app p-6 text-primary">
      <Card className="w-full max-w-xl border-danger/40">
        <CardHeader className="space-y-2">
          <div className="flex items-center gap-2 text-danger">
            <AlertTriangle className="size-5 shrink-0" />
            <CardTitle className="text-lg">核心存储启动受阻</CardTitle>
          </div>
          <CardDescription className="font-mono text-xs text-danger">
            错误码：{coreError.code}
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4 text-sm">
          <p className="rounded-md bg-danger-soft p-3 text-danger">{coreError.message}</p>
          <div className="space-y-1.5 rounded-md bg-sunken p-3 text-xs text-secondary">
            <div className="break-all">
              <span className="font-medium text-primary">数据目录：</span>
              <span className="font-mono">{startupInfo.dataDirectory}</span>
            </div>
            {startupInfo.ipcKeyFile && (
              <div className="break-all">
                <span className="font-medium text-primary">主密钥文件：</span>
                <span className="font-mono">{startupInfo.ipcKeyFile}</span>
              </div>
            )}
          </div>
          <p className="text-secondary">
            {canResetKey
              ? "程序已停止写入且未覆盖现有密钥文件。请优先从备份恢复上述 ipc.key 后重启应用；若确实无法找回原密钥，可明确确认后清空旧加密凭据并重新生成主密钥。"
              : "程序已停止写入以保护现有数据库，请排查数据目录或从备份恢复后重启应用。"}
          </p>
        </CardContent>
        <CardFooter className="justify-end gap-2 border-t border-subtle pt-4">
          <Button variant="outline" onClick={() => void exitAll(false)} disabled={resetting}>
            退出应用
          </Button>
          {canResetKey && (
            <Button
              variant="danger"
              onClick={() => setConfirmOpen(true)}
              disabled={resetting}
            >
              <KeyRound className="mr-1.5 size-4" />
              重置主密钥并清空凭据
            </Button>
          )}
        </CardFooter>
      </Card>

      <AlertDialog open={confirmOpen} onOpenChange={(open) => !resetting && setConfirmOpen(open)}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>确认重置主密钥并清空旧加密凭据？</AlertDialogTitle>
            <AlertDialogDescription>
              此操作将替换当前 ipc.key 并生成新主密钥，同时清空数据库中已加密的敏感凭据
              （accessToken、IMAP 密码、账号密码、TOTP 密钥、VPS 加密凭据与 DO API Token / 预设密钥）。若共享配置根下还有其他数据目录，更换主密钥后它们已保存的加密凭据也会一并失效；账号列表、分组与常规设置会完整保留。
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={resetting}>取消</AlertDialogCancel>
            <Button
              variant="danger"
              onClick={() => void handleConfirmReset()}
              disabled={resetting}
            >
              {resetting && <Loader2 className="mr-1.5 size-4 animate-spin" />}
              确认重置
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}

function AppContent() {
  const { initializing, startupInfo, nav } = useKeeperStore(
    useShallow((state) => ({
      initializing: state.initializing,
      startupInfo: state.startupInfo,
      nav: state.nav,
    }))
  );

  if (initializing) {
    return (
      <div className="flex h-screen w-full items-center justify-center bg-app text-muted">
        <Loader2 className="size-8 animate-spin" />
      </div>
    );
  }

  if (startupInfo?.coreError) {
    return <CoreStartupRecoveryCard />;
  }

  if (startupInfo && !startupInfo.initialized) {
    return <FirstRunWizard />;
  }

  // Map nav keys to their localized names for the placeholder
  const navNames: Record<string, string> = {
    settings: "设置",
  };

  return (
    <AppShell>
      {nav === "overview" ? (
        <OverviewPage />
      ) : nav === "accounts" ? (
        <AccountsPage />
      ) : nav === "temporaryWindows" ? (
        <TemporaryWindowsPage />
      ) : nav === "icloud" ? (
        <IcloudPage />
      ) : nav === "operations" ? (
        <OperationsPage />
      ) : nav === "history" ? (
        <HistoryPage />
      ) : nav === "proxies" ? (
        <ProxiesPage />
      ) : nav === "vpsDeploy" ? (
        <VpsDeployPage />
      ) : nav === "doPool" ? (
        <DoPoolPage />
      ) : nav === "network" ? (
        <NetworkPage />
      ) : nav === "conversations" ? (
        <ConversationsPage />
      ) : nav === "profiles" ? (
        <ProfilesPage />
      ) : nav === "settings" ? (
        <SettingsPage />
      ) : (
        <PagePlaceholder name={navNames[nav] || nav} />
      )}
    </AppShell>
  );
}

export function App() {
  const { bootstrapApp, teardown, theme } = useKeeperStore(
    useShallow((state) => ({
      bootstrapApp: state.bootstrapApp,
      teardown: state.teardown,
      theme: state.desktopSettings.theme,
    }))
  );

  // Bootstrap
  useEffect(() => {
    void bootstrapApp();
    return () => teardown();
  }, [bootstrapApp, teardown]);

  // Theme application
  useEffect(() => {
    applyTheme(theme);
    if (theme === "system") {
      const unsubscribe = watchSystemTheme(() => applyTheme("system"));
      return unsubscribe;
    }
  }, [theme]);

  return (
    <TooltipProvider>
      {/* 
        CRITICAL: GlobalOverlays must render at the same level as AppContent, 
        and not inside it. If nested inside AppContent, early returns for 
        initializing/first-run would cause overlays (like close confirm dialog) 
        to be unmounted, making the app unclosable.
      */}
      <GlobalOverlays />
      <AppContent />
    </TooltipProvider>
  );
}
