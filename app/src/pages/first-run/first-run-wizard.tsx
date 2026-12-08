import { useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { connectAgent, checkDataRoot, getStartupInfo, useDataRoot } from "@/ipc/bridge";
import { DataRootCheck } from "@/ipc/types";
import { useKeeperStore } from "@/store/keeperStore";
import { Card, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Button } from "@/components/ui/button";
import { AlertCircle, CheckCircle2, FolderOpen, Loader2, Server } from "lucide-react";
import { notify } from "@/lib/notify";

type WizardStep = "menu" | "data-root-check" | "restart-required";

export function FirstRunWizard() {
  const startupInfo = useKeeperStore((s) => s.startupInfo);
  const dataDirectoryFromEnv = Boolean(startupInfo?.dataDirectoryFromEnv);
  const [step, setStep] = useState<WizardStep>("menu");
  const [loading, setLoading] = useState(false);
  const [dataRootCheck, setDataRootCheck] = useState<DataRootCheck | null>(null);

  // 路径 A：创建全新空库
  const handleCreateNew = async () => {
    if (loading) return;
    setLoading(true);
    try {
      await connectAgent(true);
      // 初始化成功后 Rust 会推送 bootstrap，store 自动切入主界面。
    } catch (error) {
      notify.error("创建数据目录失败", error);
      // 若共享配置根存在损坏/不可读主密钥，拉取最新 startupInfo 切入恢复界面。
      const latest = await getStartupInfo().catch(() => null);
      if (latest?.coreError) {
        useKeeperStore.setState({ startupInfo: latest });
      }
      setLoading(false);
    }
  };

  // 路径 B：选择已有或自定义数据目录
  const handlePickDataRoot = async () => {
    if (loading || dataDirectoryFromEnv) return;
    try {
      const selected = await open({ directory: true });
      if (!selected || typeof selected !== "string") return;

      setLoading(true);
      const res = await checkDataRoot(selected);
      setDataRootCheck(res);
      setStep("data-root-check");
    } catch (error) {
      notify.error("检查数据目录失败", error);
    } finally {
      setLoading(false);
    }
  };

  const handleConfirmDataRoot = async () => {
    if (!dataRootCheck || !dataRootCheck.ok) return;
    setLoading(true);
    try {
      await useDataRoot(dataRootCheck.path);
      setStep("restart-required");
    } catch (error) {
      notify.error("设置数据目录失败", error);
      setLoading(false);
    }
  };

  return (
    <div className="flex h-screen w-full items-center justify-center bg-app p-4 text-primary">
      <div className="w-full max-w-2xl">
        {step === "menu" && (
          <div className="space-y-6">
            <div className="text-center space-y-2 mb-8">
              <h1 className="text-xl font-semibold tracking-tight">欢迎使用</h1>
              <p className="text-secondary text-base">请选择数据初始化方式</p>
            </div>

            {dataDirectoryFromEnv && (
              <div className="p-4 bg-warn-soft border border-warn/40 rounded-lg text-sm space-y-1">
                <div className="flex items-center gap-2 font-medium text-warn">
                  <AlertCircle className="size-4 shrink-0" />
                  <span>当前数据目录由环境变量覆盖</span>
                </div>
                <p className="text-secondary">
                  检测到环境变量 <span className="font-mono text-xs">GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT</span> 已设置为：
                </p>
                <p className="font-mono text-xs break-all text-primary">{startupInfo?.dataDirectory}</p>
                <p className="text-xs text-muted">
                  在此生效期间无法通过界面切换数据目录；如需切换，请修改或移除该环境变量后重启应用。
                </p>
              </div>
            )}

            <Card
              className="hover:border-accent cursor-pointer transition-colors"
              onClick={handleCreateNew}
            >
              <CardHeader>
                <div className="flex items-center gap-3">
                  <div className="p-2 bg-accent-soft text-accent rounded-lg">
                    {loading ? <Loader2 className="size-5 animate-spin" /> : <Server className="size-5" />}
                  </div>
                  <div>
                    <CardTitle className="text-lg">新建空库</CardTitle>
                    <CardDescription>
                      {dataDirectoryFromEnv
                        ? "在环境变量指定的数据目录中初始化一个新的空库。"
                        : "在默认位置初始化一个新的空数据目录，适合全新开始。"}
                    </CardDescription>
                  </div>
                </div>
              </CardHeader>
            </Card>

            <Card
              className={
                dataDirectoryFromEnv
                  ? "opacity-55 cursor-not-allowed"
                  : "hover:border-accent cursor-pointer transition-colors"
              }
              aria-disabled={dataDirectoryFromEnv || undefined}
              onClick={handlePickDataRoot}
            >
              <CardHeader>
                <div className="flex items-center gap-3">
                  <div className="p-2 bg-accent-soft text-accent rounded-lg">
                    <FolderOpen className="size-5" />
                  </div>
                  <div>
                    <CardTitle className="text-lg">选择已有数据目录</CardTitle>
                    <CardDescription>
                      {dataDirectoryFromEnv
                        ? "环境变量 GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT 生效中，已禁用界面目录切换。"
                        : "选择已包含 keeper.db 的数据目录，或指定自定义的本地磁盘目录。"}
                    </CardDescription>
                  </div>
                </div>
              </CardHeader>
            </Card>

            <p className="text-center text-xs text-muted">
              极早期旧版 JSON 目录（v0.0）用户，请先使用 v0.2.21 版本导入生成 keeper.db，再通过上方入口选择该数据目录。
            </p>
          </div>
        )}

        {step === "data-root-check" && dataRootCheck && (
          <Card>
            <CardHeader>
              <CardTitle>确认数据目录</CardTitle>
              <CardDescription className="break-all font-mono text-xs">{dataRootCheck.path}</CardDescription>
            </CardHeader>
            <CardContent>
              {!dataRootCheck.ok ? (
                <div className="p-4 bg-danger-soft text-danger rounded-md space-y-2">
                  <div className="flex items-center gap-2 font-medium">
                    <AlertCircle className="size-4" />
                    <span>无法使用该目录</span>
                  </div>
                  <p className="text-sm">{dataRootCheck.reason}</p>
                </div>
              ) : (
                <div className="p-4 bg-sunken rounded-md text-sm space-y-2">
                  <div className="flex items-center gap-2">
                    <CheckCircle2 className="size-4 text-ok" />
                    <span>目录检查通过</span>
                  </div>
                  {dataRootCheck.initialized ? (
                    <p className="text-secondary">发现已有的 keeper.db 数据，重启后将继续使用该数据。</p>
                  ) : (
                    <p className="text-secondary">这是一个新目录，重启后将在该目录初始化空库。</p>
                  )}
                  <p className="text-primary font-medium pt-2">确认后需要重启应用以生效。</p>
                </div>
              )}
            </CardContent>
            <CardFooter className="justify-end gap-2 border-t border-subtle pt-4">
              <Button variant="outline" onClick={() => setStep("menu")}>返回</Button>
              {dataRootCheck.ok && (
                <Button onClick={handleConfirmDataRoot} disabled={loading}>
                  {loading && <Loader2 className="size-4 mr-2 animate-spin" />}
                  确认并重启
                </Button>
              )}
            </CardFooter>
          </Card>
        )}

        {step === "restart-required" && (
          <Card>
            <CardHeader>
              <CardTitle>设置已保存</CardTitle>
            </CardHeader>
            <CardContent className="py-6 flex flex-col items-center gap-4 text-center">
              <CheckCircle2 className="size-12 text-ok" />
              <p>数据目录已更改，请完全退出并重新打开应用。</p>
            </CardContent>
          </Card>
        )}
      </div>
    </div>
  );
}
