import { useMemo, useState } from "react";
import { AlertTriangle, ExternalLink, Trash2 } from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { Badge } from "@/components/ui/badge";
import { agentCall } from "@/ipc/bridge";
import type {
  DoAccountView,
  DoPoolSettings,
  DoSnapshotView,
} from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import {
  checkRegionSizeCompatibility,
  findCheapestCommonSizeForTargets,
  formatMonthlyPrice,
  isRegionDeployable,
  resolveCatalogForAccount,
  resolveEffectiveRegion,
  resolvePoolCatalog,
} from "./catalog";
import {
  Check,
  Confirm,
  DoRegionSelect,
  DoSizeSelect,
  Field,
  attempt,
  selectClass,
} from "./shared";

export function DoUpDialog({
  accounts,
  snapshots,
  settings,
  onClose,
  onStarted,
}: {
  accounts: DoAccountView[];
  snapshots: DoSnapshotView[];
  settings: DoPoolSettings;
  onClose: () => void;
  onStarted: () => void;
}) {
  const activeAccounts = accounts.filter(
    (a) => a.hasApiToken && a.lifecycleStatus === "active",
  );
  const [selectedIds, setSelectedIds] = useState<string[]>(() =>
    activeAccounts.filter((a) => a.enabled).map((a) => a.id),
  );
  const [mode, setMode] = useState<"per_account_cfg" | "total" | "uniform">("per_account_cfg");
  const [totalCountText, setTotalCountText] = useState("40");
  const [countPerAccountText, setCountPerAccountText] = useState(() =>
    String(settings.defaultCount || 10),
  );
  const [regionOverride, setRegionOverride] = useState("");
  const [sizeOverride, setSizeOverride] = useState("");
  const [cloudInitOverride, setCloudInitOverride] = useState<"account" | "cloud_init" | "snapshot">("account");
  const [autoImport, setAutoImport] = useState(false);
  const [importHy2, setImportHy2] = useState(false);
  const [autoSyncClash, setAutoSyncClash] = useState(false);
  const [clashSyncMode, setClashSyncMode] = useState<"full" | "ips_only">("full");
  const [submitting, setSubmitting] = useState(false);

  const selectedAccounts = useMemo(
    () => activeAccounts.filter((a) => selectedIds.includes(a.id)),
    [activeAccounts, selectedIds],
  );
  const selectedAccountIds = useMemo(
    () => selectedAccounts.map((a) => a.id),
    [selectedAccounts],
  );
  const upCatalog = useMemo(() => {
    const scope = selectedAccounts.length > 0 ? selectedAccounts : activeAccounts;
    return resolvePoolCatalog(scope);
  }, [selectedAccounts, activeAccounts]);
  const regionAvailabilityMap = useMemo(() => {
    const synced = selectedAccounts.filter(
      (a) => (a.catalog?.regions?.length ?? 0) > 0,
    );
    const map = new Map<string, { ok: number; total: number }>();
    if (synced.length <= 1) return map;
    for (const r of upCatalog.regions) {
      const ok = synced.filter((a) =>
        (a.catalog?.regions ?? []).some(
          (ar) => ar.slug === r.slug && isRegionDeployable(ar, true),
        ),
      ).length;
      map.set(r.slug, { ok, total: synced.length });
    }
    return map;
  }, [selectedAccounts, upCatalog]);

  const effectiveCloudInitOverride =
    cloudInitOverride === "account"
      ? null
      : cloudInitOverride === "cloud_init";

  const selectedEffectiveRegions = useMemo(
    () =>
      selectedAccounts.map((acc) => ({
        acc,
        region: resolveEffectiveRegion({
          explicitRegion: regionOverride,
          accountRegion: acc.region,
          snapshotMode: acc.snapshotMode,
          pinnedSnapshotId: acc.pinnedSnapshotId,
          useCloudInitOverride: effectiveCloudInitOverride,
          accountSnapshots: snapshots.filter((s) => s.accountId === acc.id),
        }),
      })),
    [selectedAccounts, regionOverride, effectiveCloudInitOverride, snapshots],
  );

  // 若所有选中账号解析到同一个有效区域，临时统一机型下拉自动按该区域筛选
  const commonSizeFilterRegion = useMemo(() => {
    if (regionOverride.trim()) return regionOverride.trim().toLowerCase();
    const regs = [
      ...new Set(
        selectedEffectiveRegions
          .map((x) => x.region)
          .filter((r) => r.length > 0),
      ),
    ];
    return regs.length === 1 ? regs[0]! : "";
  }, [regionOverride, selectedEffectiveRegions]);

  const upConflicts = useMemo(() => {
    const list: {
      accountName: string;
      message: string;
      kind: string;
    }[] = [];
    for (const { acc, region } of selectedEffectiveRegions) {
      if ((acc.catalog?.regions?.length ?? 0) === 0 || !region) continue;
      const accCat = resolveCatalogForAccount(null, acc, []);
      const effSize =
        sizeOverride.trim() || acc.size.trim() || settings.defaultSize;
      const issue = checkRegionSizeCompatibility(accCat, region, effSize);
      if (issue) {
        list.push({
          accountName: acc.name,
          message: issue.message,
          kind: issue.kind,
        });
      }
    }
    return list;
  }, [selectedEffectiveRegions, sizeOverride, settings.defaultSize]);

  const suggestedOverrideSize = useMemo(() => {
    if (
      upConflicts.length === 0 ||
      !upConflicts.every((c) => c.kind === "size_unavailable")
    ) {
      return null;
    }
    const targets = selectedEffectiveRegions
      .filter(({ acc, region }) => (acc.catalog?.regions?.length ?? 0) > 0 && Boolean(region))
      .map(({ acc, region }) => ({
        catalog: resolveCatalogForAccount(null, acc, []),
        region,
      }));
    return findCheapestCommonSizeForTargets(targets, upCatalog.sizeMap);
  }, [upConflicts, selectedEffectiveRegions, upCatalog.sizeMap]);

  const parsePositiveInt = (raw: string, min: number, max: number): number | null => {
    const trimmed = raw.trim();
    if (!/^\d+$/.test(trimmed)) return null;
    const n = Number(trimmed);
    if (!Number.isSafeInteger(n) || n < min || n > max) return null;
    return n;
  };
  const parsedTotal =
    mode === "total" ? parsePositiveInt(totalCountText, 1, 2000) : null;
  const parsedUniform =
    mode === "uniform" ? parsePositiveInt(countPerAccountText, 1, 500) : null;
  const countError =
    mode === "total" && parsedTotal === null
      ? "计划总台数须为 1~2000 之间的正整数"
      : mode === "uniform" && parsedUniform === null
        ? "每号创建台数须为 1~500 之间的正整数"
        : "";

  const toggle = (id: string) =>
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );

  const handleStart = async () => {
    if (selectedAccountIds.length === 0) {
      notify.warning("请至少选择一个已配置 Token 的启用账号");
      return;
    }
    if (countError) {
      notify.warning(countError);
      return;
    }
    setSubmitting(true);
    try {
      await agentCall("doPool.up", {
        input: {
          accountIds: selectedAccountIds,
          countMode: mode === "per_account_cfg" ? "per_account" : mode,
          countPerAccount: mode === "uniform" ? (parsedUniform ?? 0) : 0,
          totalCount: mode === "total" ? (parsedTotal ?? 0) : 0,
          tag: null,
          regionOverride: regionOverride.trim() || null,
          sizeOverride: sizeOverride.trim() || null,
          useCloudInitOverride:
            cloudInitOverride === "account"
              ? null
              : cloudInitOverride === "cloud_init",
          autoImportProxies: autoImport,
          importHy2,
          autoSyncClash,
          clashSyncMode,
        },
      });
      notify.success("已提交批量拉起任务，可在任务日志查看实时进度");
      onStarted();
      onClose();
    } catch (e) {
      notify.error("启动批量拉起失败", e);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && !submitting && onClose()}>
      <DialogContent className="max-w-xl max-h-[86vh] flex flex-col">
        <DialogHeader>
          <DialogTitle>批量拉起 DO 节点池</DialogTitle>
          <DialogDescription>
            支持多账号并发分批创建（单号超过 10 台自动每 10 台分批），开机就绪后自动汇总全部公网 IP。
          </DialogDescription>
        </DialogHeader>

        <div className="scroll-slim flex-1 overflow-y-auto space-y-4 py-1 pr-1">
          <div className="space-y-1.5">
            <div className="flex items-center justify-between text-xs text-secondary">
              <span>参与拉起的 DO 账号（{selectedAccountIds.length}/{activeAccounts.length}）</span>
              <div className="flex gap-2">
                <button
                  type="button"
                  className="text-accent hover:underline"
                  onClick={() => setSelectedIds(activeAccounts.map((a) => a.id))}
                >
                  全选
                </button>
                <button
                  type="button"
                  className="text-muted hover:underline"
                  onClick={() => setSelectedIds([])}
                >
                  清空
                </button>
              </div>
            </div>
            <div className="max-h-36 overflow-y-auto scroll-slim rounded-control border border-subtle bg-sunken/50 p-2 space-y-1.5">
              {activeAccounts.length === 0 ? (
                <p className="text-xs text-muted px-1 py-2">暂无可用账号，请先添加并配置 API Token。</p>
              ) : (
                activeAccounts.map((a) => (
                  <label
                    key={a.id}
                    className="flex items-center justify-between gap-2 rounded-chip px-2 py-1 text-xs hover:bg-hover cursor-pointer"
                  >
                    <span className="flex items-center gap-2 min-w-0">
                      <input
                        type="checkbox"
                        className="size-4 accent-accent"
                        checked={selectedIds.includes(a.id)}
                        onChange={() => toggle(a.id)}
                      />
                      <span className="font-medium text-primary truncate">{a.name}</span>
                      <span className="text-muted font-mono">{a.region || "自动"}</span>
                    </span>
                    <span className="text-muted tabular shrink-0">
                      {a.snapshotMode === "cloud_init"
                        ? "cloud-init"
                        : `快照 ${a.snapshotCount}`}
                      {" · "}默认 {a.defaultCount ?? settings.defaultCount} 台
                    </span>
                  </label>
                ))
              )}
            </div>
          </div>

          <div className="grid grid-cols-2 gap-3">
            <Field label="数量分配方式">
              <select
                className={selectClass}
                value={mode}
                onChange={(e) => setMode(e.target.value as typeof mode)}
              >
                <option value="per_account_cfg">按各账号配置数量</option>
                <option value="total">按账号顺序分配总台数</option>
                <option value="uniform">临时统一指定每号台数</option>
              </select>
            </Field>
            {mode === "total" ? (
              <Field label="计划总台数" hint="1~2000">
                <Input
                  type="number"
                  className="tabular"
                  min={1}
                  max={2000}
                  value={totalCountText}
                  onChange={(e) => setTotalCountText(e.target.value)}
                />
                {countError && (
                  <p role="alert" className="text-[11px] text-danger">
                    {countError}
                  </p>
                )}
              </Field>
            ) : mode === "uniform" ? (
              <Field label="每号创建台数" hint="1~500">
                <Input
                  type="number"
                  className="tabular"
                  min={1}
                  max={500}
                  value={countPerAccountText}
                  onChange={(e) => setCountPerAccountText(e.target.value)}
                />
                {countError && (
                  <p role="alert" className="text-[11px] text-danger">
                    {countError}
                  </p>
                )}
              </Field>
            ) : (
              <Field label="受管池标签 (Tag)" hint="全局统一">
                <Input value={settings.defaultTag} disabled readOnly />
              </Field>
            )}
          </div>

          <div className="grid grid-cols-2 gap-3">
            {mode !== "per_account_cfg" && (
              <Field label="受管池标签 (Tag)" hint="全局统一">
                <Input value={settings.defaultTag} disabled readOnly />
              </Field>
            )}
            <Field label="临时统一区域" hint="仅本次生效，留空按各账号配置">
              <DoRegionSelect
                ariaLabel="临时统一区域"
                value={regionOverride}
                onChange={setRegionOverride}
                catalog={upCatalog}
                availabilityMap={regionAvailabilityMap}
                emptyLabel="跟随各账号自身区域"
              />
            </Field>
            <Field label="临时统一机型" hint="仅本次生效，留空按各账号/全局配置">
              <DoSizeSelect
                ariaLabel="临时统一机型"
                value={sizeOverride}
                onChange={setSizeOverride}
                catalog={upCatalog}
                regionSlug={commonSizeFilterRegion}
                emptyLabel="跟随各账号 / 全局默认机型"
              />
            </Field>
            <div className={mode === "per_account_cfg" ? "col-span-2" : undefined}>
              <Field label="镜像策略覆盖">
                <select
                  className={selectClass}
                  value={cloudInitOverride}
                  onChange={(e) =>
                    setCloudInitOverride(e.target.value as typeof cloudInitOverride)
                  }
                >
                  <option value="account">遵循各账号自身配置（默认免快照）</option>
                  <option value="cloud_init">强制免快照 cloud-init 直装（推荐）</option>
                  <option value="snapshot">强制走母机快照（需先构建快照）</option>
                </select>
              </Field>
            </div>
          </div>

          {upConflicts.length > 0 && (
            <div
              role="alert"
              className="space-y-2 rounded-control bg-warn-soft p-3 text-xs text-warn"
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="flex items-center gap-1.5 font-medium">
                  <AlertTriangle className="size-4 shrink-0" />
                  检测到 {upConflicts.length} 个账号的区域与机型可能不兼容
                </span>
                {suggestedOverrideSize && (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    onClick={() => setSizeOverride(suggestedOverrideSize.slug)}
                  >
                    本次临时改用 {suggestedOverrideSize.slug}
                    {suggestedOverrideSize.priceMonthly > 0
                      ? `（${formatMonthlyPrice(suggestedOverrideSize.priceMonthly)}）`
                      : ""}
                  </Button>
                )}
              </div>
              <ul className="space-y-1 pl-5 list-disc">
                {upConflicts.slice(0, 5).map((c) => (
                  <li key={c.accountName}>
                    <span className="font-medium">{c.accountName}</span>：{c.message}
                  </li>
                ))}
                {upConflicts.length > 5 && (
                  <li>另有 {upConflicts.length - 5} 个账号存在类似冲突</li>
                )}
              </ul>
            </div>
          )}

          <div className="space-y-2 rounded-control border border-subtle bg-sunken/50 p-3">
            <div className="text-xs font-medium text-primary">拉起就绪后自动联动</div>
            <Check
              label="自动将就绪节点导入本程序「代理节点」（供账号/窗口直接使用）"
              checked={autoImport}
              set={setAutoImport}
            />
            {autoImport && (
              <div className="pl-6">
                <Check
                  label="同时导入 Hysteria2 节点（默认仅导入 VLESS-Reality）"
                  checked={importHy2}
                  set={setImportHy2}
                />
              </div>
            )}
            <Check
              label="自动同步全部运行中 IP 到本机 Clash Verge Rev Script.js"
              checked={autoSyncClash}
              set={setAutoSyncClash}
            />
            {autoSyncClash && (
              <div className="pl-6">
                <select
                  className={selectClass}
                  value={clashSyncMode}
                  onChange={(e) => setClashSyncMode(e.target.value as "full" | "ips_only")}
                >
                  <option value="full">整体写入完整扩展覆写脚本（带 .js.bak 备份）</option>
                  <option value="ips_only">保留原脚本，仅替换 IP 数组（带 .js.bak 备份）</option>
                </select>
              </div>
            )}
          </div>
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            onClick={() => void handleStart()}
            disabled={submitting || selectedAccountIds.length === 0 || Boolean(countError)}
          >
            {submitting ? "提交中…" : "立即批量拉起"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function DoBuildSnapshotsDialog({
  accounts,
  settings,
  onClose,
  onStarted,
}: {
  accounts: DoAccountView[];
  settings: DoPoolSettings;
  onClose: () => void;
  onStarted: () => void;
}) {
  const eligible = accounts.filter(
    (a) => a.hasApiToken && a.lifecycleStatus === "active",
  );
  const [selectedIds, setSelectedIds] = useState<string[]>(() =>
    eligible.filter((a) => a.enabled).map((a) => a.id),
  );
  const [force, setForce] = useState(false);
  const [regionOverride, setRegionOverride] = useState("");
  const [submitting, setSubmitting] = useState(false);

  const selectedEligible = useMemo(
    () => eligible.filter((a) => selectedIds.includes(a.id)),
    [eligible, selectedIds],
  );
  const selectedEligibleIds = useMemo(
    () => selectedEligible.map((a) => a.id),
    [selectedEligible],
  );
  const buildCatalog = useMemo(
    () =>
      resolvePoolCatalog(
        selectedEligible.length > 0 ? selectedEligible : eligible,
      ),
    [selectedEligible, eligible],
  );
  const buildConflicts = useMemo(() => {
    const out: { accountName: string; message: string }[] = [];
    for (const acc of selectedEligible) {
      if ((acc.catalog?.regions?.length ?? 0) === 0) continue;
      const effRegion = regionOverride.trim() || acc.region.trim() || "sgp1";
      const effSize = acc.size.trim() || settings.defaultSize;
      const issue = checkRegionSizeCompatibility(
        resolveCatalogForAccount(null, acc, []),
        effRegion,
        effSize,
      );
      if (issue) {
        out.push({ accountName: acc.name, message: issue.message });
      }
    }
    return out;
  }, [selectedEligible, regionOverride, settings.defaultSize]);

  const toggle = (id: string) =>
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );

  const handleBuild = async () => {
    if (selectedEligibleIds.length === 0) {
      notify.warning("请至少选择一个 DO 账号");
      return;
    }
    setSubmitting(true);
    try {
      await agentCall("doPool.buildSnapshots", {
        input: {
          accountIds: selectedEligibleIds,
          force,
          regionOverride: regionOverride.trim() || null,
        },
      });
      notify.success("已启动母机快照自动构建任务（无需 SSH，约需 2~4 分钟）");
      onStarted();
      onClose();
    } catch (e) {
      notify.error("启动母机快照构建失败", e);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && !submitting && onClose()}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle>一键自动构建母机快照（免 SSH）</DialogTitle>
          <DialogDescription>
            自动使用当前激活预设密钥创建临时母机 → 安装 sing-box → 安全关机 → 打快照 → 销毁临时母机。
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-3 py-1">
          <div className="max-h-40 overflow-y-auto scroll-slim rounded-control border border-subtle bg-sunken/50 p-2 space-y-1.5">
            {eligible.map((a) => (
              <label
                key={a.id}
                className="flex items-center justify-between gap-2 rounded-chip px-2 py-1 text-xs hover:bg-hover cursor-pointer"
              >
                <span className="flex items-center gap-2 min-w-0">
                  <input
                    type="checkbox"
                    className="size-4 accent-accent"
                    checked={selectedIds.includes(a.id)}
                    onChange={() => toggle(a.id)}
                  />
                  <span className="font-medium text-primary truncate">{a.name}</span>
                  <span className="text-muted font-mono">{a.region || "sgp1"}</span>
                </span>
                <span className="flex items-center gap-1 shrink-0">
                  {a.snapshotStale ? (
                    <Badge variant="warn">密钥过期</Badge>
                  ) : a.snapshotCount > 0 ? (
                    <Badge variant="ok">已有 {a.snapshotCount} 快照</Badge>
                  ) : (
                    <Badge variant="neutral">待构建</Badge>
                  )}
                </span>
              </label>
            ))}
          </div>
          <Field label="覆盖构建区域（可选）" hint="留空按账号自身区域，无区域默认 sgp1">
            <DoRegionSelect
              ariaLabel="覆盖构建区域"
              value={regionOverride}
              onChange={setRegionOverride}
              catalog={buildCatalog}
              emptyLabel="按各账号自身区域（无区域默认 sgp1）"
            />
          </Field>
          {buildConflicts.length > 0 && (
            <div
              role="alert"
              className="space-y-1 rounded-control bg-warn-soft p-2.5 text-xs text-warn"
            >
              <div className="flex items-center gap-1.5 font-medium">
                <AlertTriangle className="size-4 shrink-0" />
                以下账号的目标区域与机型不兼容，构建临时母机可能失败：
              </div>
              <ul className="space-y-0.5 pl-5 list-disc">
                {buildConflicts.slice(0, 4).map((c) => (
                  <li key={c.accountName}>
                    <span className="font-medium">{c.accountName}</span>：{c.message}
                  </li>
                ))}
              </ul>
            </div>
          )}
          <Check
            label="强制覆盖重建（即使目标区域已有快照也重新构建）"
            checked={force}
            set={setForce}
          />
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button onClick={() => void handleBuild()} disabled={submitting}>
            {submitting ? "提交中…" : "开始构建快照"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function DoImportJsonDialog({
  onClose,
  onImported,
}: {
  onClose: () => void;
  onImported: () => void;
}) {
  const [jsonText, setJsonText] = useState("");
  const [importPreset, setImportPreset] = useState(true);
  const [overwriteExisting, setOverwriteExisting] = useState(false);
  const [presetName, setPresetName] = useState("JSON 导入预设");
  const [busy, setBusy] = useState(false);

  const handleImport = async () => {
    if (!jsonText.trim()) {
      notify.warning("请先粘贴 do-accounts.json 内容");
      return;
    }
    setBusy(true);
    try {
      const res = await agentCall("doPool.importJson", {
        input: {
          jsonText,
          importPreset,
          presetName: presetName.trim() || null,
          overwriteExisting,
        },
      });
      notify.success(
        `导入完成：新增 ${res.addedAccounts}，更新 ${res.updatedAccounts}，跳过 ${res.skippedAccounts}${res.presetImported ? "，已导入预设密钥" : ""}`,
        res.warnings.length ? res.warnings.slice(0, 3).join("；") : undefined,
      );
      onImported();
      onClose();
    } catch (e) {
      notify.error("导入 JSON 失败", e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>导入 DO 账号 JSON（兼容 do-accounts.json）</DialogTitle>
          <DialogDescription>
            直接粘贴 do-accounts.json 配置文本。所有 API Token 与预设私钥导入后立即经主密钥加密存储；若旧配置缺失 publicKey，将自动从 privateKey 推算补全。
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-3 py-1">
          <Field label="JSON 内容">
            <Textarea
              rows={10}
              className="font-mono text-xs scroll-slim"
              placeholder='{"defaultTag":"vpn-pool","preset":{...},"accounts":[{"name":"do-1","token":"dop_v1_..."}]}'
              value={jsonText}
              onChange={(e) => setJsonText(e.target.value)}
            />
          </Field>
          <div className="grid grid-cols-2 gap-3">
            <Check
              label="同步导入 preset 密钥段并设为激活"
              checked={importPreset}
              set={setImportPreset}
            />
            <Check
              label="同名账号已存在时覆盖更新"
              checked={overwriteExisting}
              set={setOverwriteExisting}
            />
          </div>
          {importPreset && (
            <Field label="导入预设名称">
              <Input value={presetName} onChange={(e) => setPresetName(e.target.value)} />
            </Field>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button onClick={() => void handleImport()} disabled={busy}>
            {busy ? "导入中…" : "确认导入"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function DoAccountRetireDialog({
  account,
  snapshots,
  onClose,
  onChanged,
}: {
  account: DoAccountView;
  snapshots: DoSnapshotView[];
  onClose: () => void;
  onChanged: () => void;
}) {
  const accSnaps = snapshots.filter((s) => s.accountId === account.id);
  const [purgeProfile, setPurgeProfile] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [busy, setBusy] = useState(false);

  const hasResources =
    account.activeDropletCount > 0 ||
    account.tempMotherCount > 0 ||
    accSnaps.length > 0;

  const handleCleanDroplets = async () => {
    setBusy(true);
    try {
      await agentCall("doPool.down", {
        input: {
          mode: "by_tag",
          accountIds: [account.id],
          tag: null,
          droplets: [],
          includeTempMothers: true,
          removeImportedProxies: true,
        },
      });
      notify.success(`已为「${account.name}」下发实例与临时母机全清`);
      onChanged();
    } catch (e) {
      notify.error("清理实例失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteSnapshot = async (snapshotId: string) => {
    setBusy(true);
    try {
      await agentCall("doPool.deleteSnapshot", {
        input: { accountId: account.id, snapshotId },
      });
      notify.success("已删除云端快照");
      onChanged();
    } catch (e) {
      notify.error("删除快照失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleMarkClosed = async () => {
    setBusy(true);
    try {
      await agentCall("doPool.saveAccount", {
        input: {
          id: account.id,
          name: account.name,
          apiToken: null,
          clearApiToken: true,
          enabled: false,
          lifecycleStatus: "closed",
          region: account.region,
          size: account.size,
          snapshotMode: account.snapshotMode,
          pinnedSnapshotId: account.pinnedSnapshotId,
          defaultCount: account.defaultCount,
          browserEngine: account.browserEngine,
          proxyId: account.proxyId,
          timezoneMode: account.timezoneMode,
          localeMode: account.localeMode,
          timezone: account.timezone,
          locale: account.locale,
          note: account.note,
        },
      });
      notify.success(`已将「${account.name}」标记为已注销归档并清除本地 API Token`);
      onChanged();
      onClose();
    } catch (e) {
      notify.error("归档失败", e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="max-w-xl max-h-[86vh] flex flex-col">
        <DialogHeader>
          <DialogTitle>管理快照与安全注销 · {account.name}</DialogTitle>
          <DialogDescription>
            注销或停用 DO 账号前请先清零 Droplet 与云端 Snapshot（快照按 $0.06/GB/月 持续计费），再在隔离浏览器中吊销 Token 或注销账号。
          </DialogDescription>
        </DialogHeader>

        <div className="scroll-slim flex-1 overflow-y-auto space-y-4 py-1 pr-1">
          {hasResources && (
            <div className="flex items-start gap-2 rounded-control bg-warn-soft p-3 text-xs text-warn">
              <AlertTriangle className="size-4 shrink-0 mt-0.5" />
              <div className="space-y-1">
                <p className="font-medium">检测到该账号云端仍有计费资源</p>
                <p className="tabular">
                  运行中节点 {account.activeDropletCount} 台 · 临时母机 {account.tempMotherCount} 台 · 云端快照 {accSnaps.length} 个
                </p>
              </div>
            </div>
          )}

          <div className="space-y-2 rounded-control border border-subtle bg-sunken/50 p-3">
            <div className="flex items-center justify-between gap-2">
              <span className="text-xs font-medium text-primary">第一步：清理云端计费资源</span>
              <Button
                size="sm"
                variant="outline"
                disabled={busy || !account.hasApiToken}
                onClick={() => void handleCleanDroplets()}
              >
                一键清理全部实例与临时母机
              </Button>
            </div>
            {accSnaps.length === 0 ? (
              <p className="text-xs text-muted">当前无缓存的云端快照。</p>
            ) : (
              <div className="space-y-1.5">
                {accSnaps.map((s) => (
                  <div
                    key={s.snapshotId}
                    className="flex items-center justify-between gap-2 rounded-chip bg-panel px-2.5 py-1.5 text-xs"
                  >
                    <div className="min-w-0">
                      <div className="font-medium text-primary truncate">{s.name}</div>
                      <div className="font-mono text-[11px] text-muted tabular">
                        ID {s.snapshotId} · {s.regions.join(",")} · {(s.sizeGb ?? 0).toFixed(2)} GB
                      </div>
                    </div>
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy || !account.hasApiToken}
                      onClick={() => void handleDeleteSnapshot(s.snapshotId)}
                    >
                      <Trash2 className="size-3.5 text-danger" />
                      删快照
                    </Button>
                  </div>
                ))}
              </div>
            )}
          </div>

          <div className="space-y-2 rounded-control border border-subtle bg-sunken/50 p-3">
            <div className="text-xs font-medium text-primary">第二步：打开该账号隔离 Profile 注销 / 吊销</div>
            <div className="flex flex-wrap gap-2">
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  attempt(async () => {
                    await agentCall("doPool.openAccountBrowser", {
                      input: { accountId: account.id, target: "api" },
                    });
                    notify.info("已启动隔离浏览器并跳转 API Tokens 页面");
                  })
                }
              >
                <ExternalLink className="size-3.5" />
                打开 API Token 页
              </Button>
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  attempt(async () => {
                    await agentCall("doPool.openAccountBrowser", {
                      input: { accountId: account.id, target: "billing" },
                    });
                    notify.info("已启动隔离浏览器并跳转 Billing 账单页");
                  })
                }
              >
                <ExternalLink className="size-3.5" />
                打开 Billing 账单页
              </Button>
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  attempt(async () => {
                    await agentCall("doPool.openAccountBrowser", {
                      input: { accountId: account.id, target: "close_account" },
                    });
                    notify.info("已启动隔离浏览器并跳转账号注销页");
                  })
                }
              >
                <ExternalLink className="size-3.5" />
                打开账号注销页
              </Button>
            </div>
          </div>

          <div className="space-y-2 rounded-control border border-subtle bg-sunken/50 p-3">
            <div className="text-xs font-medium text-primary">第三步：本地归档或移除记录</div>
            <Check
              label={`彻底删除时同时清除本地浏览器 Profile 目录（${account.profileRel}）`}
              checked={purgeProfile}
              set={setPurgeProfile}
            />
            <div className="flex flex-wrap gap-2 pt-1">
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() => void handleMarkClosed()}
              >
                标记为已注销归档（清空 Token，保留历史备注）
              </Button>
              <Button
                size="sm"
                variant="danger"
                disabled={busy}
                onClick={() => setConfirmDelete(true)}
              >
                彻底删除本地记录
              </Button>
            </div>
          </div>
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={busy}>
            关闭
          </Button>
        </DialogFooter>

        {confirmDelete && (
          <Confirm
            title={`确认删除 DO 账号「${account.name}」？`}
            label="确认删除"
            danger
            onCancel={() => setConfirmDelete(false)}
            onConfirm={async () => {
              await agentCall("doPool.removeAccount", {
                input: { id: account.id, purgeProfile },
              });
              notify.success(`已删除 DO 账号「${account.name}」`);
              onChanged();
              onClose();
            }}
          >
            <p>
              仅删除本地账号配置、加密 Token 与缓存记录，不会自动销毁云端未清理的实例或快照。
            </p>
            {purgeProfile && (
              <p className="text-danger">
                同时将永久删除磁盘上的隔离浏览器 Profile 目录（{account.profileRel}）。
              </p>
            )}
          </Confirm>
        )}
      </DialogContent>
    </Dialog>
  );
}
