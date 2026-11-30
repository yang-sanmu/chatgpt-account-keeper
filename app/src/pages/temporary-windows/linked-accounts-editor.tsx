import { useMemo } from "react";
import { Plus, Trash2, Users, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/utils";
import {
  PRESET_SITES,
  mergeAccountsUnique,
  parseAccountTokens,
  type LinkedAccountDraftGroup,
} from "./linked-accounts";

interface LinkedAccountsEditorProps {
  value: LinkedAccountDraftGroup[];
  onChange: (next: LinkedAccountDraftGroup[]) => void;
  knownSites: readonly string[];
  validationError: string | null;
  disabled?: boolean;
}

let draftCounter = 0;
function nextGroupKey() {
  draftCounter += 1;
  return `site-draft-${Date.now()}-${draftCounter}`;
}

export function LinkedAccountsEditor({
  value,
  onChange,
  knownSites,
  validationError,
  disabled = false,
}: LinkedAccountsEditorProps) {
  const usedSiteKeys = useMemo(
    () => new Set(value.map((group) => group.site.trim().toLocaleLowerCase()).filter(Boolean)),
    [value]
  );

  // Merge all sites already used across windows + common presets, preserving original casing.
  const suggestedSites = useMemo(() => {
    const seen = new Set<string>();
    const list: string[] = [];
    for (const site of [...knownSites, ...PRESET_SITES]) {
      const key = site.toLocaleLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      list.push(site);
    }
    return list;
  }, [knownSites]);

  const quickAddSites = useMemo(
    () => suggestedSites.filter((site) => !usedSiteKeys.has(site.toLocaleLowerCase())).slice(0, 8),
    [suggestedSites, usedSiteKeys]
  );

  const addGroup = (initialSite = "") => {
    if (value.length >= 50) return;
    onChange([
      ...value,
      { key: nextGroupKey(), site: initialSite, accounts: [], pendingAccount: "" },
    ]);
  };

  const updateGroup = (
    key: string,
    updater: (group: LinkedAccountDraftGroup) => LinkedAccountDraftGroup
  ) => {
    onChange(value.map((group) => (group.key === key ? updater(group) : group)));
  };

  const removeGroup = (key: string) => {
    onChange(value.filter((group) => group.key !== key));
  };

  const commitPendingAccounts = (key: string, rawOverride?: string) => {
    updateGroup(key, (group) => {
      const raw = rawOverride ?? group.pendingAccount;
      const tokens = parseAccountTokens(raw);
      if (tokens.length === 0) {
        return rawOverride !== undefined ? group : { ...group, pendingAccount: "" };
      }
      return {
        ...group,
        accounts: mergeAccountsUnique(group.accounts, tokens),
        pendingAccount: "",
      };
    });
  };

  const removeAccount = (key: string, accountToRemove: string) => {
    updateGroup(key, (group) => ({
      ...group,
      accounts: group.accounts.filter((item) => item !== accountToRemove),
    }));
  };

  return (
    <div className="space-y-2.5 rounded-control border border-subtle bg-sunken/40 p-3">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-1.5">
          <Users className="size-3.5 text-muted" />
          <Label>关联账号</Label>
          <span className="text-2xs text-muted">（可选，可配置多个网站与多账号）</span>
        </div>
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={disabled || value.length >= 50}
          onClick={() => addGroup("")}
          className="h-7 px-2 text-xs gap-1"
        >
          <Plus className="size-3" />
          添加网站
        </Button>
      </div>

      {quickAddSites.length > 0 && (
        <div className="flex flex-wrap items-center gap-1">
          <span className="text-2xs text-muted mr-0.5">快捷添加：</span>
          {quickAddSites.map((site) => (
            <button
              key={site}
              type="button"
              disabled={disabled || value.length >= 50}
              onClick={() => addGroup(site)}
              className="rounded-chip border border-subtle bg-panel px-2 py-0.5 text-2xs text-secondary transition-colors hover:border-accent/50 hover:text-primary disabled:opacity-50"
            >
              + {site}
            </button>
          ))}
        </div>
      )}

      {value.length === 0 ? (
        <p className="text-xs text-muted">
          尚未设置关联账号。记录此窗口登录的网站与账号后，可在列表页按网站和账号快速筛选。
        </p>
      ) : (
        <div className="space-y-2.5">
          {value.map((group, index) => {
            const siteInputId = `linked-site-${group.key}`;
            const accountInputId = `linked-account-${group.key}`;
            const datalistId = `linked-site-suggestions-${group.key}`;
            return (
              <div
                key={group.key}
                className="space-y-2 rounded-control border border-subtle bg-panel p-2.5"
              >
                <div className="flex items-center gap-2">
                  <Input
                    id={siteInputId}
                    aria-label={`网站名称 ${index + 1}`}
                    list={datalistId}
                    maxLength={64}
                    disabled={disabled}
                    value={group.site}
                    onChange={(event) =>
                      updateGroup(group.key, (current) => ({
                        ...current,
                        site: event.target.value,
                      }))
                    }
                    placeholder="网站名称，例如 Google、ChatGPT、GitHub"
                    className="h-8 text-xs font-medium"
                  />
                  <datalist id={datalistId}>
                    {suggestedSites.map((site) => (
                      <option key={site} value={site} />
                    ))}
                  </datalist>
                  <Button
                    type="button"
                    size="icon-sm"
                    variant="ghost"
                    disabled={disabled}
                    aria-label={`移除网站 ${group.site || index + 1}`}
                    title="移除该网站"
                    onClick={() => removeGroup(group.key)}
                    className="size-8 shrink-0 text-muted hover:text-danger"
                  >
                    <Trash2 className="size-3.5" />
                  </Button>
                </div>

                {group.accounts.length > 0 && (
                  <div className="flex flex-wrap gap-1.5">
                    {group.accounts.map((account) => (
                      <span
                        key={account}
                        className="inline-flex max-w-full items-center gap-1 rounded-chip border border-subtle bg-sunken px-2 py-0.5 text-2xs text-primary"
                      >
                        <span className="truncate font-mono" title={account}>
                          {account}
                        </span>
                        <button
                          type="button"
                          disabled={disabled}
                          aria-label={`删除账号 ${account}`}
                          onClick={() => removeAccount(group.key, account)}
                          className="shrink-0 text-muted hover:text-danger disabled:opacity-50"
                        >
                          <X className="size-3" />
                        </button>
                      </span>
                    ))}
                  </div>
                )}

                <div className="flex items-center gap-1.5">
                  <Input
                    id={accountInputId}
                    aria-label={`${group.site || `网站 ${index + 1}`} 添加账号`}
                    maxLength={512}
                    disabled={disabled || group.accounts.length >= 50}
                    value={group.pendingAccount}
                    onChange={(event) =>
                      updateGroup(group.key, (current) => ({
                        ...current,
                        pendingAccount: event.target.value,
                      }))
                    }
                    onKeyDown={(event) => {
                      if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                      if (event.key === "Enter") {
                        event.preventDefault();
                        commitPendingAccounts(group.key);
                      }
                    }}
                    onPaste={(event) => {
                      const pasted = event.clipboardData.getData("text");
                      if (/[\r\n,;，；]/u.test(pasted)) {
                        event.preventDefault();
                        commitPendingAccounts(group.key, `${group.pendingAccount}\n${pasted}`);
                      }
                    }}
                    onBlur={() => {
                      if (group.pendingAccount.trim()) commitPendingAccounts(group.key);
                    }}
                    placeholder="输入邮箱/用户名后回车添加（支持粘贴多行或逗号分隔批量添加）"
                    className="h-7 font-mono text-xs"
                  />
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={disabled || !group.pendingAccount.trim() || group.accounts.length >= 50}
                    onClick={() => commitPendingAccounts(group.key)}
                    className="h-7 shrink-0 px-2 text-2xs"
                  >
                    添加
                  </Button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {validationError && (
        <p role="alert" className={cn("text-2xs text-danger")}>
          {validationError}
        </p>
      )}
    </div>
  );
}
