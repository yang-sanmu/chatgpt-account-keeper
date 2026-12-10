import { memo, useCallback, useState } from "react";
import {
  AlertTriangle,
  Check,
  Copy,
  Eraser,
  ExternalLink,
  Folder,
  FolderInput,
  Globe,
  Loader2,
  Pencil,
  Plus,
  Square,
  Trash2,
} from "lucide-react";
import { Badge, type BadgeProps } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { RelativeTime } from "@/components/ui/relative-time";
import { StatusDot, type StatusDotProps } from "@/components/ui/status-dot";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import type { ProxyNode, TemporaryWindowGroup, TemporaryWindowResult } from "@/ipc/types";
import { formatDateTime } from "@/lib/format";
import { cn } from "@/lib/utils";
import { windowLinkedAccounts } from "./linked-accounts";
import { LinkedAccountsSlot } from "./linked-accounts-slot";
import { UNGROUPED_LABEL } from "./window-groups";

type RegionMode = "auto" | "fixed";
type BrowserEngine = "chrome" | "edge";

function formatLatencyBadge(ms: number | null, ok: boolean | null) {
  if (ok === false) return <span className="text-2xs text-danger tabular">测速失败</span>;
  if (ok !== true || ms === null) return null;
  const colorClass = ms < 200 ? "text-ok" : ms < 500 ? "text-warn" : "text-danger";
  return <span className={cn("font-mono text-2xs tabular", colorClass)}>{ms}ms</span>;
}

export interface TemporaryWindowCardProps {
  window: TemporaryWindowResult;
  node: ProxyNode | undefined;
  nodeDisplayName: string;
  isBusy: boolean;
  isProbing: boolean;
  disabled: boolean;
  connectionConnected: boolean;
  siteFilter: string;
  accountFilter: string;
  normalizedQuery: string;
  showGroupBadge: boolean;
  groupName: string | null;
  groups: readonly TemporaryWindowGroup[];
  selectionMode: boolean;
  selected: boolean;
  onToggleSelect: (windowId: string) => void;
  onOpen: (window: TemporaryWindowResult) => void;
  onClose: (window: TemporaryWindowResult) => void;
  onDetectRegion: (window: TemporaryWindowResult) => void;
  onEdit: (window: TemporaryWindowResult) => void;
  onClearData: (window: TemporaryWindowResult) => void;
  onRemove: (window: TemporaryWindowResult) => void;
  onMoveToGroup: (windowId: string, groupId: string | null) => void;
  onCreateGroupAndMove: (windowId: string, windowName: string) => void;
  onCopyText: (label: string, text: string) => void;
}

function getStatusMeta(window: TemporaryWindowResult, isBusy: boolean): {
  label: string;
  dot: NonNullable<StatusDotProps["status"]>;
  badgeVariant: NonNullable<BadgeProps["variant"]>;
  cardBorderClass: string;
} {
  if (isBusy) return { label: "处理中", dot: "busy", badgeVariant: "info", cardBorderClass: "border-accent/60 ring-1 ring-accent/25" };
  if (window.state === "close_failed") return { label: "关闭失败", dot: "failed", badgeVariant: "danger", cardBorderClass: "border-danger/60 ring-1 ring-danger/25" };
  if (window.state === "open") return { label: "已打开", dot: "ok", badgeVariant: "ok", cardBorderClass: "border-ok/50 ring-1 ring-ok/20" };
  return { label: "已关闭", dot: "unknown", badgeVariant: "neutral", cardBorderClass: "border-subtle hover:border-line" };
}

