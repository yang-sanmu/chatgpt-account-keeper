import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  CheckCircle2,
  FolderOpen,
  HardDrive,
  Loader2,
  RefreshCw,
  ShieldAlert,
  XCircle,
} from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Badge } from "@/components/ui/badge";
import { Progress } from "@/components/ui/progress";
import { SearchableSelect } from "@/components/ui/searchable-select";
import { proxyNodeOptions } from "@/lib/proxy-node-labels";
import { formatBytes } from "@/lib/format";
import { notify } from "@/lib/notify";
import type {
  ChromeProfileCandidate,
  ChromeProfileImportItem,
  ChromeProfileScanResult,
  ProxyStateResult,
  TemporaryWindowGroup,
  TemporaryWindowHomepagePreset,
} from "@/ipc/types";
import { TEMP_WINDOW_GROUP_UNGROUPED, useKeeperStore } from "@/store/keeperStore";
import { HomepagePresetPicker, isValidOptionalHomepage } from "./homepage-preset-picker";
import { buildGroupSelectOptions } from "./window-groups";

interface ChromeImportRowDraft {
  directory: string;
  selected: boolean;
  name: string;
  proxyId: string;
  note: string;
}

const MAX_IMPORT_ITEMS = 50;

interface ChromeImportSummary {
  userDataDir: string;
  hasAppBoundEncryption?: boolean;
  total: number;
  succeededCount: number;
  failedCount: number;
  imported: {
    directory: string;
    windowId: string;
    name: string;
    proxyExtensions: { id: string; name: string }[];
    hasSync: boolean;
    syncState?: "enabled" | "disabled" | "unknown";
  }[];
  failed: {
    directory: string;
    name: string;
    error: string;
  }[];
}

interface ChromeImportDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  proxies: ProxyStateResult;
  groups?: readonly TemporaryWindowGroup[];
  defaultGroupId?: string | null;
  homepagePresets: readonly TemporaryWindowHomepagePreset[];
  onAddHomepagePreset: (input: { label?: string; url: string }) => Promise<void>;
  onRemoveHomepagePreset: (id: string) => Promise<void>;
  disabled: boolean;
  onImported: () => Promise<void>;
}

function defaultWindowName(profile: ChromeProfileCandidate): string {
  const base = profile.displayName.trim() || profile.directory;
  return base.slice(0, 100);
}

function parseImportSummary(raw: unknown): ChromeImportSummary | null {
  if (!raw || typeof raw !== "object") return null;
  const candidate = raw as Partial<ChromeImportSummary>;
  if (!Array.isArray(candidate.imported) || !Array.isArray(candidate.failed)) return null;
  return candidate as ChromeImportSummary;
}

