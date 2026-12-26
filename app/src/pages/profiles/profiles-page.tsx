import * as React from "react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { Page, PageHeader, PageBody } from "@/components/layout/page";
import { useProfileScanState } from "@/store/selectors";
import { useKeeperStore } from "@/store/keeperStore";
import { profileKey } from "@/store/profileUpdates";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { Label } from "@/components/ui/label";
import { Badge } from "@/components/ui/badge";
import { EmptyState } from "@/components/ui/empty-state";
import { Card } from "@/components/ui/card";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { formatBytes } from "@/lib/format";
import { notify } from "@/lib/notify";
import { cn } from "@/lib/utils";
import {
  HardDrive,
  Eraser,
  ArchiveRestore,
  Archive,
  Trash2,
  RefreshCw,
  AlertTriangle,
  Loader2,
  FolderOpen,
  DatabaseBackup,
} from "lucide-react";
import { ProfileActionDialog, type ProfileActionKind } from "./profile-action-dialog";
import { narrowCleanCacheResult as narrowCleanResult } from "./clean-result";
import type { ProfileInfo, ProfileKind, ProfileKindSummary } from "@/ipc/types";

type KindFilter = "all" | ProfileKind;

const KIND_LABELS: Record<ProfileKind, string> = {
  chatgpt: "ChatGPT",
  "temporary-window": "临时窗口",
  icloud: "iCloud",
  do: "DO",
};

/// 有归属的 Profile 只能在所属功能里删除；这里给出去哪里删。
const DELETE_HINT: Record<ProfileKind, string> = {
  chatgpt: "在 ChatGPT → 账号 中删除账号时处理",
  "temporary-window": "在临时窗口页移入回收站后删除",
  icloud: "在 iCloud 页删除账号时勾选删除 Profile",
  do: "在 DO 节点池删除账号时勾选删除 Profile",
};

function ownerText(profile: ProfileInfo): string {
  if (profile.archived) return "已归档";
  if (!profile.linked) return "无归属";
  return profile.accountLabels.join(", ") || profile.accountIds.join(", ");
}

