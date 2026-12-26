import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  Camera,
  ChevronDown,
  Clock,
  Cloud,
  Download,
  ExternalLink,
  FileJson,
  KeyRound,
  Loader2,
  Network,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Settings2,
  Square,
  Terminal,
  Timer,
  Trash2,
  Upload,
} from "lucide-react";
import { Page, PageBody, PageHeader } from "@/components/layout/page";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { agentCall, subscribeTauriEvents } from "@/ipc/bridge";
import type {
  DoDropletView,
  DoPoolState,
} from "@/ipc/coreBindings";
import { useNav } from "@/store/selectors";
import { notify } from "@/lib/notify";
import { DoAccountDialog } from "./do-account-dialog";
import { DoPresetAndSettingsDialog } from "./do-preset-dialog";
import {
  DoAccountRetireDialog,
  DoBuildSnapshotsDialog,
  DoImportJsonDialog,
  DoUpDialog,
} from "./do-actions-dialogs";
import { DoArtifactsDrawer } from "./do-artifacts-drawer";
import {
  AutoDownCountdownText,
  DoAutoDownDialog,
  LocalTargetTimeText,
} from "./do-auto-down-dialog";
import {
  checkRegionSizeCompatibility,
  estimatePoolCost,
  formatHourlyCostLabel,
  formatSizeShortPrice,
  resolveCatalogForAccount,
  resolveEffectiveRegion,
  resolvePoolCatalog,
} from "./catalog";
import {
  Check,
  Confirm,
  CopyButton,
  LifecycleBadge,
  attempt,
  formatBalanceText,
  panel,
  selectClass,
} from "./shared";

interface LiveLogEntry {
  runId: string;
  level: string;
  line: string;
  ts: string;
}