export function ChromeImportDialog({
  open,
  onOpenChange,
  proxies,
  groups = [],
  defaultGroupId = null,
  homepagePresets,
  onAddHomepagePreset,
  onRemoveHomepagePreset,
  disabled,
  onImported,
}: ChromeImportDialogProps) {
  const runOperation = useKeeperStore((state) => state.runOperation);
  const activeImportOp = useKeeperStore((state) =>
    open
      ? (state.operations.find(
          (op) =>
            op.kind === "temporary-window-importChromeProfiles" &&
            (op.state === "queued" || op.state === "running")
        ) ?? null)
      : null
  );

  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState<string | null>(null);
  const [scan, setScan] = useState<ChromeProfileScanResult | null>(null);
  const [customDir, setCustomDir] = useState<string | null>(null);

  const [defaultProxyId, setDefaultProxyId] = useState("");
  const [targetGroupId, setTargetGroupId] = useState<string | null>(defaultGroupId);
  const [defaultHomepage, setDefaultHomepage] = useState("");
  const [skipCache, setSkipCache] = useState(true);
  const [clearSessions, setClearSessions] = useState(true);
  const [autoLinkGoogle, setAutoLinkGoogle] = useState(true);
  const [rows, setRows] = useState<ChromeImportRowDraft[]>([]);

  const [importing, setImporting] = useState(false);
  const [summary, setSummary] = useState<ChromeImportSummary | null>(null);
  const scanSeqRef = useRef(0);

  const usableNodes = useMemo(
    () => proxies.nodes.filter((node) => node.enabled && !node.missing),
    [proxies.nodes]
  );

  const runScan = useCallback(
    async (userDataDir: string | null, preserveDrafts: boolean) => {
      const seq = ++scanSeqRef.current;
      setScanning(true);
      setScanError(null);
      try {
        const op = await runOperation(
          "temporaryWindows.scanChromeProfiles",
          userDataDir ? { userDataDir } : {}
        );
        if (seq !== scanSeqRef.current) return;
        const result = op.result as ChromeProfileScanResult | null;
        if (!result || typeof result !== "object") {
          throw new Error("扫描 Chrome Profile 未返回有效结果");
        }
        setScan(result);
        setRows((previous) => {
          const prevByDir = preserveDrafts
            ? new Map(previous.map((item) => [item.directory, item]))
            : new Map<string, ChromeImportRowDraft>();
          let autoSelectedCount = 0;
          return result.profiles.map((profile) => {
            const existing = prevByDir.get(profile.directory);
            if (existing) return existing;
            const shouldSelect =
              profile.alreadyImportedCount === 0 && autoSelectedCount < MAX_IMPORT_ITEMS;
            if (shouldSelect) autoSelectedCount += 1;
            return {
              directory: profile.directory,
              selected: shouldSelect,
              name: defaultWindowName(profile),
              proxyId: "",
              note: `迁自 Chrome（${profile.directory}）`,
            };
          });
        });
      } catch (error) {
        if (seq !== scanSeqRef.current) return;
        const message =
          error && typeof error === "object" && "message" in error
            ? String((error as { message: unknown }).message)
            : "扫描 Chrome Profile 失败";
        setScanError(message);
        notify.error("扫描 Chrome Profile 失败", error);
      } finally {
        if (seq === scanSeqRef.current) setScanning(false);
      }
    },
    [runOperation]
  );

  const groupOptions = useMemo(() => buildGroupSelectOptions(groups), [groups]);
  const defaultGroupIdRef = useRef(defaultGroupId);
  defaultGroupIdRef.current = defaultGroupId;
  const groupsRef = useRef(groups);
  groupsRef.current = groups;

  // 仅在弹窗打开瞬间同步默认目标分组，避免切换 Chrome 目录重扫时冲掉用户已选分组
  useEffect(() => {
    if (!open) return;
    const defId = defaultGroupIdRef.current;
    setTargetGroupId(
      defId && groupsRef.current.some((g) => g.id === defId) ? defId : null
    );
  }, [open]);

  const resolvedTargetGroupId =
    targetGroupId && groups.some((g) => g.id === targetGroupId) ? targetGroupId : null;

  useEffect(() => {
    if (!open) {
      scanSeqRef.current += 1;
      setDefaultHomepage("");
      return;
    }
    setSummary(null);
    setImporting(false);
    void runScan(customDir, false);
  }, [open, customDir, runScan]);

  const handlePickDirectory = async () => {
    try {
      const picked = await openFileDialog({
        directory: true,
        multiple: false,
        title: "选择 Google Chrome User Data 目录",
        defaultPath: scan?.userDataDir ?? undefined,
      });
      if (typeof picked === "string" && picked.trim()) {
        const nextDir = picked.trim();
        if (nextDir === customDir) {
          void runScan(nextDir, true);
        } else {
          setRows([]);
          setCustomDir(nextDir);
        }
      }
    } catch (error) {
      notify.error("选择目录失败", error);
    }
  };

  const applyDefaultProxyToRows = (proxyId: string, overwriteAll: boolean) => {
    setDefaultProxyId(proxyId);
    if (!proxyId) return;
    setRows((current) =>
      current.map((row) =>
        row.selected && (overwriteAll || !row.proxyId) ? { ...row, proxyId } : row
      )
    );
  };

  const profileByDir = useMemo(
    () => new Map((scan?.profiles ?? []).map((item) => [item.directory, item])),
    [scan]
  );

  const selectedRows = useMemo(() => rows.filter((row) => row.selected), [rows]);

  const estimatedBytes = useMemo(
    () =>
      selectedRows.reduce((sum, row) => {
        const profile = profileByDir.get(row.directory);
        if (!profile) return sum;
        return sum + (skipCache ? profile.withoutCacheBytes : profile.totalBytes);
      }, 0),
    [selectedRows, profileByDir, skipCache]
  );

  const savedCacheBytes = useMemo(
    () =>
      skipCache
        ? selectedRows.reduce((sum, row) => sum + (profileByDir.get(row.directory)?.cacheBytes ?? 0), 0)
        : 0,
    [selectedRows, profileByDir, skipCache]
  );

  const insufficientSpace =
    scan?.availableBytes !== null &&
    scan?.availableBytes !== undefined &&
    estimatedBytes > 0 &&
    scan.availableBytes < estimatedBytes + Math.max(1024 ** 3, Math.ceil(estimatedBytes * 0.1));

  const homepageValid = isValidOptionalHomepage(defaultHomepage);

  const missingProxyRows = selectedRows.filter(
    (row) => !usableNodes.some((node) => node.id === row.proxyId)
  );
  const emptyNameRows = selectedRows.filter((row) => !row.name.trim());

  const overItemLimit = selectedRows.length > MAX_IMPORT_ITEMS;

  const canStartImport =
    !disabled &&
    !scanning &&
    !importing &&
    Boolean(scan?.exists) &&
    !scan?.chromeRunning &&
    selectedRows.length > 0 &&
    !overItemLimit &&
    missingProxyRows.length === 0 &&
    emptyNameRows.length === 0 &&
    homepageValid &&
    !insufficientSpace;

  const handleStartImport = async () => {
    if (!canStartImport || !scan?.userDataDir) return;
    const homepage = defaultHomepage.trim();
    const items: ChromeProfileImportItem[] = selectedRows.map((row) => {
      const profile = profileByDir.get(row.directory);
      const linkedAccounts: ChromeProfileImportItem["linkedAccounts"] =
        autoLinkGoogle && profile?.email
          ? [{ site: "Google", accounts: [profile.email] as [string, ...string[]] }]
          : [];
      return {
        directory: row.directory,
        name: row.name.trim(),
        ...(resolvedTargetGroupId ? { groupId: resolvedTargetGroupId } : {}),
        note: row.note,
        homepage,
        proxyId: row.proxyId,
        timezoneMode: "auto",
        localeMode: "auto",
        linkedAccounts,
      };
    });
    if (items.length === 0) return;
    const nonEmptyItems = items as [ChromeProfileImportItem, ...ChromeProfileImportItem[]];

    setImporting(true);
    try {
      const op = await runOperation("temporaryWindows.importChromeProfiles", {
        userDataDir: scan.userDataDir,
        skipCache,
        clearSessions,
        items: nonEmptyItems,
      });
      const parsed = parseImportSummary(op.result);
      setSummary(parsed);
      await onImported();
      if (parsed && parsed.failedCount > 0) {
        notify.info(`导入完成：成功 ${parsed.succeededCount} 个，失败 ${parsed.failedCount} 个`);
      } else {
        notify.success(`成功导入 ${parsed?.succeededCount ?? items.length} 个 Chrome Profile`);
      }
    } catch (error) {
      notify.error("导入 Chrome Profile 失败", error);
    } finally {
      setImporting(false);
    }
  };

  const handleSelectAll = (checked: boolean) => {
    setRows((current) =>
      current.map((row, index) => {
        const nextSelected = checked && index < MAX_IMPORT_ITEMS;
        return {
          ...row,
          selected: nextSelected,
          proxyId: nextSelected && !row.proxyId && defaultProxyId ? defaultProxyId : row.proxyId,
        };
      })
    );
  };

  const progressPercent =
    activeImportOp?.progress !== null && activeImportOp?.progress !== undefined
      ? Math.round(Math.max(0, Math.min(1, activeImportOp.progress)) * 100)
      : 5;

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && importing) return;
        onOpenChange(next);
      }}
    >
      <DialogContent className="max-w-3xl max-h-[90vh] flex flex-col overflow-hidden">
        <DialogHeader>
          <DialogTitle>从 Google Chrome 导入 Profile</DialogTitle>
          <DialogDescription>
            只读复制本机 Chrome 的独立 Profile 到临时窗口，迁移书签、历史记录、扩展、偏好设置与本地存储，原 Chrome 数据不受影响。
          </DialogDescription>
        </DialogHeader>

        {importing ? (
          <div className="space-y-4 py-6">
            <div className="flex items-center gap-2.5 text-sm font-medium text-primary">
              <Loader2 className="size-4 animate-spin text-accent" />
              <span>{activeImportOp?.message || "正在复制 Chrome Profile 到临时窗口…"}</span>
            </div>
            <Progress value={progressPercent} />
            <div className="flex items-center justify-between text-xs text-muted tabular">
              <span>只读复制到暂存区并生成独立隔离配置</span>
              <span>{progressPercent}%</span>
            </div>
          </div>
        ) : summary ? (
          <div className="space-y-4 overflow-y-auto scroll-slim py-2">
            <div className="rounded-control border border-ok/40 bg-ok-soft/40 p-3.5 text-xs">
              <div className="flex items-center gap-2 font-medium text-primary">
                <CheckCircle2 className="size-4 text-ok" />
                <span>
                  已完成导入：成功 {summary.succeededCount} / {summary.total} 个
                  {summary.failedCount > 0 ? `，失败 ${summary.failedCount} 个` : ""}
                </span>
              </div>
              <p className="mt-1.5 text-muted">
                原 Chrome Profile 未被修改。建议先逐个点击「打开」检查书签、扩展与出口 IP；确认稳定后再停用旧 Chrome 中的对应 Profile。
              </p>
              {summary.hasAppBoundEncryption && (
                <p className="mt-1.5 text-warn">
                  提示：源 Chrome 启用了 Windows App-Bound 加密，在独立目录中 Chrome 不会解密受其保护的 Cookie 与密码，相关网站需在迁移后的窗口内重新登录。
                </p>
              )}
            </div>

            {summary.imported.length > 0 && (
              <div className="space-y-2">
                <p className="text-xs font-medium text-primary">已创建的临时窗口</p>
                <div className="space-y-1.5">
                  {summary.imported.map((item) => {
                    const syncState = item.syncState ?? (item.hasSync ? "enabled" : "disabled");
                    return (
                      <div
                        key={item.windowId}
                        className="rounded-control border border-subtle bg-sunken/50 px-3 py-2 text-xs space-y-1"
                      >
                        <div className="flex items-center justify-between gap-2">
                          <span className="font-medium text-primary">{item.name}</span>
                          <Badge variant="neutral" className="font-mono text-2xs">
                            {item.directory}
                          </Badge>
                        </div>
                        {item.proxyExtensions.length > 0 && (
                          <p className="text-2xs text-warn">
                            注意：检测到代理扩展（{item.proxyExtensions.map((ext) => ext.name).join("、")}）。首次打开该窗口将仅进入{" "}
                            <span className="font-mono">chrome://extensions</span>（不访问外部主页），请先停用或卸载代理扩展后再访问业务网址。
                          </p>
                        )}
                        {syncState === "enabled" && (
                          <p className="text-2xs text-warn">
                            注意：该 Profile 开启了 Chrome 同步。建议打开后先到{" "}
                            <span className="font-mono">chrome://settings/syncSetup</span> 关闭同步再修改插件，避免同步影响原 Chrome。
                          </p>
                        )}
                        {syncState === "unknown" && (
                          <p className="text-2xs text-muted">
                            提示：该 Profile 同步状态未知（已登录 Google 账号），卸载或调整扩展前建议先在{" "}
                            <span className="font-mono">chrome://settings/syncSetup</span> 核对同步设置。
                          </p>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>
            )}

            {summary.failed.length > 0 && (
              <div className="space-y-2">
                <p className="text-xs font-medium text-danger">失败明细</p>
                <div className="space-y-1.5">
                  {summary.failed.map((item) => (
                    <div
                      key={`${item.directory}-${item.name}`}
                      className="flex items-start gap-2 rounded-control border border-danger/40 bg-danger-soft/40 px-3 py-2 text-xs text-danger"
                    >
                      <XCircle className="mt-0.5 size-3.5 shrink-0" />
                      <div>
                        <span className="font-medium">
                          {item.name}（{item.directory}）
                        </span>
                        ：{item.error}
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            )}
          </div>
        ) : (
          <div className="flex-1 space-y-3.5 overflow-y-auto scroll-slim pr-1">
            {/* Chrome 目录定位栏 */}
            <div className="flex flex-wrap items-center gap-2 rounded-control border border-subtle bg-sunken/50 px-3 py-2 text-xs">
              <span className="shrink-0 text-muted">Chrome 目录</span>
              <span
                className="min-w-0 flex-1 truncate font-mono text-2xs text-primary"
                title={scan?.userDataDir ?? ""}
              >
                {scan?.userDataDir || "正在定位默认目录…"}
              </span>
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={scanning}
                onClick={() => void handlePickDirectory()}
                className="h-7 px-2 text-xs gap-1"
              >
                <FolderOpen className="size-3.5" />
                选择目录
              </Button>
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={scanning}
                onClick={() => void runScan(customDir, true)}
                className="h-7 px-2 text-xs gap-1"
              >
                <RefreshCw className={scanning ? "size-3.5 animate-spin" : "size-3.5"} />
                重新扫描
              </Button>
            </div>

            {scanError && (
              <div role="alert" className="rounded-control border border-danger bg-danger-soft px-3 py-2 text-xs text-danger">
                {scanError}
              </div>
            )}

            {scan?.chromeRunning && (
              <div
                role="alert"
                className="flex items-start gap-2 rounded-control border border-danger bg-danger-soft px-3 py-2.5 text-xs text-danger"
              >
                <ShieldAlert className="mt-0.5 size-4 shrink-0" />
                <div className="space-y-0.5">
                  <p className="font-medium">检测到 Google Chrome 正在运行</p>
                  <p>{scan.lockReason || "请完全关闭所有 Chrome 窗口及系统托盘后台进程后，点击「重新扫描」。"}</p>
                </div>
              </div>
            )}

            {scan && !scan.exists && (
              <div className="rounded-control border border-warn/50 bg-warn-soft/40 px-3 py-2.5 text-xs text-warn">
                未找到 Chrome 用户数据目录。如果 Chrome 数据存放在其他位置，请点击上方「选择目录」手动选择 <span className="font-mono">User Data</span> 文件夹。
              </div>
            )}

            {scan?.exists && scan.hasAppBoundEncryption && (
              <div className="flex items-start gap-2 rounded-control border border-warn/60 bg-warn-soft/50 px-3 py-2 text-xs text-warn">
                <AlertTriangle className="mt-0.5 size-4 shrink-0" />
                <div className="space-y-0.5">
                  <p className="font-medium">检测到 Windows App-Bound 加密，网站登录态与受保护密码需重新登录</p>
                  <p>
                    Chrome 在独立数据目录（<span className="font-mono">--user-data-dir</span>）下会拒绝解密{" "}
                    <span className="font-mono">app_bound_encrypted_key</span> 保护的数据。书签、历史、扩展、本地存储与偏好设置可正常迁移，
                    {scan.hasDpapiKey ? "传统 DPAPI 加密项可保留，但" : ""}受 App-Bound 保护的 Cookie 与密码需在新窗口内重新登录。
                  </p>
                </div>
              </div>
            )}

            {scan?.exists && !scan.hasOsCrypt && (
              <div className="flex items-start gap-2 rounded-control border border-warn/50 bg-warn-soft/40 px-3 py-2 text-xs text-warn">
                <AlertTriangle className="mt-0.5 size-4 shrink-0" />
                <span>
                  未在该目录的 <span className="font-mono">Local State</span> 中检测到加密密钥，书签与历史记录可正常迁移，但加密的 Cookie 与已保存密码需要重新登录。
                </span>
              </div>
            )}

            {scanning && !scan ? (
              <div className="flex items-center justify-center gap-2 py-10 text-xs text-muted">
                <Loader2 className="size-4 animate-spin" />
                正在扫描本机 Chrome Profile…
              </div>
            ) : scan?.exists && rows.length === 0 ? (
              <div className="rounded-control border border-subtle bg-sunken/40 px-4 py-8 text-center text-xs text-muted">
                该目录下未发现可导入的 Chrome Profile。
              </div>
            ) : (
              rows.length > 0 && (
                <>
                  {/* 批量默认配置 */}
                  <div className="space-y-2.5 rounded-control border border-subtle bg-sunken/40 p-3">
                    <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                      <div className="space-y-1">
                        <Label htmlFor="chrome-import-default-proxy" className="text-xs">
                          默认出口节点（批量填充）
                        </Label>
                        <div className="flex items-center gap-1.5">
                          <SearchableSelect
                            id="chrome-import-default-proxy"
                            label="批量选择默认出口节点"
                            value={defaultProxyId}
                            onValueChange={(value) => applyDefaultProxyToRows(value, false)}
                            options={proxyNodeOptions(proxies, defaultProxyId)}
                            className="h-8 flex-1 justify-between text-xs"
                          />
                          <Button
                            type="button"
                            size="sm"
                            variant="outline"
                            disabled={!defaultProxyId || selectedRows.length === 0}
                            onClick={() => applyDefaultProxyToRows(defaultProxyId, true)}
                            className="h-8 shrink-0 px-2 text-2xs"
                          >
                            覆盖已选
                          </Button>
                        </div>
                      </div>

                      <HomepagePresetPicker
                        id="chrome-import-homepage"
                        label="默认主页"
                        compact
                        disabled={disabled}
                        value={defaultHomepage}
                        onChange={setDefaultHomepage}
                        customPresets={homepagePresets}
                        onAddPreset={onAddHomepagePreset}
                        onRemovePreset={onRemoveHomepagePreset}
                      />
                    </div>

                    {groups.length > 0 && (
                      <div className="space-y-1">
                        <Label htmlFor="chrome-import-group" className="text-xs">
                          导入到分组
                        </Label>
                        <SearchableSelect
                          id="chrome-import-group"
                          label="选择导入目标分组"
                          value={resolvedTargetGroupId ?? TEMP_WINDOW_GROUP_UNGROUPED}
                          onValueChange={(value) =>
                            setTargetGroupId(
                              value === TEMP_WINDOW_GROUP_UNGROUPED ? null : value
                            )
                          }
                          options={groupOptions}
                          className="h-8 w-full sm:w-64 justify-between text-xs"
                        />
                      </div>
                    )}

                    <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 pt-0.5 text-xs">
                      <label className="inline-flex cursor-pointer items-center gap-1.5">
                        <Checkbox
                          checked={skipCache}
                          onCheckedChange={(checked) => setSkipCache(checked === true)}
                        />
                        <span>跳过常规缓存（保留 Service Worker，省空间）</span>
                      </label>
                      <label className="inline-flex cursor-pointer items-center gap-1.5">
                        <Checkbox
                          checked={clearSessions}
                          onCheckedChange={(checked) => setClearSessions(checked === true)}
                        />
                        <span>清理旧标签页会话</span>
                      </label>
                      <label className="inline-flex cursor-pointer items-center gap-1.5">
                        <Checkbox
                          checked={autoLinkGoogle}
                          onCheckedChange={(checked) => setAutoLinkGoogle(checked === true)}
                        />
                        <span>自动关联 Google 账号</span>
                      </label>
                    </div>
                  </div>

                  {/* 选择统计与磁盘预检 */}
                  <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                    <div className="flex items-center gap-2">
                      <Checkbox
                        id="chrome-import-select-all"
                        checked={
                          rows.length > 0 &&
                          selectedRows.length >= Math.min(rows.length, MAX_IMPORT_ITEMS)
                        }
                        onCheckedChange={(checked) => handleSelectAll(checked === true)}
                      />
                      <Label htmlFor="chrome-import-select-all" className="cursor-pointer text-xs font-medium">
                        全选（已选 {selectedRows.length} / {rows.length} 个 Profile
                        {rows.length > MAX_IMPORT_ITEMS ? `，单次上限 ${MAX_IMPORT_ITEMS}` : ""}）
                      </Label>
                    </div>
                    <div className="flex items-center gap-2 text-2xs text-muted tabular">
                      <HardDrive className="size-3.5" />
                      <span>预计复制 {formatBytes(estimatedBytes)}</span>
                      {savedCacheBytes > 0 && (
                        <span className="text-ok">（已跳过缓存 {formatBytes(savedCacheBytes)}）</span>
                      )}
                      {scan?.availableBytes !== null && scan?.availableBytes !== undefined && (
                        <span>· 目标盘可用 {formatBytes(scan.availableBytes)}</span>
                      )}
                    </div>
                  </div>

                  {overItemLimit && (
                    <div role="alert" className="rounded-control border border-danger bg-danger-soft px-3 py-2 text-xs text-danger">
                      单次最多导入 {MAX_IMPORT_ITEMS} 个 Profile，当前已选 {selectedRows.length} 个，请分批导入。
                    </div>
                  )}

                  {insufficientSpace && (
                    <div role="alert" className="rounded-control border border-danger bg-danger-soft px-3 py-2 text-xs text-danger">
                      目标磁盘可用空间不足，请取消部分 Profile 或清理磁盘空间后重试。
                    </div>
                  )}

                  {usableNodes.length === 0 && (
                    <div className="rounded-control border border-warn/50 bg-warn-soft/40 px-3 py-2 text-xs text-warn">
                      暂无可用出口节点，请先在「分组与代理」页面导入并启用节点。
                    </div>
                  )}

                  {/* Profile 列表 */}
                  <div className="space-y-2">
                    {rows.map((row) => {
                      const profile = profileByDir.get(row.directory);
                      if (!profile) return null;
                      const sizeBytes = skipCache ? profile.withoutCacheBytes : profile.totalBytes;
                      const nodeMissing =
                        row.selected && !usableNodes.some((node) => node.id === row.proxyId);
                      return (
                        <div
                          key={row.directory}
                          className={
                            row.selected
                              ? "space-y-2 rounded-control border border-accent/40 bg-panel p-2.5"
                              : "space-y-2 rounded-control border border-subtle bg-sunken/30 p-2.5 opacity-75"
                          }
                        >
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <div className="flex min-w-0 items-center gap-2">
                              <Checkbox
                                aria-label={`选择 ${profile.displayName}`}
                                checked={row.selected}
                                onCheckedChange={(checked) =>
                                  setRows((current) =>
                                    current.map((item) =>
                                      item.directory === row.directory
                                        ? {
                                            ...item,
                                            selected: checked === true,
                                            proxyId:
                                              checked === true && !item.proxyId && defaultProxyId
                                                ? defaultProxyId
                                                : item.proxyId,
                                          }
                                        : item
                                    )
                                  )
                                }
                              />
                              <span className="truncate text-xs font-semibold text-primary">
                                {profile.displayName}
                              </span>
                              <Badge variant="neutral" className="font-mono text-2xs">
                                {profile.directory}
                              </Badge>
                              {profile.email && (
                                <span
                                  className="truncate rounded-chip border border-subtle bg-sunken px-1.5 py-0.5 font-mono text-2xs text-secondary"
                                  title={`Google 账号：${profile.email}`}
                                >
                                  {profile.email}
                                </span>
                              )}
                              {profile.alreadyImportedCount > 0 && (
                                <Badge variant="info" className="text-2xs">
                                  已导入 {profile.alreadyImportedCount} 次
                                </Badge>
                              )}
                            </div>
                            <span className="shrink-0 font-mono text-2xs text-muted tabular">
                              {formatBytes(sizeBytes)}
                              {!profile.hasCookies && " · 无 Cookie"}
                            </span>
                          </div>

                          {row.selected && (
                            <div className="grid grid-cols-1 gap-2 pl-6 sm:grid-cols-2">
                              <div className="space-y-1">
                                <Label
                                  htmlFor={`chrome-name-${row.directory}`}
                                  className="text-2xs text-muted"
                                >
                                  窗口名称
                                </Label>
                                <Input
                                  id={`chrome-name-${row.directory}`}
                                  maxLength={100}
                                  value={row.name}
                                  onChange={(event) =>
                                    setRows((current) =>
                                      current.map((item) =>
                                        item.directory === row.directory
                                          ? { ...item, name: event.target.value }
                                          : item
                                      )
                                    )
                                  }
                                  placeholder="临时窗口名称"
                                  className="h-8 text-xs"
                                />
                              </div>

                              <div className="space-y-1">
                                <Label
                                  htmlFor={`chrome-proxy-${row.directory}`}
                                  className="text-2xs text-muted"
                                >
                                  出口节点
                                </Label>
                                <SearchableSelect
                                  id={`chrome-proxy-${row.directory}`}
                                  label={`为 ${profile.displayName} 选择出口节点`}
                                  value={row.proxyId}
                                  onValueChange={(proxyId) =>
                                    setRows((current) =>
                                      current.map((item) =>
                                        item.directory === row.directory
                                          ? { ...item, proxyId }
                                          : item
                                      )
                                    )
                                  }
                                  options={proxyNodeOptions(proxies, row.proxyId)}
                                  className="h-8 w-full justify-between text-xs"
                                />
                                {nodeMissing && (
                                  <p className="text-2xs text-danger">请为此窗口指定可用出口节点</p>
                                )}
                              </div>
                            </div>
                          )}

                          {(profile.proxyExtensions.length > 0 || profile.syncState !== "disabled") && (
                            <div className="space-y-1 pl-6 text-2xs text-warn">
                              {profile.proxyExtensions.length > 0 && (
                                <p>
                                  ⚠ 检测到代理扩展：{profile.proxyExtensions.map((ext) => ext.name).join("、")}
                                  （首次打开将先进入 chrome://extensions 避免泄露出口，请停用后再访问主页）
                                </p>
                              )}
                              {profile.syncState === "enabled" && (
                                <p>
                                  ⚠ 已开启 Chrome 同步（建议迁移后先在新窗口关闭同步再修改插件，避免双向影响原 Chrome）
                                </p>
                              )}
                              {profile.syncState === "unknown" && (
                                <p className="text-muted">
                                  ℹ 同步状态未知（该 Profile 登录了 Google 账号，调整扩展前建议先在 chrome://settings/syncSetup 核对）
                                </p>
                              )}
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </>
              )
            )}
          </div>
        )}

        <DialogFooter>
          {summary ? (
            <Button onClick={() => onOpenChange(false)}>完成</Button>
          ) : (
            <>
              <Button variant="ghost" disabled={importing} onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button disabled={!canStartImport} onClick={() => void handleStartImport()}>
                {importing && <Loader2 className="size-4 animate-spin" />}
                开始导入{selectedRows.length > 0 ? `（${selectedRows.length} 个）` : ""}
              </Button>
            </>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