export function ProfilesPage() {
  const { scan, scanning, failed, request } = useProfileScanState();
  const runOperation = useKeeperStore((s) => s.runOperation);

  const [kindFilter, setKindFilter] = React.useState<KindFilter>("all");
  const [showOrphansOnly, setShowOrphansOnly] = React.useState(false);
  const [actionDialog, setActionDialog] = React.useState<{
    kind: ProfileActionKind;
    profile?: ProfileInfo;
  } | null>(null);

  // 批量操作进行中禁止重复提交：每一项都是真实的磁盘操作，重复提交会叠加。
  const [runningBulk, setRunningBulk] = React.useState(false);

  React.useEffect(() => {
    if (scan === null && !scanning && !failed) {
      void request();
    }
  }, [scan, scanning, failed, request]);

  // 临时窗口、iCloud、DO 在各自页面删除时不会更新这里的快照。每次进入页面都在后台重扫一次，
  // 旧数据先照常显示，避免对已删除的条目再做操作。首次进入由上面的扫描负责。
  const hadSnapshotOnMount = React.useRef(scan !== null);
  React.useEffect(() => {
    if (hadSnapshotOnMount.current) void request();
  }, [request]);

  if (failed) {
    return (
      <Page>
        <PageHeader title="Profile" description="所有浏览器 Profile 的磁盘占用、状态与缓存清理" />
        <PageBody className="pb-20">
          <EmptyState
            icon={<AlertTriangle className="text-warn" />}
            title="扫描失败"
            description="扫描数据目录时发生错误，这里既不代表有也不代表没有 Profile。"
            action={
              <Button onClick={() => void request()} disabled={scanning}>
                {scanning && <Loader2 className="mr-2 size-4 animate-spin" />}
                重试扫描
              </Button>
            }
          />
        </PageBody>
      </Page>
    );
  }

  const filterKind = kindFilter === "all" ? undefined : kindFilter;
  const visibleSummaries: ProfileKindSummary[] =
    scan?.kinds.filter((k) => !filterKind || k.kind === filterKind) ?? [];
  // 没有按类型汇总时（旧版核心）退回总数，否则「清理全部缓存」会一直不可用。
  const cleanableBytes =
    visibleSummaries.length > 0
      ? visibleSummaries.reduce((total, k) => total + k.cacheBytes, 0)
      : filterKind
        ? (scan?.profiles ?? [])
            .filter((p) => p.kind === filterKind)
            .reduce((total, p) => total + p.cacheBytes, 0)
        : scan?.totals.cacheBytes ?? 0;
  const chatgptOrphans = scan?.orphans.filter((p) => p.kind === "chatgpt") ?? [];
  const visibleOrphans =
    scan?.orphans.filter((p) => !filterKind || p.kind === filterKind) ?? [];

  const handleBulkAction = async (kind: "clean" | "archive" | "purge") => {
    setRunningBulk(true);
    let succeeded = 0;
    let failedCount = 0;
    let skipped = 0;

    try {
      if (kind === "clean") {
        const op = await runOperation("profiles.cleanCache", {
          scope: "all",
          ...(filterKind ? { kind: filterKind } : {}),
        });
        const outcome = narrowCleanResult(op.result);

        if (!outcome) {
          // 结果里没有可识别的字段，只能陈述「跑完了」。
          // 说成「已清理全部缓存」在结果实际是「全部跳过」时是错的，而用户会据此以为
          // 磁盘已经腾出来了。
          notify.info("清理任务已完成", "后台没有返回可核对的清理明细");
        } else if (outcome.failedKinds.length > 0) {
          // 有整类没能处理时不能报「完成」：用户会以为那一类也清过了。
          const done =
            outcome.profilesCleaned > 0
              ? `已清理 ${outcome.profilesCleaned} 个，释放 ${formatBytes(outcome.freedBytes)}。`
              : "";
          notify.warning(
            "部分类型未能清理",
            `${done}${outcome.failedKinds.map((k) => `${k.name}：${k.reason}`).join("；")}`
          );
        } else if (outcome.profilesCleaned > 0) {
          const freed = formatBytes(outcome.freedBytes);
          notify.success(
            "清理完成",
            outcome.skipped.length > 0
              ? `清理 ${outcome.profilesCleaned} 个，释放 ${freed}；跳过使用中 ${outcome.skipped.length} 个`
              : `清理 ${outcome.profilesCleaned} 个，释放 ${freed}；登录状态未受影响`
          );
        } else if (outcome.skipped.length > 0) {
          notify.warning(
            "未清理任何缓存",
            `${outcome.skipped.length} 个 Profile 正被浏览器或运行中的任务使用，已跳过`
          );
        } else {
          notify.info("没有可清理的缓存", "当前所有 Profile 都没有可回收的缓存文件");
        }
      } else {
        // 孤儿的批量归档 / 删除。归档只对 ChatGPT 有意义：其它类型还原后没有记录可以接回。
        const pool = kind === "archive" ? chatgptOrphans : visibleOrphans;
        const targets = pool.filter((p) => !p.busy);
        skipped = pool.length - targets.length;

        let firstError: unknown = null;
        for (const target of targets) {
          try {
            if (kind === "archive") {
              await runOperation("profiles.archiveOrphan", { name: target.name });
            } else if (target.kind === "chatgpt") {
              await runOperation("profiles.purgeOrphan", { name: target.name });
            } else {
              await runOperation("profiles.purgeOwnedOrphan", { kind: target.kind, name: target.name });
            }
            succeeded++;
          } catch (error) {
            failedCount++;
            firstError ??= error;
          }
        }

        const action = kind === "archive" ? "归档" : "永久删除";
        const skippedTail = skipped > 0 ? `，跳过使用中 ${skipped} 个` : "";

        if (failedCount > 0) {
          // 部分失败必须报错并带上第一个稳定错误码：报成功会让用户以为清干净了。
          notify.error(
            `${action}部分失败：成功 ${succeeded} 个，失败 ${failedCount} 个${skippedTail}`,
            firstError ?? undefined
          );
        } else if (succeeded > 0) {
          notify.success(`${action}完成`, `共 ${succeeded} 个孤儿 Profile${skippedTail}`);
        } else if (skipped > 0) {
          notify.warning(`未执行${action}`, `${skipped} 个孤儿 Profile 正被使用，已全部跳过`);
        } else {
          notify.info("没有可处理的孤儿 Profile");
        }
      }
    } catch (e) {
      notify.error("操作失败", e);
    } finally {
      setRunningBulk(false);
    }
  };

  const allRows = scan ? [...scan.profiles, ...(scan.archives ?? [])] : [];
  const rows = allRows.filter(
    (p) => (!filterKind || p.kind === filterKind) && (!showOrphansOnly || (!p.linked && !p.archived))
  );

  const openBackups = async () => {
    if (!scan?.backups) return;
    try {
      await revealItemInDir(scan.backups.path);
    } catch (error) {
      notify.error("无法打开备份目录", error);
    }
  };

  return (
    <Page>
      <PageHeader
        title="Profile"
        description="所有浏览器 Profile 的磁盘占用与状态。清理只删除可自动重建的缓存，不影响任何账号的登录状态。"
        actions={
          <Button variant="outline" size="sm" onClick={() => void request()} disabled={scanning} className="h-8 text-xs gap-1.5">
            <RefreshCw className={cn("size-3.5", scanning && "animate-spin")} />
            扫描
          </Button>
        }
      />

      <PageBody className="pb-20 space-y-5">
        {/* 按类型汇总；点击卡片等同于切换下方的类型筛选 */}
        <div className="grid grid-cols-2 xl:grid-cols-4 gap-3">
          {(scan?.kinds ?? []).map((k) => (
            <button
              key={k.kind}
              type="button"
              onClick={() => setKindFilter(kindFilter === k.kind ? "all" : k.kind)}
              className={cn(
                "text-left rounded-panel border bg-panel p-4 transition-colors hover:border-line",
                kindFilter === k.kind ? "border-accent" : "border-subtle"
              )}
            >
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs font-medium text-muted">{k.label}</span>
                <span className="text-xs text-muted tabular">{k.count} 个</span>
              </div>
              {k.error ? (
                <div className="mt-2 text-xs text-warn" title={k.error}>
                  扫描失败：{k.error}
                </div>
              ) : (
                <>
                  <div className="metric tabular text-primary mt-1">{formatBytes(k.bytes)}</div>
                  <div className="mt-1 flex flex-wrap gap-x-3 text-xs text-secondary">
                    <span>
                      可清理 <span className="text-info tabular">{formatBytes(k.cacheBytes)}</span>
                    </span>
                    {k.busy > 0 && <span>使用中 {k.busy}</span>}
                    {k.orphans > 0 && <span className="text-warn">孤儿 {k.orphans}</span>}
                    {k.trashCount > 0 && <span>回收站 {formatBytes(k.trashBytes)}</span>}
                  </div>
                </>
              )}
            </button>
          ))}
        </div>

        {scan && (
          <p className="text-xs text-secondary">
            共 {scan.totals.profiles} 个 Profile，占用 {formatBytes(scan.totals.bytes)}，其中可清理缓存{" "}
            {formatBytes(scan.totals.cacheBytes)}。
            {scan.totals.archiveCount > 0 &&
              ` ChatGPT 归档 ${scan.totals.archiveCount} 个 · ${formatBytes(scan.totals.archiveBytes)}（还原后回到原目录，不会重新创建已删除的账号）。`}
          </p>
        )}
        {scanning && scan && <p className="text-xs text-muted">正在后台更新目录统计，已完成的清理和删除可继续操作。</p>}

        {/* 操作栏 */}
        <div className="flex flex-wrap items-center justify-between gap-3 p-3 rounded-panel border border-subtle bg-panel">
          <div className="flex flex-wrap items-center gap-4">
            <Tabs value={kindFilter} onValueChange={(v) => setKindFilter(v as KindFilter)}>
              <TabsList>
                <TabsTrigger value="all">全部</TabsTrigger>
                {(Object.keys(KIND_LABELS) as ProfileKind[]).map((k) => (
                  <TabsTrigger key={k} value={k}>{KIND_LABELS[k]}</TabsTrigger>
                ))}
              </TabsList>
            </Tabs>
            <div className="flex items-center gap-2">
              <Switch id="show-orphans" checked={showOrphansOnly} onCheckedChange={setShowOrphansOnly} />
              <Label htmlFor="show-orphans" className="text-xs text-secondary cursor-pointer">
                仅显示孤儿
              </Label>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="outline"
              size="sm"
              onClick={() => setActionDialog({ kind: "clean-all" })}
              disabled={runningBulk || !scan || cleanableBytes === 0}
              className="h-8 text-xs gap-1.5"
            >
              {runningBulk ? <Loader2 className="size-3.5 animate-spin" /> : <Eraser className="size-3.5" />}
              {filterKind ? `清理${KIND_LABELS[filterKind]}缓存` : "清理全部缓存"}
            </Button>
            {(!filterKind || filterKind === "chatgpt") && (
              <Button
                variant="outline"
                size="sm"
                onClick={() => setActionDialog({ kind: "archive-all" })}
                disabled={runningBulk || chatgptOrphans.length === 0}
                className="h-8 text-xs gap-1.5"
              >
                <ArchiveRestore className="size-3.5" />
                归档 ChatGPT 孤儿
              </Button>
            )}
            <Button
              variant="outline"
              size="sm"
              className="h-8 text-xs gap-1.5 text-danger hover:text-danger-content hover:bg-danger"
              onClick={() => setActionDialog({ kind: "purge-all" })}
              disabled={runningBulk || visibleOrphans.length === 0}
            >
              <Trash2 className="size-3.5" />
              彻底删除孤儿
            </Button>
          </div>
        </div>

        {!scan && !scanning ? (
          <EmptyState icon={<HardDrive />} title="就绪" description="点击右上角扫描加载数据" />
        ) : scanning && !scan ? (
          <div className="flex items-center justify-center py-20 text-muted">
            <Loader2 className="size-8 animate-spin" />
          </div>
        ) : rows.length === 0 ? (
          <EmptyState
            icon={<HardDrive />}
            title="暂无 Profile"
            description={showOrphansOnly ? "没有找到孤儿数据" : "该类型还没有创建过 Profile"}
          />
        ) : (
          <div className="rounded-panel border border-subtle overflow-hidden">
            <table aria-label="Profile 列表" className="w-full text-sm">
              <thead className="bg-sunken/70 border-b border-subtle">
                <tr>
                  <th className="text-left font-normal text-muted px-4 py-2 w-24">类型</th>
                  <th className="text-left font-normal text-muted px-4 py-2">归属</th>
                  <th className="text-left font-normal text-muted px-4 py-2 w-24">状态</th>
                  <th className="text-right font-normal text-muted px-4 py-2 w-24">体积</th>
                  <th className="text-right font-normal text-muted px-4 py-2 w-24">可清理</th>
                  <th className="text-right font-normal text-muted px-4 py-2 w-32">操作</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-subtle bg-panel">
                {rows.map((p) => (
                  <ProfileRow
                    key={`${p.archived ? "archive" : "active"}:${profileKey(p)}`}
                    profile={p}
                    disabled={runningBulk}
                    onAction={(kind) => setActionDialog({ kind, profile: p })}
                  />
                ))}
              </tbody>
            </table>
          </div>
        )}

        {scan?.backups && (
          <Card className="p-4 flex flex-wrap items-center justify-between gap-3">
            <div className="flex items-start gap-3">
              <DatabaseBackup className="size-4 mt-0.5 text-muted" />
              <div className="space-y-0.5">
                <div className="text-sm text-primary">
                  数据库备份 {scan.backups.count} 份 · {formatBytes(scan.backups.bytes)}
                </div>
                <p className="text-xs text-secondary">
                  数据库升级与安装更新前自动生成，各保留最近 3 份。备份是数据出问题时的退路，这里不提供删除。
                </p>
              </div>
            </div>
            <Button variant="outline" size="sm" className="h-8 text-xs gap-1.5" onClick={() => void openBackups()}>
              <FolderOpen className="size-3.5" />
              打开目录
            </Button>
          </Card>
        )}
      </PageBody>

      <ProfileActionDialog
        state={actionDialog}
        kindFilter={filterKind}
        onClose={() => setActionDialog(null)}
        onBulkAction={handleBulkAction}
      />
    </Page>
  );
}

