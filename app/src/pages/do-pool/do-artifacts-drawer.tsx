import { useEffect, useMemo, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { agentCall } from "@/ipc/bridge";
import type {
  DoDropletView,
  DoPoolArtifacts,
  DoPoolClashSyncPreview,
  DoPoolSettings,
} from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import { Check, Confirm, CopyButton, Field, attempt, selectClass } from "./shared";

export function DoArtifactsDrawer({
  settings,
  droplets,
  dataVersion,
  defaultClashPath,
  onClose,
}: {
  settings: DoPoolSettings;
  droplets: DoDropletView[];
  dataVersion: string;
  defaultClashPath: string | null;
  onClose: () => void;
}) {
  const batches = useMemo(() => {
    const set = new Set<string>();
    for (const d of droplets) {
      if (!d.isTempMother && d.batchTag) set.add(d.batchTag);
    }
    return [...set];
  }, [droplets]);

  const [batchTag, setBatchTag] = useState("");
  const [includeHy2, setIncludeHy2] = useState(settings.includeHy2InScript);
  const [namePrefix, setNamePrefix] = useState(settings.scriptNamePrefix);
  const [createGroup, setCreateGroup] = useState(settings.createDedicatedGroup);
  const [groupName, setGroupName] = useState(settings.dedicatedGroupName);

  const [artifacts, setArtifacts] = useState<DoPoolArtifacts | null>(null);
  const [refreshing, setRefreshing] = useState(true);
  const [error, setError] = useState("");
  const [ipFormat, setIpFormat] = useState<"plain" | "clash" | "csv">("plain");
  const [jsonMode, setJsonMode] = useState<"masked" | "delivery" | "full">("masked");
  const [fullJsonText, setFullJsonText] = useState<string | null>(null);
  const [confirmFullJson, setConfirmFullJson] = useState(false);

  const [clashPath, setClashPath] = useState(
    settings.clashScriptPath || defaultClashPath || "",
  );
  const [clashMode, setClashMode] = useState<"full" | "ips_only">("full");
  const [syncPreview, setSyncPreview] = useState<DoPoolClashSyncPreview | null>(null);

  const [bundleWithSecrets, setBundleWithSecrets] = useState(false);
  const [confirmBundleSecrets, setConfirmBundleSecrets] = useState(false);
  const [savedDir, setSavedDir] = useState("");

  const renderInput = useMemo(
    () => ({
      accountIds: [],
      batchTag: batchTag || null,
      includeHy2,
      namePrefix: namePrefix.trim() || null,
      createDedicatedGroup: createGroup,
      dedicatedGroupName: groupName.trim() || null,
    }),
    [batchTag, includeHy2, namePrefix, createGroup, groupName],
  );

  useEffect(() => {
    let alive = true;
    // [B15] 筛选条件或后台实例/账号/预设变更时立即失效旧结果与已解锁完整 JSON，防止复制陈旧 IP/配置
    setArtifacts(null);
    setFullJsonText(null);
    setSyncPreview(null);
    setJsonMode((prev) => (prev === "full" ? "masked" : prev));
    setRefreshing(true);
    setError("");
    const timer = setTimeout(() => {
      void agentCall("doPool.renderArtifacts", { input: renderInput })
        .then((res) => {
          if (alive) {
            setArtifacts(res);
            setRefreshing(false);
          }
        })
        .catch((e) => {
          if (alive) {
            setArtifacts(null);
            setRefreshing(false);
            setError(e instanceof Error ? e.message : "生成交付配置失败");
          }
        });
    }, 180);
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [renderInput, dataVersion]);

  const ipContent =
    ipFormat === "plain"
      ? artifacts?.ipsPlain ?? ""
      : ipFormat === "clash"
        ? artifacts?.ipsClashArray ?? ""
        : artifacts?.nodesCsv ?? "";

  const jsonContent =
    jsonMode === "masked"
      ? artifacts?.maskedAccountsJson ?? ""
      : jsonMode === "delivery"
        ? artifacts?.deliveryJson ?? ""
        : fullJsonText ?? "";

  const doExportBundle = async (withSecrets: boolean) => {
    const dir = await open({ directory: true });
    if (!dir || Array.isArray(dir)) return;
    const outPath = await agentCall("doPool.exportBundle", {
      input: {
        render: renderInput,
        folder: dir,
        includeFullAccountsJson: withSecrets,
        confirmed: withSecrets,
      },
    });
    setSavedDir(outPath);
    notify.success("已导出完整交付包", outPath);
  };

  return (
    <Sheet open onOpenChange={(o) => !o && onClose()}>
      <SheetContent className="max-w-2xl gap-4 p-5">
        <SheetHeader>
          <SheetTitle>DO 节点池 · 部署交付中心</SheetTitle>
          <SheetDescription>
            一键交付 IP 列表、JSON 格式账号列表与完整 Clash 扩展覆写脚本（共 {artifacts?.ipCount ?? 0} 个去重公网 IP）。
          </SheetDescription>
        </SheetHeader>

        <div className="grid grid-cols-2 gap-2.5 rounded-control border border-subtle bg-sunken/50 p-3">
          <Field label="筛选批次">
            <select
              className={selectClass}
              value={batchTag}
              onChange={(e) => setBatchTag(e.target.value)}
            >
              <option value="">全部运行中实例</option>
              {batches.map((b) => (
                <option key={b} value={b}>
                  批次 {b}
                </option>
              ))}
            </select>
          </Field>
          <Field label="节点命名前缀">
            <Input
              value={namePrefix}
              onChange={(e) => setNamePrefix(e.target.value)}
            />
          </Field>
          <Check
            label="脚本与链接包含 Hysteria2（双协议）"
            checked={includeHy2}
            set={setIncludeHy2}
          />
          <Check
            label="在脚本中额外创建独立策略组"
            checked={createGroup}
            set={setCreateGroup}
          />
          {createGroup && (
            <div className="col-span-2">
              <Field label="独立策略组名称">
                <Input
                  value={groupName}
                  onChange={(e) => setGroupName(e.target.value)}
                />
              </Field>
            </div>
          )}
        </div>

        {error && (
          <p role="alert" className="text-xs text-danger">
            {error}
          </p>
        )}

        <Tabs defaultValue="script" className="flex min-h-0 flex-1 flex-col gap-2">
          <TabsList className="shrink-0 self-start">
            <TabsTrigger value="script">完整扩展覆写脚本</TabsTrigger>
            <TabsTrigger value="ips">IP 列表 ({artifacts?.ipCount ?? 0})</TabsTrigger>
            <TabsTrigger value="json">JSON 账号列表</TabsTrigger>
            <TabsTrigger value="sr">小火箭链接</TabsTrigger>
          </TabsList>

          <div className="scroll-slim min-h-0 flex-1 overflow-y-auto pr-1">
            <TabsContent value="script" className="space-y-3">
              <div className="flex items-center justify-between gap-2 text-xs text-secondary">
                <span>Script.js（完整自包含，不含服务端私钥）</span>
                <CopyButton text={artifacts?.clashScript ?? ""} label="复制完整脚本" />
              </div>
              <pre className="scroll-slim max-h-64 overflow-auto rounded-control bg-sunken p-3 font-mono text-xs">
                {artifacts?.clashScript || (refreshing ? "正在生成最新交付脚本…" : "(当前无法生成脚本)")}
              </pre>

              <div className="space-y-2.5 rounded-control border border-subtle bg-sunken/50 p-3">
                <div className="text-xs font-medium text-primary">
                  同步写入本机 Clash Verge Rev Script.js
                </div>
                <Field label="目标 Script.js 路径">
                  <div className="flex gap-2">
                    <Input
                      className="font-mono text-xs"
                      value={clashPath}
                      placeholder={defaultClashPath ?? "选择或输入 Script.js 路径"}
                      onChange={(e) => setClashPath(e.target.value)}
                    />
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={() =>
                        attempt(async () => {
                          const picked = await open({
                            multiple: false,
                            filters: [{ name: "JavaScript", extensions: ["js"] }],
                          });
                          if (typeof picked === "string") setClashPath(picked);
                        })
                      }
                    >
                      选择文件
                    </Button>
                  </div>
                </Field>
                <div className="grid grid-cols-2 gap-2">
                  <Button
                    size="sm"
                    variant={clashMode === "full" ? "secondary" : "outline"}
                    onClick={() => setClashMode("full")}
                  >
                    覆盖完整扩展覆写脚本
                  </Button>
                  <Button
                    size="sm"
                    variant={clashMode === "ips_only" ? "secondary" : "outline"}
                    onClick={() => setClashMode("ips_only")}
                  >
                    仅替换原脚本 IP 数组
                  </Button>
                </div>
                <div className="flex items-center justify-between gap-2">
                  <span className="text-[11px] text-muted">
                    写入前自动备份为 .js.bak，若本机含 node 自动语法检查并在异常时回滚。
                  </span>
                  <Button
                    size="sm"
                    disabled={!artifacts || artifacts.ipCount === 0}
                    onClick={() =>
                      attempt(async () => {
                        const preview = await agentCall("doPool.clashSyncPreview", {
                          input: {
                            render: renderInput,
                            mode: clashMode,
                            scriptPath: clashPath.trim() || null,
                          },
                        });
                        setSyncPreview(preview);
                      })
                    }
                  >
                    预览并同步 Clash
                  </Button>
                </div>
              </div>
            </TabsContent>

            <TabsContent value="ips" className="space-y-3">
              <div className="flex items-center justify-between gap-2">
                <div className="flex gap-1">
                  {(
                    [
                      ["plain", "纯文本 IP"],
                      ["clash", "Clash JS 数组"],
                      ["csv", "明细 CSV"],
                    ] as const
                  ).map(([k, label]) => (
                    <Button
                      key={k}
                      size="sm"
                      variant={ipFormat === k ? "secondary" : "ghost"}
                      onClick={() => setIpFormat(k)}
                    >
                      {label}
                    </Button>
                  ))}
                </div>
                <CopyButton text={ipContent} label="复制列表" />
              </div>
              <pre className="scroll-slim max-h-80 overflow-auto rounded-control bg-sunken p-3 font-mono text-xs">
                {ipContent || (refreshing ? "正在刷新公网 IP 列表…" : "(当前没有可导出的公网 IP)")}
              </pre>
            </TabsContent>

            <TabsContent value="json" className="space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex gap-1">
                  <Button
                    size="sm"
                    variant={jsonMode === "masked" ? "secondary" : "ghost"}
                    onClick={() => setJsonMode("masked")}
                  >
                    脱敏清单（默认）
                  </Button>
                  <Button
                    size="sm"
                    variant={jsonMode === "delivery" ? "secondary" : "ghost"}
                    onClick={() => setJsonMode("delivery")}
                  >
                    节点交付 JSON
                  </Button>
                  <Button
                    size="sm"
                    variant={jsonMode === "full" ? "danger" : "outline"}
                    disabled={refreshing || !artifacts}
                    onClick={() => {
                      if (fullJsonText) {
                        setJsonMode("full");
                      } else {
                        setConfirmFullJson(true);
                      }
                    }}
                  >
                    完整迁移 JSON（含 Token）
                  </Button>
                </div>
                <CopyButton text={jsonContent} label="复制 JSON" />
              </div>
              {jsonMode === "full" && (
                <p className="rounded-control bg-danger-soft px-3 py-2 text-xs text-danger">
                  当前内容包含明文 DigitalOcean API Token 与 Preset 服务端私钥，兼容 do-accounts.json，请妥善保管并及时清空剪贴板。
                </p>
              )}
              <pre className="scroll-slim max-h-80 overflow-auto rounded-control bg-sunken p-3 font-mono text-xs">
                {jsonContent || (refreshing ? "正在刷新 JSON 清单…" : "(当前无可用 JSON)")}
              </pre>
            </TabsContent>

            <TabsContent value="sr" className="space-y-3">
              <div className="flex items-center justify-between gap-2 text-xs text-secondary">
                <span>shadowrocket-links.txt（VLESS{includeHy2 ? " + Hy2" : ""}）</span>
                <CopyButton text={artifacts?.shadowrocketLinks ?? ""} label="复制全部链接" />
              </div>
              <pre className="scroll-slim max-h-80 overflow-auto rounded-control bg-sunken p-3 font-mono text-xs break-all whitespace-pre-wrap">
                {artifacts?.shadowrocketLinks || (refreshing ? "正在刷新链接…" : "(暂无可生成链接)")}
              </pre>
            </TabsContent>
          </div>
        </Tabs>

        <div className="space-y-2 border-t border-subtle pt-3">
          <Check
            label="导出交付包时附带含明文 Token 与私钥的 do-accounts.json（跨机迁移备份用）"
            checked={bundleWithSecrets}
            set={setBundleWithSecrets}
          />
          <div className="flex flex-wrap items-center gap-2">
            <Button
              disabled={!artifacts}
              onClick={() => {
                if (bundleWithSecrets) {
                  setConfirmBundleSecrets(true);
                } else {
                  attempt(() => doExportBundle(false));
                }
              }}
            >
              导出完整交付包目录
            </Button>
            {savedDir && (
              <Button
                variant="outline"
                onClick={() => attempt(() => revealItemInDir(savedDir + "/Script.js"))}
              >
                打开导出目录
              </Button>
            )}
          </div>
        </div>

        {syncPreview && (
          <Confirm
            title="确认同步写入 Clash Script.js？"
            label="备份并写入"
            onCancel={() => setSyncPreview(null)}
            onConfirm={async () => {
              await agentCall("doPool.clashSyncApply", {
                input: {
                  render: renderInput,
                  mode: clashMode,
                  scriptPath: clashPath.trim() || null,
                },
                preview: syncPreview,
              });
              setSyncPreview(null);
              notify.success(
                `已写入 ${syncPreview.ipCount} 个 IP 到 Script.js，前往 Clash 刷新订阅生效`,
              );
            }}
          >
            <p className="break-all font-mono text-xs">{syncPreview.path}</p>
            <p className="tabular">
              写入模式：{syncPreview.mode === "full" ? "覆盖完整扩展覆写脚本" : `仅替换数组 ${syncPreview.matchedArrayName ?? ""}`} · 节点 IP 数：{syncPreview.ipCount}
            </p>
            <p>
              {syncPreview.exists
                ? "原文件将自动备份为 Script.js.bak；如检测到语法异常会自动回滚。"
                : "目标文件尚不存在，将直接创建新文件。"}
            </p>
          </Confirm>
        )}

        {confirmFullJson && (
          <Confirm
            title="确认显示含明文 Token 与私钥的完整 JSON？"
            label="我了解风险，显示"
            danger
            onCancel={() => setConfirmFullJson(false)}
            onConfirm={async () => {
              const text = await agentCall("doPool.exportJson", {
                input: {
                  mode: "full_migration",
                  confirmed: true,
                  accountIds: [],
                  batchTag: batchTag || null,
                },
              });
              setFullJsonText(text);
              setJsonMode("full");
              setConfirmFullJson(false);
            }}
          >
            <p>
              该 JSON 含所有 DO 账号明文 API Token 及预设服务端私钥，可直接用于 do-pool.ps1 或跨机迁移。请仅在你可信的环境中查看与保存。
            </p>
          </Confirm>
        )}

        {confirmBundleSecrets && (
          <Confirm
            title="确认导出包含明文密钥的交付包？"
            label="确认导出"
            danger
            onCancel={() => setConfirmBundleSecrets(false)}
            onConfirm={async () => {
              setConfirmBundleSecrets(false);
              await doExportBundle(true);
            }}
          >
            <p>
              交付目录内将包含明文 do-accounts.json（权限已收紧为仅当前用户可读）。如仅需交付给外部客户端，建议取消勾选该项。
            </p>
          </Confirm>
        )}
      </SheetContent>
    </Sheet>
  );
}
