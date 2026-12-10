import { memo, useCallback, useEffect, useState } from "react";
import {
  CheckSquare,
  Folder,
  Inbox,
  Layers,
  Loader2,
  MoreHorizontal,
  Pencil,
  Plus,
  Trash2,
} from "lucide-react";
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { StatusDot } from "@/components/ui/status-dot";
import type { TemporaryWindowGroup } from "@/ipc/types";
import { cn } from "@/lib/utils";
import {
  TEMP_WINDOW_GROUP_ALL,
  TEMP_WINDOW_GROUP_UNGROUPED,
} from "@/store/keeperStore";
import type { SelectOption } from "./linked-accounts";

export const UNGROUPED_LABEL = "未分组";
export const ALL_GROUPS_LABEL = "全部分组";

export function groupKeyOf(groupId?: string | null): string {
  const trimmed = groupId?.trim();
  return trimmed && trimmed.length > 0 ? trimmed : TEMP_WINDOW_GROUP_UNGROUPED;
}

export function buildGroupSelectOptions(groups: readonly TemporaryWindowGroup[]): SelectOption[] {
  return [
    { value: TEMP_WINDOW_GROUP_UNGROUPED, label: UNGROUPED_LABEL, searchText: "未分组 默认 ungrouped" },
    ...groups.map((group) => ({ value: group.id, label: group.name, searchText: group.name })),
  ];
}

export function validateGroupName(
  raw: string,
  existingGroups: readonly TemporaryWindowGroup[],
  excludeId?: string
): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return "请输入分组名称";
  if ([...trimmed].length > 40) return "分组名称最多 40 个字符";
  if (trimmed === UNGROUPED_LABEL || trimmed === ALL_GROUPS_LABEL) {
    return `「${trimmed}」为内置保留名称，请换一个分组名`;
  }
  const lower = trimmed.toLocaleLowerCase();
  if (existingGroups.some((g) => g.id !== excludeId && g.name.toLocaleLowerCase() === lower)) {
    return "已存在同名分组";
  }
  return null;
}

export interface GroupTabStats {
  total: number;
  open: number;
  matched: number;
}

export type GroupDialogState =
  | { mode: "create"; moveWindowIds?: string[]; moveWindowLabel?: string }
  | { mode: "rename"; group: TemporaryWindowGroup };

interface TemporaryWindowGroupTabsProps {
  groups: readonly TemporaryWindowGroup[];
  activeGroupKey: string;
  isTrashView: boolean;
  statsByGroup: ReadonlyMap<string, GroupTabStats>;
  totalWindowCount: number;
  totalOpenCount: number;
  totalMatchedCount: number;
  hasSearchOrAccountFilter: boolean;
  disabled: boolean;
  selectionMode: boolean;
  canToggleSelection: boolean;
  onSelectGroup: (groupKey: string) => void;
  onCreateGroup: () => void;
  onRenameGroup: (group: TemporaryWindowGroup) => void;
  onDeleteGroup: (group: TemporaryWindowGroup) => void;
  onCreateWindowInGroup: (groupId: string | null) => void;
  onToggleSelectionMode: () => void;
}