function ProfileRow({
  profile: p,
  disabled,
  onAction,
}: {
  profile: ProfileInfo;
  disabled: boolean;
  onAction: (kind: ProfileActionKind) => void;
}) {
  const orphan = !p.linked && !p.archived;
  return (
    <tr className={cn(p.archived && "opacity-70")}>
      <td className="px-4 py-2 text-xs text-secondary">{KIND_LABELS[p.kind]}</td>
      <td className="px-4 py-2 max-w-0">
        <div className={cn("truncate", p.linked ? "text-primary" : "text-muted")} title={ownerText(p)}>
          {ownerText(p)}
        </div>
        <div className="truncate text-2xs text-muted font-mono" title={p.name}>{p.name}</div>
      </td>
      <td className="px-4 py-2">
        <div className="flex flex-wrap gap-1">
          {p.archived && <Badge variant="outline" className="text-2xs">已归档</Badge>}
          {orphan && <Badge variant="warn" className="text-2xs">孤儿</Badge>}
          {p.busy ? (
            <Badge variant="info" className="text-2xs">使用中</Badge>
          ) : (
            !p.archived && !orphan && <span className="text-xs text-muted">空闲</span>
          )}
        </div>
      </td>
      <td className="px-4 py-2 text-right tabular text-primary">{formatBytes(p.bytes)}</td>
      <td className="px-4 py-2 text-right tabular text-info">{formatBytes(p.cacheBytes)}</td>
      <td className="px-4 py-1.5">
        <div className="flex justify-end gap-1">
          <IconAction
            label={p.busy ? "使用中，关闭后可清理" : "清理缓存"}
            disabled={p.archived || p.busy || disabled || p.cacheBytes === 0}
            onClick={() => onAction("clean")}
          >
            <Eraser className="size-4" />
          </IconAction>
          {p.kind === "chatgpt" && (orphan || p.archived) && (
            <IconAction
              label={p.archived ? "还原" : "归档"}
              disabled={p.busy || disabled}
              onClick={() => onAction(p.archived ? "restore" : "archive")}
            >
              {p.archived ? <ArchiveRestore className="size-4" /> : <Archive className="size-4" />}
            </IconAction>
          )}
          {orphan || p.archived ? (
            <IconAction
              label="彻底删除"
              danger
              disabled={p.busy || disabled}
              onClick={() => onAction(p.archived ? "purge-archive" : "purge")}
            >
              <Trash2 className="size-4" />
            </IconAction>
          ) : (
            <Tooltip>
              <TooltipTrigger asChild>
                <span className="inline-flex size-8 items-center justify-center text-muted/50">
                  <Trash2 className="size-4" />
                </span>
              </TooltipTrigger>
              <TooltipContent>{DELETE_HINT[p.kind]}</TooltipContent>
            </Tooltip>
          )}
        </div>
      </td>
    </tr>
  );
}

function IconAction({
  label,
  disabled,
  danger,
  onClick,
  children,
}: {
  label: string;
  disabled: boolean;
  danger?: boolean;
  onClick: () => void;
  children: React.ReactNode;
}) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span className="inline-block">
          <Button
            variant="ghost"
            size="icon-sm"
            className={cn(danger && "text-danger hover:text-danger-content hover:bg-danger")}
            onClick={onClick}
            disabled={disabled}
            aria-label={label}
          >
            {children}
          </Button>
        </span>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}