export const TemporaryWindowCard = memo(function TemporaryWindowCard({
  window,
  node,
  nodeDisplayName,
  isBusy,
  isProbing,
  disabled,
  connectionConnected,
  siteFilter,
  accountFilter,
  normalizedQuery,
  showGroupBadge,
  groupName,
  groups,
  selectionMode,
  selected,
  onToggleSelect,
  onOpen,
  onClose,
  onDetectRegion,
  onEdit,
  onClearData,
  onRemove,
  onMoveToGroup,
  onCreateGroupAndMove,
  onCopyText,
}: TemporaryWindowCardProps) {
  const [moveMenuOpen, setMoveMenuOpen] = useState(false);

  const unavailable = !node || node.missing || !node.enabled;
  const isClosed = window.state === "closed";
  const canLiveEdit = window.state === "open";
  const canEdit = !disabled && !isBusy && (isClosed || canLiveEdit);
  const engine: BrowserEngine = window.browserEngine === "edge" ? "edge" : "chrome";
  const statusMeta = getStatusMeta(window, isBusy);
  const timezoneMode: RegionMode = window.timezoneMode ?? "auto";
  const localeMode: RegionMode = window.localeMode ?? "auto";
  const fullyFixed = timezoneMode === "fixed" && localeMode === "fixed";
  const fullyAuto = timezoneMode === "auto" && localeMode === "auto";
  const modeLabel = fullyFixed
    ? "固定"
    : fullyAuto
      ? "自动"
      : timezoneMode === "fixed"
        ? "时区固定 · 语言自动"
        : "时区自动 · 语言固定";
  const linkedAccounts = windowLinkedAccounts(window);
  const currentGroupId = window.groupId ?? null;
  const handleEditClick = useCallback(() => onEdit(window), [onEdit, window]);
  const handleCopyAccount = useCallback(
    (account: string) => onCopyText("关联账号", account),
    [onCopyText]
  );
  const handleCopyAllAccounts = useCallback(
    (text: string) => onCopyText("全部关联账号", text),
    [onCopyText]
  );

  return (
    <article
      aria-label={`临时窗口 ${window.name}`}
      className={cn(
        "flex flex-col rounded-panel border bg-panel shadow-panel transition-colors [contain:layout_style]",
        selectionMode && selected ? "border-accent ring-2 ring-accent/35" : statusMeta.cardBorderClass
      )}
    >
      <div className="flex items-start justify-between gap-2 px-3.5 pt-3 pb-2">
        <div className="flex min-w-0 flex-1 items-start gap-2">
          {selectionMode && (
            <Checkbox
              aria-label={`选择窗口 ${window.name}`}
              checked={selected}
              onCheckedChange={() => onToggleSelect(window.id)}
              className="mt-1 shrink-0"
            />
          )}
          <div className="min-w-0 flex-1">
            <h2 className="truncate text-base font-semibold leading-snug text-primary" title={window.name}>
              {window.name}
            </h2>
            <p className="mt-0.5 truncate text-xs text-muted" title={window.note || undefined}>
              {window.note || "未填写备注"}
            </p>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {window.pendingProxyExtensionCheck && (
            <Tooltip>
              <TooltipTrigger asChild>
                <span
                  role="img"
                  aria-label="检测到代理扩展，首次打开将仅进入 chrome://extensions"
                  title="检测到代理扩展：停用代理扩展前打开将仅进入 chrome://extensions，停用并关闭窗口后再访问主页。"
                  className="inline-flex size-5 items-center justify-center rounded-chip border border-warn/50 bg-warn-soft/60 text-warn"
                >
                  <AlertTriangle className="size-3" />
                </span>
              </TooltipTrigger>
              <TooltipContent className="max-w-xs text-xs leading-relaxed">
                检测到代理扩展：停用代理扩展前打开将仅进入 chrome://extensions，停用并关闭窗口后再访问主页。
              </TooltipContent>
            </Tooltip>
          )}
          <Badge
            variant={engine === "edge" ? "info" : "neutral"}
            title={`浏览器内核：${engine === "edge" ? "Microsoft Edge" : "Google Chrome"}`}
            className="shrink-0 px-1.5 py-0.5 text-2xs font-medium leading-none"
          >
            {engine === "edge" ? "Edge" : "Chrome"}
          </Badge>
          <Badge variant={statusMeta.badgeVariant} className="shrink-0 gap-1.5 px-1.5 py-0.5 text-2xs font-medium leading-none">
            <StatusDot status={statusMeta.dot} className="size-1.5" />
            {statusMeta.label}
          </Badge>
        </div>
      </div>

      <div className="flex flex-1 flex-col gap-2 px-3.5 pb-2.5 text-xs">
        <div className="space-y-1.5">
          {showGroupBadge && (
            <div className="flex items-center justify-between gap-2">
              <span className="shrink-0 text-muted">所属分组</span>
              <span
                className="inline-flex max-w-[180px] items-center gap-1 truncate rounded-sm border border-subtle bg-sunken/70 px-1.5 py-px text-2xs text-secondary"
                title={groupName ?? UNGROUPED_LABEL}
              >
                <Folder className="size-2.5 shrink-0 text-muted" />
                <span className="truncate">{groupName ?? UNGROUPED_LABEL}</span>
              </span>
            </div>
          )}

          <div className="flex items-center justify-between gap-2">
            <span className="shrink-0 text-muted">出口节点</span>
            <div className="flex min-w-0 items-center gap-1.5">
              {!unavailable && node && formatLatencyBadge(node.latencyMs, node.latencyOk)}
              <span className={cn("truncate font-medium", unavailable ? "text-danger" : "text-primary")} title={nodeDisplayName}>
                {nodeDisplayName}
              </span>
            </div>
          </div>

          <div className="flex items-center justify-between gap-3">
            <span className="shrink-0 text-muted">默认主页</span>
            {window.homepage ? (
              <span className="truncate font-mono text-2xs text-secondary" title={window.homepage}>
                {window.homepage}
              </span>
            ) : (
              <span className="truncate text-2xs text-muted">新标签页（留空）</span>
            )}
          </div>
        </div>

        <LinkedAccountsSlot
          windowName={window.name}
          linkedAccounts={linkedAccounts}
          siteFilter={siteFilter}
          accountFilter={accountFilter}
          normalizedQuery={normalizedQuery}
          canEdit={canEdit}
          onEdit={handleEditClick}
          onCopyAccount={handleCopyAccount}
          onCopyAllAccounts={handleCopyAllAccounts}
        />

        <div className="rounded-control border border-subtle/70 bg-sunken/70 px-2.5 py-2 space-y-1">
          <div className="flex items-center justify-between gap-2">
            <div className="flex shrink-0 items-center gap-1.5">
              <span className="text-2xs text-muted">时区环境</span>
              <span
                className={cn(
                  "rounded-sm border px-1 py-px text-2xs leading-none",
                  fullyAuto ? "border-subtle bg-panel text-muted" : "border-accent/30 bg-accent-soft text-accent"
                )}
              >
                {modeLabel}
              </span>
            </div>
            <div className="flex min-w-0 items-center gap-1.5">
              <span className="truncate font-mono text-2xs text-primary">
                {window.timezone || (timezoneMode === "auto" ? "待探测" : "未设置")}
              </span>
              {window.locale && (
                <span className="shrink-0 rounded-sm bg-panel px-1 py-px font-mono text-2xs text-muted border border-subtle">
                  {window.locale}
                </span>
              )}
            </div>
          </div>

          <div className="flex items-center justify-between gap-2">
            <span className="shrink-0 text-2xs text-muted">出口 IP</span>
            {window.exitIp ? (
              <button
                type="button"
                onClick={() => onCopyText("出口 IP", window.exitIp!)}
                title={`${window.exitIp} (点击复制)`}
                className="group inline-flex items-center gap-1 font-mono text-2xs tabular text-secondary hover:text-accent transition-colors"
              >
                <span>{window.exitIp}</span>
                <Copy className="size-2.5 opacity-0 transition-opacity group-hover:opacity-70" />
              </button>
            ) : (
              <span className="font-mono text-2xs text-muted">—</span>
            )}
          </div>

          <div className="flex items-center justify-between gap-2 border-t border-subtle/60 pt-1 text-2xs text-muted">
            <span
              className="truncate"
              title={!fullyFixed && window.detectedAt ? `上次探测：${formatDateTime(window.detectedAt, { seconds: true })}` : undefined}
            >
              {fullyFixed
                ? "固定时区与语言，打开时不探测"
                : window.detectedAt
                  ? <>探测于 <RelativeTime value={window.detectedAt} /></>
                  : fullyAuto
                    ? "保存及打开时自动探测"
                    : timezoneMode === "auto"
                      ? "保存及打开时探测时区"
                      : "保存及打开时探测语言"}
            </span>
            {!isClosed && (
              <span
                className="shrink-0 text-warn"
                title={
                  canLiveEdit
                    ? "运行中可编辑名称、分组、备注与关联账号；修改节点、环境、清理或删除需先关闭窗口"
                    : "关闭窗口后可编辑、清理浏览数据或删除"
                }
              >
                {canLiveEdit ? "可改关联账号" : "关闭后可改配"}
              </span>
            )}
          </div>
        </div>
      </div>

      <div className="mt-auto flex items-center justify-between gap-1.5 border-t border-subtle bg-sunken/40 px-2.5 py-1.5">
        {isClosed ? (
          <Button size="sm" className="h-7 px-2.5 text-xs gap-1.5" disabled={disabled || isBusy || unavailable} onClick={() => onOpen(window)}>
            {isBusy && !isProbing ? <Loader2 className="size-3.5 animate-spin" /> : <ExternalLink className="size-3.5" />}
            打开
          </Button>
        ) : (
          <Button
            size="sm"
            variant={window.state === "close_failed" ? "danger" : "outline"}
            className="h-7 px-2.5 text-xs gap-1.5"
            disabled={!connectionConnected || isBusy}
            onClick={() => onClose(window)}
          >
            {isBusy ? <Loader2 className="size-3.5 animate-spin" /> : <Square className="size-3" />}
            {window.state === "close_failed" ? "重试关闭" : "关闭"}
          </Button>
        )}

        <div className="flex items-center gap-0.5">
          {/* 懒渲染分组下拉菜单：关闭态零菜单 DOM 节点 */}
          <DropdownMenu open={moveMenuOpen} onOpenChange={setMoveMenuOpen}>
            <DropdownMenuTrigger asChild>
              <Button size="icon-sm" variant="ghost" className="size-7" aria-label="移动分组" title="移动到其他分组" disabled={disabled || isBusy}>
                <FolderInput className="size-3.5" />
              </Button>
            </DropdownMenuTrigger>
            {moveMenuOpen && (
              <DropdownMenuContent align="end" className="w-44 max-h-64 overflow-y-auto scroll-slim">
                <DropdownMenuLabel className="text-2xs font-medium text-muted">移动到分组</DropdownMenuLabel>
                <DropdownMenuItem className="gap-2 text-xs" disabled={currentGroupId === null} onSelect={() => onMoveToGroup(window.id, null)}>
                  <Check className={cn("size-3.5 shrink-0 text-accent", currentGroupId === null ? "opacity-100" : "opacity-0")} />
                  <span className="truncate">{UNGROUPED_LABEL}</span>
                </DropdownMenuItem>
                {groups.map((group) => (
                  <DropdownMenuItem
                    key={group.id}
                    className="gap-2 text-xs"
                    disabled={currentGroupId === group.id}
                    onSelect={() => onMoveToGroup(window.id, group.id)}
                  >
                    <Check className={cn("size-3.5 shrink-0 text-accent", currentGroupId === group.id ? "opacity-100" : "opacity-0")} />
                    <span className="truncate">{group.name}</span>
                  </DropdownMenuItem>
                ))}
                <DropdownMenuSeparator />
                <DropdownMenuItem className="gap-2 text-xs text-accent" onSelect={() => onCreateGroupAndMove(window.id, window.name)}>
                  <Plus className="size-3.5 shrink-0" />
                  <span>新建分组并移入…</span>
                </DropdownMenuItem>
              </DropdownMenuContent>
            )}
          </DropdownMenu>

          <Button
            size="icon-sm"
            variant="ghost"
            className="size-7"
            aria-label="探测时区"
            title={fullyFixed ? "当前已固定时区与语言，无需探测" : "探测时区与语言"}
            disabled={disabled || isBusy || !isClosed || unavailable || fullyFixed}
            onClick={() => onDetectRegion(window)}
          >
            <Globe className={cn("size-3.5", isProbing && "animate-spin text-accent")} />
          </Button>
          <Button
            size="icon-sm"
            variant="ghost"
            className="size-7"
            aria-label="编辑"
            title={canLiveEdit ? "编辑名称、分组、备注与关联账号（运行中）" : "编辑配置"}
            disabled={!canEdit}
            onClick={() => onEdit(window)}
          >
            <Pencil className="size-3.5" />
          </Button>
          <Button
            size="icon-sm"
            variant="ghost"
            className="size-7"
            aria-label="清理浏览数据"
            title="清理浏览数据"
            disabled={disabled || isBusy || !isClosed}
            onClick={() => onClearData(window)}
          >
            <Eraser className="size-3.5" />
          </Button>
          <Button
            size="icon-sm"
            variant="ghost"
            className="size-7 text-danger hover:bg-danger hover:text-danger-content"
            aria-label="删除"
            title="移入回收站"
            disabled={disabled || isBusy || !isClosed}
            onClick={() => onRemove(window)}
          >
            <Trash2 className="size-3.5" />
          </Button>
        </div>
      </div>
    </article>
  );
});