export function DoPoolPage() {
  const { setNav } = useNav();
  const [state, setState] = useState<DoPoolState | null>(null);
  const [loadError, setLoadError] = useState(false);
  const [tab, setTab] = useState("accounts");

  // 弹窗与抽屉状态（存 ID 而非快照对象，确保刷新后弹窗内实时数据同步更新）
  const [editAccountKey, setEditAccountKey] = useState<string | "new" | null>(null);
  const [retireAccountId, setRetireAccountId] = useState<string | null>(null);
  const [presetOpen, setPresetOpen] = useState(false);
  const [upOpen, setUpOpen] = useState(false);
  const [buildSnapOpen, setBuildSnapOpen] = useState(false);
  const [importJsonOpen, setImportJsonOpen] = useState(false);
  const [artifactsOpen, setArtifactsOpen] = useState(false);
  const [autoDownOpen, setAutoDownOpen] = useState(false);
  const [cancellingCountdown, setCancellingCountdown] = useState(false);
  const [downConfirm, setDownConfirm] = useState<{
    mode: "all" | "selected";
    targets: { accountId: string; dropletId: string }[];
    includeTempMothers: boolean;
    removeImportedProxies: boolean;
  } | null>(null);
  const [importProxyConfirm, setImportProxyConfirm] = useState<{
    hy2: boolean;
  } | null>(null);

  // 实例页筛选与勾选
  const [filterAccount, setFilterAccount] = useState("");
  const [filterRegion, setFilterRegion] = useState("");
  const [filterBatch, setFilterBatch] = useState("");
  const [selectedDroplets, setSelectedDroplets] = useState<string[]>([]);

  // 实时日志
  const [liveLogs, setLiveLogs] = useState<LiveLogEntry[]>([]);
  const seqRef = useRef(0);

  const refresh = useCallback(async () => {
    const seq = ++seqRef.current;
    try {
      const data = await agentCall("doPool.state", {});
      if (seq === seqRef.current) {
        setState(data);
        setLoadError(false);
      }
    } catch (e) {
      setLoadError(true);
      notify.error("读取 DO 节点池状态失败", e);
    }
  }, []);

  useEffect(() => {
    let alive = true;
    void refresh();
    const sub = subscribeTauriEvents({
      onAgentEvent: (e) => {
        if (!alive) return;
        if (e.name === "doPool.changed") {
          void refresh();
        } else if (e.name === "doPool.log") {
          setLiveLogs((prev) => [...prev, e.payload].slice(-600));
        }
      },
    }).catch(() => []);
    return () => {
      alive = false;
      void sub.then((fns) => fns.forEach((fn) => fn()));
    };
  }, [refresh]);

  const activeActions = state?.activeActions ?? [];
  const isBuildingSnapshots = activeActions.includes("build-snapshots");
  useEffect(() => {
    if (activeActions.length === 0) return;
    const t = setInterval(() => void refresh(), 4000);
    return () => clearInterval(t);
  }, [activeActions.length, refresh]);

  const accounts = state?.accounts ?? [];
  const droplets = state?.droplets ?? [];
  const snapshots = state?.snapshots ?? [];
  const presets = state?.presets ?? [];
  const runs = state?.runs ?? [];
  const autoDown = state?.autoDown ?? null;
  const hasAutoDownFixed = Boolean(
    autoDown?.fixedTimesEnabled && autoDown.fixedTimes.length > 0,
  );
  const hasAutoDownCountdown = Boolean(
    autoDown?.countdownActive && autoDown.countdownTargetAt,
  );
  const hasAutoDownActive =
    hasAutoDownFixed || hasAutoDownCountdown || Boolean(autoDown?.waitingBusyRetry);
  const autoDownLastAttention =
    !hasAutoDownActive &&
    droplets.length > 0 &&
    (autoDown?.lastStatus === "failed" || autoDown?.lastStatus === "missed")
      ? autoDown.lastStatus
      : null;
  const hasTokenAccounts = useMemo(
    () => accounts.some((a) => a.hasApiToken),
    [accounts],
  );

  const editAccount = useMemo(
    () =>
      editAccountKey === "new"
        ? "new"
        : editAccountKey
          ? accounts.find((a) => a.id === editAccountKey) ?? null
          : null,
    [accounts, editAccountKey],
  );
  const retireAccount = useMemo(
    () => (retireAccountId ? accounts.find((a) => a.id === retireAccountId) ?? null : null),
    [accounts, retireAccountId],
  );

  const activePreset = useMemo(
    () => presets.find((p) => p.isActive) ?? null,
    [presets],
  );
  const poolDroplets = useMemo(
    () => droplets.filter((d) => !d.isTempMother),
    [droplets],
  );
  const tempMothers = useMemo(
    () => droplets.filter((d) => d.isTempMother),
    [droplets],
  );
  const enabledAccounts = useMemo(
    () => accounts.filter((a) => a.lifecycleStatus === "active" && a.enabled),
    [accounts],
  );
  const totalLimit = useMemo(
    () =>
      accounts
        .filter((a) => a.lifecycleStatus === "active")
        .reduce((acc, a) => acc + (a.dropletLimit ?? 0), 0),
    [accounts],
  );
  const staleSnapAccountCount = useMemo(
    () => accounts.filter((a) => a.snapshotStale).length,
    [accounts],
  );
  const cost = useMemo(
    () => estimatePoolCost(droplets, accounts),
    [droplets, accounts],
  );
  const poolCatalog = useMemo(() => resolvePoolCatalog(accounts), [accounts]);
  const artifactsDataVersion = useMemo(
    () =>
      JSON.stringify({
        s: state?.settings.updatedAt ?? "",
        p: presets.map((p) => [p.id, p.isActive, p.updatedAt, p.keyFingerprint]),
        a: accounts.map((a) => [a.id, a.name, a.region, a.lifecycleStatus, a.updatedAt]),
        d: droplets.map((d) => [
          d.accountId,
          d.dropletId,
          d.status,
          d.publicIpv4,
          d.region,
          d.batchTag,
          d.presetId,
          d.isTempMother,
          d.syncedAt,
        ]),
      }),
    [state?.settings.updatedAt, presets, accounts, droplets],
  );

  const regions = useMemo(
    () => [...new Set(droplets.map((d) => d.region))].sort(),
    [droplets],
  );
  const batches = useMemo(
    () =>
      [...new Set(droplets.map((d) => d.batchTag).filter((b): b is string => Boolean(b)))],
    [droplets],
  );

  const filteredDroplets = useMemo(
    () =>
      droplets.filter((d) => {
        if (filterAccount && d.accountId !== filterAccount) return false;
        if (filterRegion && d.region !== filterRegion) return false;
        if (filterBatch && d.batchTag !== filterBatch) return false;
        return true;
      }),
    [droplets, filterAccount, filterRegion, filterBatch],
  );

  const dropletKey = (d: DoDropletView) => `${d.accountId}:${d.dropletId}`;
  const selectedDropletRefs = useMemo(() => {
    const map = new Map(droplets.map((d) => [dropletKey(d), d]));
    return selectedDroplets
      .map((k) => map.get(k))
      .filter((d): d is DoDropletView => Boolean(d))
      .map((d) => ({ accountId: d.accountId, dropletId: d.dropletId }));
  }, [droplets, selectedDroplets]);

  const toggleDroplet = (key: string) =>
    setSelectedDroplets((prev) =>
      prev.includes(key) ? prev.filter((x) => x !== key) : [...prev, key],
    );

  const handleOpenBrowser = (accountId: string, target: string) =>
    attempt(async () => {
      await agentCall("doPool.openAccountBrowser", {
        input: { accountId, target },
      });
      notify.info("已启动该账号独立控制台浏览器");
    });

  const handleCloseBrowser = (accountId: string) =>
    attempt(async () => {
      await agentCall("doPool.closeAccountBrowser", { accountId });
      notify.info("已关闭 DO 控制台浏览器");
    });

  const handleSync = (accountIds: string[] = []) =>
    attempt(async () => {
      await agentCall("doPool.sync", {
        input: { accountIds, tag: null },
      });
      notify.info("已提交 DO 账号状态同步任务");
    });

  return (
    <Page>
      <PageHeader
        title="DO 节点池"
        description="多 DigitalOcean 账号独立 Profile 管理、母机快照与批量拉起、一键停费归零及交付导出。"
      >
        <Button
          size="icon"
          variant="outline"
          aria-label="刷新页面数据"
          title="刷新本地视图"
          onClick={() => void refresh()}
        >
          <RefreshCw />
        </Button>
        <Button
          variant="outline"
          disabled={!state || accounts.length === 0}
          onClick={() => handleSync([])}
        >
          <RefreshCw className="size-4" />
          同步云端状态
        </Button>
        <Button disabled={!state} onClick={() => setEditAccountKey("new")}>
          <Plus className="size-4" />
          新增 DO 账号
        </Button>
      </PageHeader>

      {/* 顶部概览指标条 */}
      <div className="mb-3 grid grid-cols-2 gap-3 lg:grid-cols-4">
        <div className={panel + " space-y-1 py-3"}>
          <div className="text-xs text-muted">DO 账号（启用 / 总计）</div>
          <div className="text-lg font-semibold text-primary tabular">
            {enabledAccounts.length} / {accounts.length}
          </div>
          <div className="text-xs text-secondary">
            {accounts.some(
              (a) =>
                a.doAccountStatus &&
                a.doAccountStatus !== "active" &&
                a.doAccountStatus !== "warning",
            )
              ? "⚠ 存在受限/锁号账号"
              : accounts.some((a) => a.doAccountStatus === "warning")
                ? "存在 DO warning 提醒（同步日志可查官方原因）"
                : "独立 Profile 隔离防关联"}
          </div>
        </div>

        <div className={panel + " space-y-1 py-3"}>
          <div className="text-xs text-muted">池内运行实例 / 总配额</div>
          <div className="text-lg font-semibold text-primary tabular">
            {poolDroplets.length} / {totalLimit || "—"}
          </div>
          <div className="text-xs text-secondary tabular">
            云端快照 {snapshots.length} 个
            {tempMothers.length > 0 && (
              <span className="ml-1.5 text-warn">· 残留母机 {tempMothers.length}</span>
            )}
          </div>
        </div>

        <div className={panel + " space-y-1 py-3"}>
          <div className="text-xs text-muted">实时费用估算（按实例实际机型）</div>
          <div
            className={
              cost.dropletCount === 0
                ? "text-lg font-semibold text-ok tabular"
                : "text-lg font-semibold text-warn tabular"
            }
          >
            {formatHourlyCostLabel(cost)}
          </div>
          <div className="text-xs text-secondary tabular">
            {cost.dropletCount === 0
              ? "约 $0.00/天（不含快照 $0.06/GB/月）"
              : cost.unknownCount > 0
                ? `约 $${cost.perDay}/天（另有 ${cost.unknownCount} 台未同步单价，不含快照）`
                : `约 $${cost.perDay}/天${cost.sizeBreakdown ? ` · ${cost.sizeBreakdown}` : ""}（不含快照）`}
          </div>
        </div>

        <div className={panel + " space-y-1 py-3"}>
          <div className="flex items-center justify-between gap-2 text-xs text-muted">
            <span>当前激活预设密钥</span>
            <button
              type="button"
              className="text-accent hover:underline"
              onClick={() => setPresetOpen(true)}
            >
              管理
            </button>
          </div>
          {activePreset ? (
            <>
              <div className="truncate text-sm font-semibold text-primary">
                {activePreset.name}
              </div>
              <div className="truncate font-mono text-[11px] text-secondary tabular">
                VLESS {activePreset.vlessPort} · Hy2 {activePreset.hy2Port} · {activePreset.sniDomain}
              </div>
            </>
          ) : (
            <div className="text-xs text-warn">
              尚未配置预设密钥，点击右侧「管理」一键生成或从 VPS 克隆
            </div>
          )}
        </div>
      </div>

      {/* 操作工具栏 */}
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <Button
          disabled={!state || accounts.length === 0}
          onClick={() => setUpOpen(true)}
        >
          <Play className="size-4" />
          批量拉起 (Up)
        </Button>
        <Button
          variant="outline"
          disabled={!state || accounts.length === 0 || !activePreset}
          onClick={() => setBuildSnapOpen(true)}
        >
          <Camera className="size-4" />
          构建母机快照
        </Button>
        <Button
          variant="danger"
          disabled={!state || accounts.length === 0}
          onClick={() =>
            setDownConfirm({
              mode: "all",
              targets: [],
              includeTempMothers: tempMothers.length > 0 && !isBuildingSnapshots,
              removeImportedProxies: true,
            })
          }
        >
          <Trash2 className="size-4" />
          一键全删停费 (Down)
        </Button>
        <Button
          variant={hasAutoDownActive ? "secondary" : "outline"}
          disabled={!state}
          onClick={() => setAutoDownOpen(true)}
        >
          <Timer className="size-4" />
          定时停费
          {hasAutoDownActive ? (
            <Badge
              variant={hasAutoDownCountdown || autoDown?.waitingBusyRetry ? "warn" : "accent"}
              className="ml-0.5 px-1.5 py-0 text-[10px]"
            >
              {autoDown?.waitingBusyRetry
                ? "待执行"
                : hasAutoDownCountdown && hasAutoDownFixed
                  ? "双开"
                  : hasAutoDownCountdown
                    ? "倒计时"
                    : `${autoDown?.fixedTimes.length ?? 0} 点`}
            </Badge>
          ) : autoDownLastAttention ? (
            <Badge
              variant={autoDownLastAttention === "failed" ? "danger" : "warn"}
              className="ml-0.5 px-1.5 py-0 text-[10px]"
            >
              {autoDownLastAttention === "failed" ? "上次失败" : "上次错过"}
            </Badge>
          ) : null}
        </Button>
        <Button
          variant="outline"
          disabled={!state}
          onClick={() => setArtifactsOpen(true)}
        >
          <Download className="size-4" />
          交付配置 (IP/JSON/Script.js)
        </Button>
        <Button
          variant="outline"
          disabled={!state || poolDroplets.length === 0 || !activePreset}
          onClick={() => setImportProxyConfirm({ hy2: false })}
        >
          <Network className="size-4" />
          一键导入本程序代理
        </Button>
        <Button
          variant="ghost"
          disabled={!state || activeActions.length > 0}
          title={
            activeActions.length > 0
              ? "当前有 DO 任务正在执行，请等待任务结束后再导入 JSON"
              : undefined
          }
          onClick={() => setImportJsonOpen(true)}
        >
          <Upload className="size-4" />
          导入 JSON
        </Button>
        <Button
          variant="ghost"
          disabled={!state}
          onClick={() => setPresetOpen(true)}
        >
          <KeyRound className="size-4" />
          预设密钥与设置
        </Button>
      </div>

      {/* 告警与进行中任务条 */}
      {tempMothers.length > 0 && isBuildingSnapshots && (
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-control border border-accent/30 bg-accent-soft px-3 py-2 text-xs text-accent">
          <span className="flex items-center gap-2">
            <Loader2 className="size-4 animate-spin shrink-0" />
            正在构建母机快照（当前 {tempMothers.length} 台临时母机正在初始化，快照完成后会自动销毁）。
          </span>
        </div>
      )}

      {tempMothers.length > 0 && !isBuildingSnapshots && (
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-control bg-warn-soft px-3 py-2 text-xs text-warn">
          <span className="flex items-center gap-2">
            <AlertTriangle className="size-4 shrink-0" />
            检测到 {tempMothers.length} 台残留临时母机（vpn-mother-tmp），仍按小时计费，建议立即清理。
          </span>
          <Button
            size="sm"
            variant="outline"
            onClick={() =>
              attempt(async () => {
                await agentCall("doPool.down", {
                  input: {
                    mode: "by_tag",
                    accountIds: [],
                    tag: "vpn-mother-tmp",
                    droplets: [],
                    includeTempMothers: true,
                    removeImportedProxies: false,
                  },
                });
                notify.info("已下发清理残留临时母机");
              })
            }
          >
            清理残留母机
          </Button>
        </div>
      )}

      {staleSnapAccountCount > 0 && (
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-control bg-warn-soft px-3 py-2 text-xs text-warn">
          <span>
            有 {staleSnapAccountCount} 个账号的快照密钥指纹与当前激活预设不一致，建议重跑「构建母机快照」。
          </span>
          <Button size="sm" variant="outline" onClick={() => setBuildSnapOpen(true)}>
            立即重建快照
          </Button>
        </div>
      )}

      {hasAutoDownActive && autoDown && (
        <div
          className={
            hasAutoDownCountdown || autoDown.waitingBusyRetry
              ? "mb-3 flex flex-wrap items-center justify-between gap-2 rounded-control border border-warn/30 bg-warn-soft px-3 py-2 text-xs text-warn"
              : "mb-3 flex flex-wrap items-center justify-between gap-2 rounded-control border border-accent/30 bg-accent-soft px-3 py-2 text-xs text-accent"
          }
        >
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 min-w-0">
            {autoDown.waitingBusyRetry ? (
              <span className="flex items-center gap-1.5 font-medium">
                <Loader2 className="size-3.5 animate-spin shrink-0" />
                定时停费已到点，等待当前 DO 任务完成后立即执行一键全删停费…
              </span>
            ) : null}
            {hasAutoDownCountdown && autoDown.countdownTargetAt && (
              <span className="flex items-center gap-1.5 tabular">
                <Timer className="size-3.5 shrink-0" />
                <span>倒计时停费：还剩</span>
                <AutoDownCountdownText targetAt={autoDown.countdownTargetAt} />
                <span className="text-secondary">
                  （<LocalTargetTimeText iso={autoDown.countdownTargetAt} />）
                </span>
              </span>
            )}
            {hasAutoDownFixed && (
              <span className="flex items-center gap-1.5 tabular">
                <Clock className="size-3.5 shrink-0" />
                <span>
                  每日定时停费：{autoDown.fixedTimes.join(" / ")}
                  {autoDown.nextFixedAt ? (
                    <>
                      （下次{" "}
                      <LocalTargetTimeText
                        iso={autoDown.nextFixedAt}
                        showSeconds={false}
                      />
                      ）
                    </>
                  ) : null}
                </span>
              </span>
            )}
          </div>
          <div className="flex items-center gap-1.5 shrink-0">
            {hasAutoDownCountdown && (
              <Button
                size="sm"
                variant="outline"
                disabled={cancellingCountdown}
                onClick={() => {
                  setCancellingCountdown(true);
                  void agentCall("doPool.cancelAutoDownCountdown", {})
                    .then(async () => {
                      notify.info("已取消倒计时停费");
                      await refresh();
                    })
                    .catch((error) => notify.error("取消倒计时失败", error))
                    .finally(() => setCancellingCountdown(false));
                }}
              >
                {cancellingCountdown ? "取消中…" : "取消倒计时"}
              </Button>
            )}
            <Button
              size="sm"
              variant="ghost"
              onClick={() => setAutoDownOpen(true)}
            >
              管理定时
            </Button>
          </div>
        </div>
      )}

      {activeActions.length > 0 && (
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-control border border-accent/40 bg-accent-soft px-3 py-2 text-xs text-accent">
          <span className="flex items-center gap-2 min-w-0">
            <Loader2 className="size-4 animate-spin shrink-0" />
            <span className="font-medium shrink-0">
              正在执行：{activeActions.join(" / ")}
            </span>
            {liveLogs.length > 0 && (
              <span className="truncate font-mono text-secondary">
                {liveLogs[liveLogs.length - 1]?.line}
              </span>
            )}
          </span>
          <div className="flex items-center gap-2">
            <Button size="sm" variant="ghost" onClick={() => setTab("logs")}>
              查看实时日志
            </Button>
            <Button
              size="sm"
              variant="outline"
              onClick={() =>
                attempt(async () => {
                  for (const act of activeActions) {
                    await agentCall("doPool.cancelRun", { id: act });
                  }
                  notify.info("已发送取消指令");
                })
              }
            >
              <Square className="size-3.5" />
              取消任务
            </Button>
          </div>
        </div>
      )}

      <PageBody>
        {!state ? (
          <p className="text-sm text-secondary">
            {loadError ? "读取 DO 节点池状态失败，请点击右上角刷新。" : "正在加载 DO 节点池…"}
          </p>
        ) : (
          <Tabs value={tab} onValueChange={setTab} className="flex flex-col gap-3">
            <TabsList className="self-start">
              <TabsTrigger value="accounts">
                DO 账号 ({accounts.length})
              </TabsTrigger>
              <TabsTrigger value="droplets">
                节点池实例 ({poolDroplets.length}
                {tempMothers.length > 0 ? ` + ${tempMothers.length} 母机` : ""})
              </TabsTrigger>
              <TabsTrigger value="logs">
                任务日志 ({runs.length})
              </TabsTrigger>
            </TabsList>

            {/* Tab 1: DO 账号列表 */}
            <TabsContent value="accounts">
              {accounts.length === 0 ? (
                <div className="flex min-h-72 flex-col items-center justify-center gap-3 rounded-panel border border-dashed border-line bg-panel px-6 text-center">
                  <Cloud className="size-8 text-muted" />
                  <h2 className="text-base font-medium">还没有 DigitalOcean 账号</h2>
                  <p className="max-w-lg text-sm leading-6 text-secondary">
                    每个 DO 账号自带独立隔离的浏览器 Profile（可绑定出口代理防关联）与加密 API Token；也支持直接导入现有的 do-accounts.json。
                  </p>
                  <div className="flex flex-wrap gap-2">
                    <Button onClick={() => setEditAccountKey("new")}>
                      <Plus className="size-4" />
                      新增第一个 DO 账号
                    </Button>
                    <Button
                      variant="outline"
                      disabled={activeActions.length > 0}
                      onClick={() => setImportJsonOpen(true)}
                    >
                      <FileJson className="size-4" />
                      导入 do-accounts.json
                    </Button>
                  </div>
                </div>
              ) : (
                <div className="grid grid-cols-[repeat(auto-fill,minmax(min(100%,380px),1fr))] gap-4">
                  {accounts.map((acc) => {
                    const browserOpen = acc.browserState === "open";
                    const browserBusy = acc.browserState === "busy";
                    const accCatalog = resolveCatalogForAccount(null, acc, []);
                    const accEffRegion = resolveEffectiveRegion({
                      accountRegion: acc.region,
                      snapshotMode: acc.snapshotMode,
                      pinnedSnapshotId: acc.pinnedSnapshotId,
                      accountSnapshots: snapshots.filter(
                        (s) => s.accountId === acc.id,
                      ),
                    });
                    const accEffSize =
                      acc.size.trim() || state.settings.defaultSize;
                    const accCatalogIssue =
                      acc.lifecycleStatus === "active" &&
                      accEffRegion &&
                      accCatalog.hasLiveRegions
                        ? checkRegionSizeCompatibility(
                            accCatalog,
                            accEffRegion,
                            accEffSize,
                          )
                        : null;
                    return (
                      <article key={acc.id} className={panel + " flex flex-col gap-3"}>
                        <div className="flex items-start justify-between gap-2">
                          <div className="min-w-0 space-y-0.5">
                            <div className="flex items-center gap-2">
                              <h3 className="truncate text-base font-semibold text-primary">
                                {acc.name}
                              </h3>
                              <LifecycleBadge
                                lifecycle={acc.lifecycleStatus}
                                doStatus={acc.doAccountStatus}
                              />
                              {browserOpen && <Badge variant="accent">浏览器已打开</Badge>}
                            </div>
                            <p className="truncate font-mono text-xs text-secondary">
                              {acc.email || (acc.hasApiToken ? acc.tokenHint : "未配置 API Token")}
                            </p>
                          </div>
                          <div className="flex items-center gap-1 shrink-0">
                            <Button
                              size="icon-sm"
                              variant="ghost"
                              title="同步此账号"
                              disabled={!acc.hasApiToken}
                              onClick={() => handleSync([acc.id])}
                            >
                              <RefreshCw className="size-3.5" />
                            </Button>
                            <Button
                              size="icon-sm"
                              variant="ghost"
                              title="编辑账号"
                              onClick={() => setEditAccountKey(acc.id)}
                            >
                              <Settings2 className="size-3.5" />
                            </Button>
                            <Button
                              size="icon-sm"
                              variant="ghost"
                              title="快照管理与安全注销"
                              onClick={() => setRetireAccountId(acc.id)}
                            >
                              <Trash2 className="size-3.5" />
                            </Button>
                          </div>
                        </div>

                        <div className="grid grid-cols-4 gap-1 rounded-control bg-sunken px-3 py-2 text-xs tabular">
                          <div className="space-y-0.5">
                            <p className="text-muted">运行/额度</p>
                            <p className="font-medium text-primary">
                              {acc.activeDropletCount} / {acc.dropletLimit ?? "—"}
                            </p>
                          </div>
                          <div className="space-y-0.5 min-w-0">
                            <p className="text-muted">区域 / 机型</p>
                            <p
                              className="truncate font-mono text-primary"
                              title={`${acc.region || "自动"} · ${accEffSize}`}
                            >
                              {acc.region || "自动"}
                              {acc.size ? (
                                <span className="text-secondary">
                                  {" · "}
                                  {formatSizeShortPrice(
                                    acc.size,
                                    accCatalog.sizeMap,
                                  ) || acc.size}
                                </span>
                              ) : null}
                            </p>
                          </div>
                          <div className="space-y-0.5">
                            <p className="text-muted">镜像/快照</p>
                            <p className={acc.snapshotStale ? "text-warn" : "text-primary"}>
                              {acc.snapshotMode === "cloud_init"
                                ? "cloud-init"
                                : acc.snapshotStale
                                  ? `${acc.snapshotCount} (过期)`
                                  : `${acc.snapshotCount} 个`}
                            </p>
                          </div>
                          <div className="space-y-0.5">
                            <p className="text-muted">出口代理</p>
                            <p
                              className={
                                acc.proxyUnavailable
                                  ? "truncate text-danger"
                                  : "truncate text-primary"
                              }
                              title={acc.proxyName ?? "直连"}
                            >
                              {acc.proxyId
                                ? acc.proxyName ?? "已失效"
                                : "直连"}
                            </p>
                          </div>
                        </div>

                        <div className="space-y-1 text-xs text-secondary">
                          <div className="flex items-center justify-between gap-2 tabular">
                            <span>账单 · {formatBalanceText(acc.balance)}</span>
                            <span className="text-muted">
                              内核 {acc.browserEngine} · {acc.profileExists ? "Profile 已建" : "待首次打开"}
                            </span>
                          </div>
                          {acc.note && (
                            <p className="truncate text-muted" title={acc.note}>
                              备注：{acc.note}
                            </p>
                          )}
                          {accCatalogIssue && (
                            <p className="flex items-start gap-1 break-words text-warn">
                              <AlertTriangle className="size-3.5 shrink-0 mt-0.5" />
                              <span>{accCatalogIssue.message}</span>
                            </p>
                          )}
                          {acc.lastError && (
                            <p className="break-words text-danger">{acc.lastError}</p>
                          )}
                        </div>

                        <div className="mt-auto flex flex-wrap items-center gap-1.5 border-t border-subtle pt-3">
                          {browserOpen ? (
                            <Button
                              size="sm"
                              variant="outline"
                              disabled={browserBusy}
                              onClick={() => handleCloseBrowser(acc.id)}
                            >
                              <Square className="size-3.5" />
                              关闭控制台
                            </Button>
                          ) : (
                            <div className="flex items-center">
                              <Button
                                size="sm"
                                variant="outline"
                                className="rounded-r-none"
                                disabled={browserBusy}
                                onClick={() => handleOpenBrowser(acc.id, "droplets")}
                              >
                                <ExternalLink className="size-3.5" />
                                打开控制台
                              </Button>
                              <DropdownMenu>
                                <DropdownMenuTrigger asChild>
                                  <Button
                                    size="sm"
                                    variant="outline"
                                    className="rounded-l-none border-l-0 px-1.5"
                                    disabled={browserBusy}
                                    aria-label="控制台快捷入口"
                                  >
                                    <ChevronDown className="size-3.5" />
                                  </Button>
                                </DropdownMenuTrigger>
                                <DropdownMenuContent align="start">
                                  <DropdownMenuItem
                                    onClick={() => handleOpenBrowser(acc.id, "droplets")}
                                  >
                                    Droplets 实例页
                                  </DropdownMenuItem>
                                  <DropdownMenuItem
                                    onClick={() => handleOpenBrowser(acc.id, "api")}
                                  >
                                    API Tokens（生成/吊销 Key）
                                  </DropdownMenuItem>
                                  <DropdownMenuItem
                                    onClick={() => handleOpenBrowser(acc.id, "billing")}
                                  >
                                    Billing（账单与赠金余额）
                                  </DropdownMenuItem>
                                  <DropdownMenuItem
                                    onClick={() => handleOpenBrowser(acc.id, "close_account")}
                                  >
                                    Account Profile（注销账号）
                                  </DropdownMenuItem>
                                </DropdownMenuContent>
                              </DropdownMenu>
                            </div>
                          )}

                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() => setRetireAccountId(acc.id)}
                          >
                            快照与注销
                          </Button>
                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() => setEditAccountKey(acc.id)}
                          >
                            配置
                          </Button>
                        </div>
                      </article>
                    );
                  })}
                </div>
              )}
            </TabsContent>

            {/* Tab 2: 节点池实例 */}
            <TabsContent value="droplets" className="space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <select
                    className={selectClass + " w-40 h-8 text-xs"}
                    value={filterAccount}
                    onChange={(e) => setFilterAccount(e.target.value)}
                  >
                    <option value="">全部账号</option>
                    {accounts.map((a) => (
                      <option key={a.id} value={a.id}>
                        {a.name}
                      </option>
                    ))}
                  </select>
                  <select
                    className={selectClass + " w-32 h-8 text-xs"}
                    value={filterRegion}
                    onChange={(e) => setFilterRegion(e.target.value)}
                  >
                    <option value="">全部区域</option>
                    {regions.map((r) => (
                      <option key={r} value={r}>
                        {r}
                      </option>
                    ))}
                  </select>
                  <select
                    className={selectClass + " w-44 h-8 text-xs"}
                    value={filterBatch}
                    onChange={(e) => setFilterBatch(e.target.value)}
                  >
                    <option value="">全部批次</option>
                    {batches.map((b) => (
                      <option key={b} value={b}>
                        {b}
                      </option>
                    ))}
                  </select>
                </div>

                <div className="flex flex-wrap items-center gap-2">
                  {selectedDropletRefs.length > 0 && (
                    <>
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={!activePreset}
                        onClick={() => setImportProxyConfirm({ hy2: false })}
                      >
                        <Network className="size-3.5" />
                        导入选中 ({selectedDropletRefs.length}) 到代理
                      </Button>
                      <Button
                        size="sm"
                        variant="danger"
                        onClick={() => {
                          if (selectedDropletRefs.length === 0) {
                            notify.warning("请先选择至少一台需要销毁的实例");
                            return;
                          }
                          setDownConfirm({
                            mode: "selected",
                            targets: [...selectedDropletRefs],
                            includeTempMothers: false,
                            removeImportedProxies: true,
                          });
                        }}
                      >
                        <Trash2 className="size-3.5" />
                        销毁选中 ({selectedDropletRefs.length})
                      </Button>
                    </>
                  )}
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => setNav("proxies")}
                  >
                    前往代理节点
                  </Button>
                </div>
              </div>

              {filteredDroplets.length === 0 ? (
                <div className="rounded-panel border border-dashed border-line bg-panel py-12 text-center text-sm text-secondary space-y-2">
                  {droplets.length > 0 && (filterAccount || filterRegion || filterBatch) ? (
                    <>
                      <p>
                        当前筛选条件下没有匹配的实例（全池仍有 {droplets.length} 台实例，估算费用 {formatHourlyCostLabel(cost)}）。
                      </p>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => {
                          setFilterAccount("");
                          setFilterRegion("");
                          setFilterBatch("");
                        }}
                      >
                        清空筛选条件
                      </Button>
                    </>
                  ) : (
                    <p>当前没有运行中的 DO 池实例（费用 $0/小时）。</p>
                  )}
                </div>
              ) : (
                <div className="overflow-x-auto rounded-panel border border-subtle bg-panel">
                  <table className="w-full border-collapse text-left text-xs">
                    <thead>
                      <tr className="border-b border-subtle bg-sunken text-muted">
                        <th className="w-9 px-3 py-2">
                          <input
                            type="checkbox"
                            className="size-3.5 accent-accent"
                            checked={
                              filteredDroplets.length > 0 &&
                              filteredDroplets.every((d) =>
                                selectedDroplets.includes(dropletKey(d)),
                              )
                            }
                            onChange={(e) => {
                              if (e.target.checked) {
                                setSelectedDroplets(
                                  filteredDroplets.map((d) => dropletKey(d)),
                                );
                              } else {
                                setSelectedDroplets([]);
                              }
                            }}
                          />
                        </th>
                        <th className="px-3 py-2">公网 IP</th>
                        <th className="px-3 py-2">账号 / 实例名</th>
                        <th className="px-3 py-2">区域 / 机型</th>
                        <th className="px-3 py-2">批次 / 状态</th>
                        <th className="px-3 py-2">本程序代理</th>
                        <th className="px-3 py-2 text-right">操作</th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-subtle">
                      {filteredDroplets.map((d) => {
                        const key = dropletKey(d);
                        const imported = Boolean(
                          d.importedVlessNodeId || d.importedHy2NodeId,
                        );
                        return (
                          <tr key={key} className="hover:bg-hover/60">
                            <td className="px-3 py-2">
                              <input
                                type="checkbox"
                                className="size-3.5 accent-accent"
                                checked={selectedDroplets.includes(key)}
                                onChange={() => toggleDroplet(key)}
                              />
                            </td>
                            <td className="px-3 py-2 font-mono text-primary tabular">
                              <div className="flex items-center gap-1.5">
                                <span>{d.publicIpv4 ?? "分配中…"}</span>
                                {d.publicIpv4 && (
                                  <CopyButton
                                    text={d.publicIpv4}
                                    label="复制 IP"
                                    size="icon-sm"
                                  />
                                )}
                              </div>
                            </td>
                            <td className="px-3 py-2">
                              <div className="font-medium text-primary">
                                {d.accountName}
                              </div>
                              <div className="font-mono text-[11px] text-muted">
                                {d.name}
                              </div>
                            </td>
                            <td className="px-3 py-2 font-mono tabular">
                              <div className="text-primary">{d.region}</div>
                              <div className="text-[11px] text-muted">
                                {d.sizeSlug}
                                {(() => {
                                  const p = formatSizeShortPrice(
                                    d.sizeSlug,
                                    poolCatalog.sizeMap,
                                  );
                                  return p ? ` · ${p}` : "";
                                })()}
                              </div>
                            </td>
                            <td className="px-3 py-2">
                              <div className="flex flex-wrap items-center gap-1">
                                {d.isTempMother && <Badge variant="warn">临时母机</Badge>}
                                <Badge
                                  variant={d.status === "active" ? "ok" : "warn"}
                                >
                                  {d.status}
                                </Badge>
                                {d.useCloudInit && <Badge variant="neutral">cloud-init</Badge>}
                              </div>
                              {d.batchTag && (
                                <div className="mt-0.5 font-mono text-[11px] text-muted">
                                  {d.batchTag}
                                </div>
                              )}
                            </td>
                            <td className="px-3 py-2">
                              {imported ? (
                                <Badge variant="ok">已导入</Badge>
                              ) : (
                                <span className="text-muted">未导入</span>
                              )}
                            </td>
                            <td className="px-3 py-2 text-right">
                              <div className="inline-flex items-center gap-1">
                                {!d.isTempMother && (
                                  <Button
                                    size="sm"
                                    variant="ghost"
                                    title="销毁并同区补开新 IP"
                                    onClick={() =>
                                      attempt(async () => {
                                        await agentCall("doPool.recreateDroplet", {
                                          input: {
                                            accountId: d.accountId,
                                            dropletId: d.dropletId,
                                            syncImportedProxy: imported,
                                          },
                                        });
                                        notify.info(`已提交实例 ${d.name} 换 IP 任务`);
                                      })
                                    }
                                  >
                                    <RotateCcw className="size-3.5" />
                                    换 IP
                                  </Button>
                                )}
                                <Button
                                  size="icon-sm"
                                  variant="ghost"
                                  title="销毁此实例"
                                  onClick={() =>
                                    attempt(async () => {
                                      await agentCall("doPool.down", {
                                        input: {
                                          mode: "by_droplets",
                                          accountIds: [],
                                          tag: null,
                                          droplets: [
                                            {
                                              accountId: d.accountId,
                                              dropletId: d.dropletId,
                                            },
                                          ],
                                          includeTempMothers: false,
                                          removeImportedProxies: true,
                                        },
                                      });
                                      notify.info(`已下发销毁实例 ${d.name}`);
                                    })
                                  }
                                >
                                  <Trash2 className="size-3.5 text-danger" />
                                </Button>
                              </div>
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              )}
            </TabsContent>

            {/* Tab 3: 任务日志与历史 */}
            <TabsContent value="logs" className="space-y-4">
              {liveLogs.length > 0 && (
                <div className={panel + " space-y-2"}>
                  <div className="flex items-center justify-between text-xs text-secondary">
                    <span className="flex items-center gap-1.5 font-medium text-primary">
                      <Terminal className="size-3.5" />
                      实时任务输出（已自动脱敏）
                    </span>
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() => setLiveLogs([])}
                    >
                      清空实时日志
                    </Button>
                  </div>
                  <pre className="scroll-slim max-h-64 overflow-auto rounded-control bg-sunken p-3 font-mono text-xs leading-5">
                    {liveLogs.map((l) => `[${l.level}] ${l.line}`).join("\n")}
                  </pre>
                </div>
              )}

              <div className="space-y-2">
                <div className="text-xs font-medium text-secondary">历史批次与操作记录（最近 30 条）</div>
                {runs.length === 0 ? (
                  <p className="text-xs text-muted">暂无历史执行记录。</p>
                ) : (
                  runs.map((r) => (
                    <details
                      key={r.id}
                      className="rounded-control border border-subtle bg-panel px-3 py-2 text-xs"
                    >
                      <summary className="flex cursor-pointer items-center justify-between gap-2">
                        <span className="flex items-center gap-2">
                          <Badge
                            variant={
                              r.status === "succeeded"
                                ? "ok"
                                : r.status === "failed"
                                  ? "danger"
                                  : "warn"
                            }
                          >
                            {r.status}
                          </Badge>
                          <span className="font-mono font-medium text-primary">
                            {r.action}
                          </span>
                          <span className="text-secondary truncate">
                            {r.summary ?? r.error ?? ""}
                          </span>
                        </span>
                        <span className="text-muted tabular shrink-0">
                          {new Date(r.startedAt).toLocaleString()}
                        </span>
                      </summary>
                      {r.log && (
                        <pre className="scroll-slim mt-2 max-h-56 overflow-auto rounded-control bg-sunken p-2.5 font-mono text-[11px] leading-5">
                          {r.log}
                        </pre>
                      )}
                    </details>
                  ))
                )}
              </div>
            </TabsContent>
          </Tabs>
        )}
      </PageBody>

      {/* 弹窗与抽屉 */}
      {editAccount && state && (
        <DoAccountDialog
          key={editAccountKey}
          account={editAccount === "new" ? undefined : editAccount}
          allAccounts={accounts}
          settings={state.settings}
          snapshots={snapshots}
          onClose={() => setEditAccountKey(null)}
          onSaved={() => void refresh()}
        />
      )}

      {retireAccount && (
        <DoAccountRetireDialog
          account={retireAccount}
          snapshots={snapshots}
          onClose={() => setRetireAccountId(null)}
          onChanged={() => void refresh()}
        />
      )}

      {presetOpen && state && (
        <DoPresetAndSettingsDialog
          settings={state.settings}
          presets={presets}
          accounts={accounts}
          defaultClashPath={state.defaultClashScriptPath}
          onClose={() => setPresetOpen(false)}
          onChanged={() => void refresh()}
        />
      )}

      {upOpen && state && (
        <DoUpDialog
          accounts={accounts}
          snapshots={snapshots}
          settings={state.settings}
          onClose={() => setUpOpen(false)}
          onStarted={() => {
            setTab("logs");
            void refresh();
          }}
        />
      )}

      {buildSnapOpen && state && (
        <DoBuildSnapshotsDialog
          accounts={accounts}
          settings={state.settings}
          onClose={() => setBuildSnapOpen(false)}
          onStarted={() => {
            setTab("logs");
            void refresh();
          }}
        />
      )}

      {importJsonOpen && (
        <DoImportJsonDialog
          onClose={() => setImportJsonOpen(false)}
          onImported={() => void refresh()}
        />
      )}

      {artifactsOpen && state && (
        <DoArtifactsDrawer
          settings={state.settings}
          droplets={droplets}
          dataVersion={artifactsDataVersion}
          defaultClashPath={state.defaultClashScriptPath}
          onClose={() => setArtifactsOpen(false)}
        />
      )}

      {autoDownOpen && state && (
        <DoAutoDownDialog
          autoDown={state.autoDown}
          defaultTag={state.settings.defaultTag}
          hasTokenAccounts={hasTokenAccounts}
          onClose={() => setAutoDownOpen(false)}
          onChanged={() => void refresh()}
          onViewLogs={() => {
            setAutoDownOpen(false);
            setTab("logs");
          }}
        />
      )}

      {downConfirm && (
        <Confirm
          title={
            downConfirm.mode === "selected"
              ? `确认销毁选中的 ${downConfirm.targets.length} 台实例？`
              : "确认一键销毁全部账号节点池实例停费？"
          }
          label="确认销毁停费"
          danger
          onCancel={() => setDownConfirm(null)}
          onConfirm={async () => {
            const cfg = downConfirm;
            setDownConfirm(null);
            if (cfg.mode === "selected") {
              const liveKeys = new Set(droplets.map((d) => dropletKey(d)));
              const missing = cfg.targets.some(
                (t) => !liveKeys.has(`${t.accountId}:${t.dropletId}`),
              );
              if (cfg.targets.length === 0 || missing) {
                notify.warning("所选实例已发生变化或已移除，已取消本次销毁，请重新选择确认");
                setSelectedDroplets([]);
                return;
              }
              await agentCall("doPool.down", {
                input: {
                  mode: "by_droplets",
                  accountIds: [],
                  tag: null,
                  droplets: cfg.targets,
                  includeTempMothers: false,
                  removeImportedProxies: cfg.removeImportedProxies,
                },
              });
            } else {
              await agentCall("doPool.down", {
                input: {
                  mode: "by_tag",
                  accountIds: [],
                  tag: null,
                  droplets: [],
                  includeTempMothers: cfg.includeTempMothers && !isBuildingSnapshots,
                  removeImportedProxies: cfg.removeImportedProxies,
                },
              });
            }
            setSelectedDroplets([]);
            setTab("logs");
            notify.success("已下发销毁停费任务，完成后将自动复核归零");
          }}
        >
          <p>
            {downConfirm.mode === "selected"
              ? `将通过 DigitalOcean API 永久销毁已锁定的 ${downConfirm.targets.length} 台实例，并在 5 秒后逐台复核状态。`
              : `将遍历全部已配置 Token 的 DO 账号，按标签「${state?.settings.defaultTag ?? "vpn-pool"}」精准销毁全部节点池实例（绝不误删母机快照），并在 5 秒后自动复核是否归零。`}
          </p>
          {downConfirm.mode === "all" && (
            <Check
              label={
                isBuildingSnapshots
                  ? "同时清理残留临时母机（当前正在构建母机快照，暂不可选）"
                  : "同时清理残留临时母机（vpn-mother-tmp）"
              }
              checked={downConfirm.includeTempMothers && !isBuildingSnapshots}
              disabled={isBuildingSnapshots}
              set={(includeTempMothers) =>
                setDownConfirm((p) => (p ? { ...p, includeTempMothers } : null))
              }
            />
          )}
          <Check
            label="自动清理本程序「代理节点」中对应且未被引用的导入节点"
            checked={downConfirm.removeImportedProxies}
            set={(removeImportedProxies) =>
              setDownConfirm((p) => (p ? { ...p, removeImportedProxies } : null))
            }
          />
        </Confirm>
      )}

      {importProxyConfirm && (
        <Confirm
          title={
            selectedDropletRefs.length > 0
              ? `导入选中的 ${selectedDropletRefs.length} 台 DO 节点到「代理节点」`
              : `导入全部 ${poolDroplets.length} 台运行中 DO 节点到「代理节点」`
          }
          label="确认导入"
          onCancel={() => setImportProxyConfirm(null)}
          onConfirm={async () => {
            const hy2 = importProxyConfirm.hy2;
            setImportProxyConfirm(null);
            await agentCall("doPool.importProxies", {
              input: {
                droplets: selectedDropletRefs,
                vless: true,
                hy2,
              },
            });
            notify.success("已提交导入本程序代理任务");
          }}
        >
          <p>
            客户端 VLESS（及可选 Hy2）连接配置将以自定义节点方式导入本程序「代理节点」，供账号/临时窗口直接使用；后续一键停费销毁时会自动清理未被引用的关联节点。
          </p>
          <Check
            label="同时导入 Hysteria2 节点（默认仅导入 VLESS-Reality）"
            checked={importProxyConfirm.hy2}
            set={(hy2) => setImportProxyConfirm({ hy2 })}
          />
        </Confirm>
      )}
    </Page>
  );
}
