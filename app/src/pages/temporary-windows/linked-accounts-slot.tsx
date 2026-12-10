import { memo, useMemo, useState } from "react";
import { ChevronDown, Copy, Pencil, Users } from "lucide-react";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";
import type { TemporaryWindowSiteAccounts } from "@/ipc/types";
import { isAccountHighlighted, isSiteHighlighted } from "./linked-accounts";

interface LinkedAccountsSlotProps {
  windowName: string;
  linkedAccounts: readonly TemporaryWindowSiteAccounts[];
  siteFilter: string;
  accountFilter: string;
  normalizedQuery: string;
  canEdit?: boolean;
  onEdit?: () => void;
  onCopyAccount: (account: string) => void;
  onCopyAllAccounts?: (text: string) => void;
}

/**
 * 固定单行高度（h-8）的关联账号摘要槽。
 * 无论关联 0 个还是数十个账号，卡片纵向高度保持完全一致；
 * 完整账号列表通过 Popover 浮层查看与一键复制，避免撑变形卡片网格。
 */
export const LinkedAccountsSlot = memo(function LinkedAccountsSlot({
  windowName,
  linkedAccounts,
  siteFilter,
  accountFilter,
  normalizedQuery,
  canEdit = false,
  onEdit,
  onCopyAccount,
  onCopyAllAccounts,
}: LinkedAccountsSlotProps) {
  const [open, setOpen] = useState(false);

  const totalAccounts = useMemo(
    () => linkedAccounts.reduce((sum, group) => sum + group.accounts.length, 0),
    [linkedAccounts]
  );

  // 筛选或搜索命中时，把命中的站点优先展示在固定槽位中，确保用户一眼看到命中项。
  const orderedGroups = useMemo(() => {
    if (linkedAccounts.length <= 1) return linkedAccounts;
    return [...linkedAccounts].sort((a, b) => {
      const aMatched =
        isSiteHighlighted(a.site, siteFilter, accountFilter, normalizedQuery) ||
        a.accounts.some((acc) =>
          isAccountHighlighted(a.site, acc, accountFilter, normalizedQuery)
        );
      const bMatched =
        isSiteHighlighted(b.site, siteFilter, accountFilter, normalizedQuery) ||
        b.accounts.some((acc) =>
          isAccountHighlighted(b.site, acc, accountFilter, normalizedQuery)
        );
      if (aMatched === bMatched) return 0;
      return aMatched ? -1 : 1;
    });
  }, [linkedAccounts, siteFilter, accountFilter, normalizedQuery]);

  if (linkedAccounts.length === 0) {
    return (
      <div className="flex h-8 items-center justify-between gap-2 rounded-control border border-subtle/70 bg-sunken/40 px-2.5">
        <span className="inline-flex min-w-0 items-center gap-1.5 text-2xs text-muted">
          <Users className="size-3 shrink-0" />
          <span className="truncate">未关联账号</span>
        </span>
        {canEdit && onEdit && (
          <button
            type="button"
            onClick={onEdit}
            className="shrink-0 text-2xs text-accent hover:underline"
          >
            + 添加
          </button>
        )}
      </div>
    );
  }

  const visibleSites = orderedGroups.slice(0, 2);
  const hiddenSiteCount = orderedGroups.length - visibleSites.length;
  const allAccountsText = orderedGroups
    .map((group) => `${group.site}: ${group.accounts.join(", ")}`)
    .join("\n");

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button
          type="button"
          aria-label={`查看 ${windowName} 的关联账号（${linkedAccounts.length} 站 ${totalAccounts} 号）`}
          className="flex h-8 w-full items-center justify-between gap-2 rounded-control border border-subtle/70 bg-sunken/40 px-2.5 text-left transition-colors hover:border-line hover:bg-sunken/70 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent"
        >
          <div className="flex min-w-0 flex-1 items-center gap-1 overflow-hidden">
            <Users className="size-3 shrink-0 text-muted" />
            {visibleSites.map((group) => {
              const matched =
                isSiteHighlighted(group.site, siteFilter, accountFilter, normalizedQuery) ||
                group.accounts.some((acc) =>
                  isAccountHighlighted(group.site, acc, accountFilter, normalizedQuery)
                );
              const badgeText =
                group.accounts.length > 1
                  ? `${group.site}·${group.accounts.length}`
                  : group.site;
              return (
                <span
                  key={group.site}
                  title={`${group.site}（${group.accounts.length} 个账号）`}
                  className={cn(
                    "max-w-[96px] shrink-0 truncate rounded-sm border px-1.5 py-px text-2xs font-medium leading-tight",
                    matched
                      ? "border-accent/50 bg-accent-soft text-accent"
                      : "border-subtle bg-panel text-secondary"
                  )}
                >
                  {badgeText}
                </span>
              );
            })}
            {hiddenSiteCount > 0 && (
              <span className="shrink-0 rounded-sm border border-subtle bg-panel px-1 py-px text-2xs text-muted tabular">
                +{hiddenSiteCount}
              </span>
            )}
          </div>

          <span className="inline-flex shrink-0 items-center gap-1 text-2xs text-muted tabular">
            <span>
              {linkedAccounts.length}站·{totalAccounts}号
            </span>
            <ChevronDown
              className={cn("size-3 transition-transform", open && "rotate-180")}
            />
          </span>
        </button>
      </PopoverTrigger>

      <PopoverContent align="start" className="w-80 p-3">
        <div className="flex items-center justify-between gap-2 border-b border-subtle pb-2">
          <div className="flex min-w-0 items-center gap-1.5">
            <Users className="size-3.5 shrink-0 text-muted" />
            <span className="truncate text-xs font-medium text-primary">关联账号</span>
            <span className="shrink-0 text-2xs text-muted tabular">
              {linkedAccounts.length} 站 · {totalAccounts} 号
            </span>
          </div>
          <div className="flex shrink-0 items-center gap-1">
            {onCopyAllAccounts && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="h-6 px-2 text-2xs gap-1"
                onClick={() => onCopyAllAccounts(allAccountsText)}
              >
                <Copy className="size-3" />
                复制全部
              </Button>
            )}
            {canEdit && onEdit && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="h-6 px-2 text-2xs gap-1"
                onClick={() => {
                  setOpen(false);
                  onEdit();
                }}
              >
                <Pencil className="size-3" />
                编辑
              </Button>
            )}
          </div>
        </div>

        <div className="mt-2.5 max-h-64 space-y-2 overflow-y-auto scroll-slim pr-0.5">
          {orderedGroups.map((group) => {
            const siteMatched = isSiteHighlighted(
              group.site,
              siteFilter,
              accountFilter,
              normalizedQuery
            );
            return (
              <div key={group.site} className="space-y-1">
                <div className="flex items-center justify-between gap-2">
                  <span
                    className={cn(
                      "rounded-sm border px-1.5 py-px text-2xs font-medium leading-tight",
                      siteMatched
                        ? "border-accent/50 bg-accent-soft text-accent"
                        : "border-subtle bg-sunken text-secondary"
                    )}
                  >
                    {group.site}
                  </span>
                  <span className="text-2xs text-muted tabular">
                    {group.accounts.length} 个账号
                  </span>
                </div>
                <div className="flex flex-wrap gap-1">
                  {group.accounts.map((account) => {
                    const accountMatched = isAccountHighlighted(
                      group.site,
                      account,
                      accountFilter,
                      normalizedQuery
                    );
                    return (
                      <button
                        key={account}
                        type="button"
                        onClick={() => onCopyAccount(account)}
                        title={`${group.site}: ${account} (点击复制)`}
                        className={cn(
                          "group inline-flex max-w-full items-center gap-1 rounded-chip border px-1.5 py-0.5 font-mono text-2xs transition-colors",
                          accountMatched
                            ? "border-accent bg-accent-soft text-accent font-medium"
                            : "border-subtle/80 bg-panel text-primary hover:border-accent/40 hover:text-accent"
                        )}
                      >
                        <span className="truncate">{account}</span>
                        <Copy className="size-2.5 shrink-0 opacity-40 transition-opacity group-hover:opacity-100" />
                      </button>
                    );
                  })}
                </div>
              </div>
            );
          })}
        </div>
      </PopoverContent>
    </Popover>
  );
});