export const TemporaryWindowGroupTabs = memo(function TemporaryWindowGroupTabs({
  groups,
  activeGroupKey,
  isTrashView,
  statsByGroup,
  totalWindowCount,
  totalOpenCount,
  totalMatchedCount,
  hasSearchOrAccountFilter,
  disabled,
  selectionMode,
  canToggleSelection,
  onSelectGroup,
  onCreateGroup,
  onRenameGroup,
  onDeleteGroup,
  onCreateWindowInGroup,
  onToggleSelectionMode,
}: TemporaryWindowGroupTabsProps) {
  const handleTabKeyDown = useCallback((event: React.KeyboardEvent<HTMLDivElement>) => {
    const tabs = event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="tab"]');
    const currentIndex = Array.from(tabs).findIndex((el) => el === document.activeElement);
    if (tabs.length === 0 || currentIndex < 0) return;

    let nextIndex = -1;
    if (event.key === "ArrowRight") nextIndex = (currentIndex + 1) % tabs.length;
    else if (event.key === "ArrowLeft") nextIndex = (currentIndex - 1 + tabs.length) % tabs.length;
    else if (event.key === "Home") nextIndex = 0;
    else if (event.key === "End") nextIndex = tabs.length - 1;
    if (nextIndex >= 0) {
      event.preventDefault();
      tabs[nextIndex]?.focus();
      tabs[nextIndex]?.click();
    }
  }, []);

  const ungroupedStats = statsByGroup.get(TEMP_WINDOW_GROUP_UNGROUPED) ?? { total: 0, open: 0, matched: 0 };
  const isUngroupedActive = !isTrashView && activeGroupKey === TEMP_WINDOW_GROUP_UNGROUPED;
  const isAllActive = !isTrashView && activeGroupKey === TEMP_WINDOW_GROUP_ALL;

  const renderCount = (stats: GroupTabStats, active: boolean) =>
    hasSearchOrAccountFilter && !isTrashView ? (
      <span className={cn("text-2xs tabular", stats.matched > 0 ? "font-medium text-accent" : "text-muted")}>
        {stats.matched}/{stats.total}
      </span>
    ) : (
      <span className={cn("text-2xs tabular", active ? "text-secondary" : "text-muted")}>
        {stats.total}
      </span>
    );

  return (
    <div className="mb-3 flex items-center gap-2 rounded-panel border border-subtle bg-panel px-2 py-1.5">
      <div
        role="tablist"
        aria-label="临时窗口分组"
        onKeyDown={handleTabKeyDown}
        className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto scroll-slim py-0.5"
      >
        <button
          type="button"
          role="tab"
          tabIndex={isUngroupedActive ? 0 : -1}
          aria-selected={isUngroupedActive}
          onClick={() => onSelectGroup(TEMP_WINDOW_GROUP_UNGROUPED)}
          className={cn(
            "inline-flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-control border px-2.5 text-xs transition-colors",
            isUngroupedActive
              ? "border-accent/40 bg-accent-soft/60 font-medium text-primary shadow-panel"
              : "border-transparent bg-sunken/70 text-secondary hover:border-subtle hover:text-primary",
            hasSearchOrAccountFilter && !isTrashView && !isUngroupedActive && ungroupedStats.matched === 0 && "opacity-55"
          )}
        >
          {ungroupedStats.open > 0 ? <StatusDot status="ok" className="size-1.5" /> : <Inbox className="size-3 text-muted" />}
          <span>{UNGROUPED_LABEL}</span>
          {renderCount(ungroupedStats, isUngroupedActive)}
        </button>

        {groups.map((group) => {
          const stats = statsByGroup.get(group.id) ?? { total: 0, open: 0, matched: 0 };
          const isActive = !isTrashView && activeGroupKey === group.id;
          return (
            <div
              key={group.id}
              className={cn(
                "group/tab inline-flex h-7 shrink-0 items-center rounded-control border transition-colors",
                isActive
                  ? "border-accent/40 bg-accent-soft/60 text-primary shadow-panel"
                  : "border-transparent bg-sunken/70 text-secondary hover:border-subtle hover:text-primary",
                hasSearchOrAccountFilter && !isTrashView && !isActive && stats.matched === 0 && "opacity-55"
              )}
            >
              <button
                type="button"
                role="tab"
                tabIndex={isActive ? 0 : -1}
                aria-selected={isActive}
                onClick={() => onSelectGroup(group.id)}
                className={cn(
                  "inline-flex h-full cursor-pointer items-center gap-1.5 rounded-l-control pl-2.5 pr-1 text-xs focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent",
                  isActive && "font-medium"
                )}
              >
                {stats.open > 0 ? <StatusDot status="ok" className="size-1.5" /> : <Folder className="size-3 text-muted" />}
                <span className="max-w-32 truncate" title={group.name}>{group.name}</span>
                {renderCount(stats, isActive)}
              </button>

              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <button
                    type="button"
                    disabled={disabled}
                    aria-label={`管理分组 ${group.name}`}
                    title={`管理分组「${group.name}」`}
                    className={cn(
                      "inline-flex h-full w-5 cursor-pointer items-center justify-center rounded-r-control text-muted transition-colors hover:bg-hover hover:text-primary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent disabled:pointer-events-none disabled:opacity-40",
                      isActive ? "opacity-90" : "opacity-60 group-hover/tab:opacity-100 focus-visible:opacity-100"
                    )}
                  >
                    <MoreHorizontal className="size-3" />
                  </button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="start" className="w-44">
                  <DropdownMenuItem className="gap-2 text-xs" onSelect={() => onCreateWindowInGroup(group.id)}>
                    <Plus className="size-3.5 text-muted" />
                    在此分组新增窗口
                  </DropdownMenuItem>
                  <DropdownMenuItem className="gap-2 text-xs" onSelect={() => onRenameGroup(group)}>
                    <Pencil className="size-3.5 text-muted" />
                    重命名分组
                  </DropdownMenuItem>
                  <DropdownMenuSeparator />
                  <DropdownMenuItem
                    className="gap-2 text-xs text-danger focus:bg-danger-soft focus:text-danger"
                    onSelect={() => onDeleteGroup(group)}
                  >
                    <Trash2 className="size-3.5" />
                    删除分组
                  </DropdownMenuItem>
                </DropdownMenuContent>
              </DropdownMenu>
            </div>
          );
        })}

        {groups.length > 0 && (
          <>
            <span aria-hidden="true" className="mx-0.5 h-4 w-px shrink-0 bg-subtle" />
            <button
              type="button"
              role="tab"
              tabIndex={isAllActive ? 0 : -1}
              aria-selected={isAllActive}
              onClick={() => onSelectGroup(TEMP_WINDOW_GROUP_ALL)}
              className={cn(
                "inline-flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-control border px-2.5 text-xs transition-colors",
                isAllActive
                  ? "border-accent/40 bg-accent-soft/60 font-medium text-primary shadow-panel"
                  : "border-transparent bg-sunken/70 text-secondary hover:border-subtle hover:text-primary"
              )}
            >
              {totalOpenCount > 0 ? <StatusDot status="ok" className="size-1.5" /> : <Layers className="size-3 text-muted" />}
              <span>{ALL_GROUPS_LABEL}</span>
              {renderCount({ total: totalWindowCount, open: totalOpenCount, matched: totalMatchedCount }, isAllActive)}
            </button>
          </>
        )}
      </div>

      <div className="flex shrink-0 items-center gap-1.5 border-l border-subtle pl-2">
        {!isTrashView && (
          <Button
            type="button"
            size="sm"
            variant={selectionMode ? "default" : "ghost"}
            disabled={disabled || (!selectionMode && !canToggleSelection)}
            onClick={onToggleSelectionMode}
            className="h-7 px-2 text-xs gap-1"
            title="勾选多个窗口后一键移动到目标分组"
          >
            <CheckSquare className="size-3.5" />
            {selectionMode ? "退出批量" : "批量分组"}
          </Button>
        )}
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={disabled}
          onClick={onCreateGroup}
          className="h-7 px-2.5 text-xs gap-1"
        >
          <Plus className="size-3.5" />
          新建分组
        </Button>
      </div>
    </div>
  );
});

