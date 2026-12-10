import type { TemporaryWindowSiteAccounts } from "@/ipc/types";

export interface WindowWithLinkedAccounts {
  id: string;
  linkedAccounts?: TemporaryWindowSiteAccounts[];
}

export const SITE_FILTER_ALL = "__all__";
export const SITE_FILTER_UNLINKED = "__unlinked__";
export const ACCOUNT_FILTER_ALL = "__all__";

export const PRESET_SITES: readonly string[] = [
  "Google",
  "ChatGPT",
  "Claude",
  "GitHub",
  "X",
  "Discord",
  "Apple",
  "PayPal",
];

export interface LinkedAccountDraftGroup {
  key: string;
  site: string;
  accounts: string[];
  pendingAccount: string;
}

export interface SelectOption {
  value: string;
  label: string;
  searchText?: string;
}

const EMPTY_LINKED_ACCOUNTS: TemporaryWindowSiteAccounts[] = [];

export function windowLinkedAccounts(window: { linkedAccounts?: TemporaryWindowSiteAccounts[] }): TemporaryWindowSiteAccounts[] {
  return Array.isArray(window.linkedAccounts) && window.linkedAccounts.length > 0
    ? window.linkedAccounts
    : EMPTY_LINKED_ACCOUNTS;
}

export function parseAccountTokens(raw: string): string[] {
  return raw
    .split(/[\r\n,;，；]+/u)
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

export function mergeAccountsUnique(existing: readonly string[], additions: readonly string[]): string[] {
  const seen = new Set(existing.map((item) => item.toLocaleLowerCase()));
  const next = [...existing];
  for (const raw of additions) {
    const trimmed = raw.trim();
    if (!trimmed) continue;
    const key = trimmed.toLocaleLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    next.push(trimmed);
  }
  return next;
}

export function toLinkedAccountDrafts(
  linkedAccounts: readonly TemporaryWindowSiteAccounts[] | undefined
): LinkedAccountDraftGroup[] {
  return (linkedAccounts ?? []).map((group, index) => ({
    key: `site-${index}-${group.site}`,
    site: group.site,
    accounts: [...group.accounts],
    pendingAccount: "",
  }));
}

export function buildLinkedAccountsPayload(drafts: readonly LinkedAccountDraftGroup[]): {
  value: TemporaryWindowSiteAccounts[];
  error: string | null;
} {
  const bySite = new Map<string, { site: string; accounts: string[]; seen: Set<string> }>();
  for (const group of drafts) {
    const site = group.site.trim();
    const combinedAccounts = mergeAccountsUnique(
      group.accounts,
      parseAccountTokens(group.pendingAccount)
    );
    // Allow a completely blank newly added row to be ignored only if both site and accounts are empty.
    if (!site && combinedAccounts.length === 0) continue;
    if (!site) {
      return { value: [], error: "请为已填写账号的条目输入网站名称" };
    }
    if (site.length > 64) {
      return { value: [], error: `网站名称「${site.slice(0, 16)}…」不能超过 64 个字符` };
    }
    if (combinedAccounts.length === 0) {
      return { value: [], error: `网站「${site}」至少需要添加 1 个关联账号` };
    }
    const siteKey = site.toLocaleLowerCase();
    let target = bySite.get(siteKey);
    if (!target) {
      target = { site, accounts: [], seen: new Set<string>() };
      bySite.set(siteKey, target);
    }
    for (const account of combinedAccounts) {
      if (account.length > 128) {
        return { value: [], error: `网站「${target.site}」存在超过 128 字符的账号标识` };
      }
      const accountKey = account.toLocaleLowerCase();
      if (!target.seen.has(accountKey)) {
        target.seen.add(accountKey);
        target.accounts.push(account);
      }
    }
    if (target.accounts.length > 50) {
      return { value: [], error: `网站「${target.site}」最多关联 50 个账号` };
    }
  }
  if (bySite.size > 50) {
    return { value: [], error: "单个窗口最多关联 50 个网站" };
  }
  return {
    value: [...bySite.values()].map(({ site, accounts }) => ({
      site,
      accounts: accounts as [string, ...string[]],
    })),
    error: null,
  };
}

export function collectKnownSiteNames(windows: readonly WindowWithLinkedAccounts[]): string[] {
  const seen = new Map<string, string>();
  for (const win of windows) {
    for (const entry of windowLinkedAccounts(win)) {
      const key = entry.site.toLocaleLowerCase();
      if (!seen.has(key)) seen.set(key, entry.site);
    }
  }
  return [...seen.values()].sort((a, b) => a.localeCompare(b, undefined, { sensitivity: "base" }));
}

export function encodeSiteAccountFilter(siteKey: string, accountKey: string): string {
  return `pair:${siteKey}\u0000${accountKey}`;
}

export function decodeSiteAccountFilter(
  value: string
): { siteKey: string; accountKey: string } | null {
  if (!value.startsWith("pair:")) return null;
  const body = value.slice(5);
  const sep = body.indexOf("\u0000");
  if (sep <= 0) return null;
  return { siteKey: body.slice(0, sep), accountKey: body.slice(sep + 1) };
}

export function collectSiteFilterOptions(windows: readonly WindowWithLinkedAccounts[]): SelectOption[] {
  const bySite = new Map<string, { label: string; windowIds: Set<string> }>();
  let unlinkedCount = 0;
  for (const win of windows) {
    const linked = windowLinkedAccounts(win);
    if (linked.length === 0) {
      unlinkedCount += 1;
      continue;
    }
    for (const entry of linked) {
      const key = entry.site.toLocaleLowerCase();
      let bucket = bySite.get(key);
      if (!bucket) {
        bucket = { label: entry.site, windowIds: new Set<string>() };
        bySite.set(key, bucket);
      }
      bucket.windowIds.add(win.id);
    }
  }

  const siteItems = [...bySite.entries()]
    .sort((a, b) => b[1].windowIds.size - a[1].windowIds.size || a[1].label.localeCompare(b[1].label))
    .map(([key, bucket]) => ({
      value: key,
      label: `${bucket.label} (${bucket.windowIds.size})`,
      searchText: bucket.label,
    }));

  const options: SelectOption[] = [
    { value: SITE_FILTER_ALL, label: `全部网站 (${windows.length})`, searchText: "全部 所有网站 all" },
    ...siteItems,
  ];
  if (unlinkedCount > 0) {
    options.push({
      value: SITE_FILTER_UNLINKED,
      label: `未关联账号 (${unlinkedCount})`,
      searchText: "未关联 无账号 unlinked",
    });
  }
  return options;
}

export function collectAccountFilterOptions(
  windows: readonly WindowWithLinkedAccounts[],
  siteFilter: string
): SelectOption[] {
  if (siteFilter === SITE_FILTER_UNLINKED) {
    return [{ value: ACCOUNT_FILTER_ALL, label: "全部账号", searchText: "全部 all" }];
  }

  const byPair = new Map<
    string,
    { siteKey: string; siteLabel: string; accountKey: string; accountLabel: string; windowIds: Set<string> }
  >();

  for (const win of windows) {
    for (const entry of windowLinkedAccounts(win)) {
      const siteKey = entry.site.toLocaleLowerCase();
      if (siteFilter !== SITE_FILTER_ALL && siteKey !== siteFilter) continue;
      for (const account of entry.accounts) {
        const accountKey = account.toLocaleLowerCase();
        const encoded = encodeSiteAccountFilter(siteKey, accountKey);
        let bucket = byPair.get(encoded);
        if (!bucket) {
          bucket = {
            siteKey,
            siteLabel: entry.site,
            accountKey,
            accountLabel: account,
            windowIds: new Set<string>(),
          };
          byPair.set(encoded, bucket);
        }
        bucket.windowIds.add(win.id);
      }
    }
  }

  const items = [...byPair.entries()]
    .sort(
      (a, b) =>
        b[1].windowIds.size - a[1].windowIds.size ||
        a[1].accountLabel.localeCompare(b[1].accountLabel, undefined, { sensitivity: "base" }) ||
        a[1].siteLabel.localeCompare(b[1].siteLabel, undefined, { sensitivity: "base" })
    )
    .map(([encoded, bucket]) => ({
      value: encoded,
      label:
        siteFilter === SITE_FILTER_ALL
          ? `${bucket.accountLabel} · ${bucket.siteLabel} (${bucket.windowIds.size})`
          : `${bucket.accountLabel} (${bucket.windowIds.size})`,
      searchText: `${bucket.accountLabel} ${bucket.siteLabel}`,
    }));

  return [
    {
      value: ACCOUNT_FILTER_ALL,
      label: siteFilter === SITE_FILTER_ALL ? "全部账号（所有网站）" : "全部账号",
      searchText: "全部账号 所有账号 all",
    },
    ...items,
  ];
}

export function matchesLinkedAccountFilters(
  window: WindowWithLinkedAccounts,
  siteFilter: string,
  accountFilter: string
): boolean {
  const linked = windowLinkedAccounts(window);
  if (siteFilter === SITE_FILTER_UNLINKED) {
    return linked.length === 0;
  }
  if (siteFilter !== SITE_FILTER_ALL) {
    const hasSite = linked.some((entry) => entry.site.toLocaleLowerCase() === siteFilter);
    if (!hasSite) return false;
  }
  if (accountFilter !== ACCOUNT_FILTER_ALL) {
    const decoded = decodeSiteAccountFilter(accountFilter);
    if (!decoded) return false;
    const matched = linked.some(
      (entry) =>
        entry.site.toLocaleLowerCase() === decoded.siteKey &&
        entry.accounts.some((account) => account.toLocaleLowerCase() === decoded.accountKey)
    );
    if (!matched) return false;
  }
  return true;
}

export function isSiteHighlighted(
  site: string,
  siteFilter: string,
  accountFilter: string,
  normalizedQuery = ""
): boolean {
  const siteKey = site.toLocaleLowerCase();
  if (siteFilter !== SITE_FILTER_ALL && siteFilter !== SITE_FILTER_UNLINKED && siteKey === siteFilter) {
    return true;
  }
  const decoded = decodeSiteAccountFilter(accountFilter);
  if (decoded !== null && decoded.siteKey === siteKey) {
    return true;
  }
  return Boolean(normalizedQuery && siteKey.includes(normalizedQuery));
}

export function isAccountHighlighted(
  site: string,
  account: string,
  accountFilter: string,
  normalizedQuery: string
): boolean {
  const siteKey = site.toLocaleLowerCase();
  const accountKey = account.toLocaleLowerCase();
  const decoded = decodeSiteAccountFilter(accountFilter);
  if (decoded && decoded.siteKey === siteKey && decoded.accountKey === accountKey) {
    return true;
  }
  if (normalizedQuery && accountKey.includes(normalizedQuery)) {
    return true;
  }
  return false;
}