interface GroupFormDialogProps {
  state: GroupDialogState | null;
  groups: readonly TemporaryWindowGroup[];
  disabled: boolean;
  onClose: () => void;
  onCreate: (name: string, moveWindowIds?: string[]) => Promise<void>;
  onRename: (id: string, name: string) => Promise<void>;
}

export function TemporaryWindowGroupFormDialog({
  state,
  groups,
  disabled,
  onClose,
  onCreate,
  onRename,
}: GroupFormDialogProps) {
  const [name, setName] = useState("");
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    setName(state?.mode === "rename" ? state.group.name : "");
  }, [state]);

  const excludeId = state?.mode === "rename" ? state.group.id : undefined;
  const validationError = state !== null && name.length > 0 ? validateGroupName(name, groups, excludeId) : null;
  const trimmed = name.trim();
  const canSubmit =
    state !== null &&
    !disabled &&
    !submitting &&
    trimmed.length > 0 &&
    validateGroupName(name, groups, excludeId) === null &&
    (state.mode === "create" || trimmed !== state.group.name);

  const handleSubmit = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!state || !canSubmit) return;
    setSubmitting(true);
    try {
      if (state.mode === "create") await onCreate(trimmed, state.moveWindowIds);
      else await onRename(state.group.id, trimmed);
      onClose();
    } catch {
      // 错误提示由外层统一弹出
    } finally {
      setSubmitting(false);
    }
  };

  const hasMove = state?.mode === "create" && Boolean(state.moveWindowIds?.length);
  return (
    <Dialog open={state !== null} onOpenChange={(open) => { if (!open && !submitting) onClose(); }}>
      <DialogContent className="max-w-sm">
        <DialogHeader>
          <DialogTitle>
            {state?.mode === "rename" ? "重命名分组" : hasMove ? "新建分组并移入窗口" : "新建分组"}
          </DialogTitle>
          <DialogDescription>
            {state?.mode === "rename"
              ? `修改分组「${state.group.name}」的名称，不会影响分组内的临时窗口与登录态。`
              : hasMove && state?.mode === "create"
                ? state.moveWindowLabel
                  ? `创建新分组并将「${state.moveWindowLabel}」移入该分组。`
                  : `创建新分组并将已选的 ${state.moveWindowIds?.length ?? 0} 个临时窗口移入该分组。`
                : "每个分组对应一个独立标签页，方便按用途或项目归类管理大量临时窗口。"}
          </DialogDescription>
        </DialogHeader>
        <form id="temporary-window-group-form" onSubmit={(e) => void handleSubmit(e)} className="space-y-2 py-1">
          <Label htmlFor="temporary-window-group-name">分组名称</Label>
          <Input
            id="temporary-window-group-name"
            autoFocus
            maxLength={40}
            disabled={submitting}
            value={name}
            onChange={(event) => setName(event.target.value)}
            placeholder="例如：工作、电商、测试环境"
          />
          {validationError && <p role="alert" className="text-2xs text-danger">{validationError}</p>}
        </form>
        <DialogFooter>
          <Button variant="ghost" disabled={submitting} onClick={onClose}>取消</Button>
          <Button type="submit" form="temporary-window-group-form" disabled={!canSubmit}>
            {submitting && <Loader2 className="size-4 animate-spin" />}
            {state?.mode === "rename" ? "保存名称" : "创建分组"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

interface GroupDeleteDialogProps {
  group: TemporaryWindowGroup | null;
  windowCount: number;
  disabled: boolean;
  onClose: () => void;
  onConfirm: (group: TemporaryWindowGroup) => Promise<void>;
}

export function TemporaryWindowGroupDeleteDialog({
  group,
  windowCount,
  disabled,
  onClose,
  onConfirm,
}: GroupDeleteDialogProps) {
  const [deleting, setDeleting] = useState(false);

  const handleConfirm = async () => {
    if (!group || deleting) return;
    setDeleting(true);
    try {
      await onConfirm(group);
      onClose();
    } catch {
      // 错误提示由外层统一弹出
    } finally {
      setDeleting(false);
    }
  };

  return (
    <AlertDialog open={group !== null} onOpenChange={(open) => { if (!open && !deleting) onClose(); }}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>删除分组</AlertDialogTitle>
          <AlertDialogDescription>
            {group && windowCount > 0 ? (
              <>
                确认删除分组「{group.name}」吗？该分组下的{" "}
                <strong className="font-medium text-primary">{windowCount} 个临时窗口</strong>
                将自动移回「{UNGROUPED_LABEL}」，窗口配置、关联账号与全部浏览器数据均不受影响。
              </>
            ) : (
              <>确认删除空分组「{group?.name}」吗？</>
            )}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={deleting}>取消</AlertDialogCancel>
          <Button variant="danger" disabled={disabled || deleting || !group} onClick={() => void handleConfirm()}>
            {deleting && <Loader2 className="size-4 animate-spin" />}
            确认删除分组
          </Button>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
