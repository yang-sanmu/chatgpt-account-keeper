import type {
  Operation,
  ProfileInfo,
  ProfileKind,
  ProfileKindSummary,
  ProfileScanResult,
} from "@/ipc/types";

interface CleanResult {
  profilesCleaned?: number;
  freedBytes?: number;
  freedFiles?: number;
  skipped?: Array<{ kind?: ProfileKind; name?: string; wholeKind?: boolean }>;
  scope?: "all" | "linked" | "orphan";
  kind?: ProfileKind | null;
}

const KNOWN_KINDS: readonly ProfileKind[] = ["chatgpt", "temporary-window", "icloud", "do"];

/// 四类 Profile 的目录名可能重复（理论上），所以条目一律用「类型 + 目录名」识别。
export function profileKey(profile: Pick<ProfileInfo, "kind" | "name">): string {
  return `${profile.kind}:${profile.name}`;
}

/// 操作的 resourceId：ChatGPT 保持旧格式（只有目录名），其余三类是 `类型:目录名`。
export function parseProfileResourceId(resourceId: string | null | undefined):
  | { kind: ProfileKind; name: string }
  | null {
  if (!resourceId) return null;
  const separator = resourceId.indexOf(":");
  if (separator > 0) {
    const kind = resourceId.slice(0, separator);
    if ((KNOWN_KINDS as readonly string[]).includes(kind)) {
      return { kind: kind as ProfileKind, name: resourceId.slice(separator + 1) };
    }
  }
  return { kind: "chatgpt", name: resourceId };
}

function recomputeKinds(
  kinds: ProfileKindSummary[],
  profiles: ProfileInfo[],
): ProfileKindSummary[] {
  return kinds.map((summary) => {
    if (summary.error) return summary;
    const list = profiles.filter((profile) => profile.kind === summary.kind);
    return {
      ...summary,
      count: list.length,
      linked: list.filter((profile) => profile.linked).length,
      orphans: list.filter((profile) => !profile.linked).length,
      busy: list.filter((profile) => profile.busy).length,
      bytes: list.reduce((total, profile) => total + profile.bytes, 0),
      cacheBytes: list.reduce((total, profile) => total + profile.cacheBytes, 0),
    };
  });
}

function withRecomputedTotals(
  scan: ProfileScanResult,
  profiles: ProfileInfo[],
  archives: ProfileInfo[],
): ProfileScanResult {
  const orphans = profiles.filter((profile) => !profile.linked);
  const sum = (items: ProfileInfo[], field: "bytes" | "cacheBytes") =>
    items.reduce((total, profile) => total + profile[field], 0);
  return {
    ...scan,
    profiles,
    orphans,
    archives,
    kinds: recomputeKinds(scan.kinds, profiles),
    totals: {
      ...scan.totals,
      profiles: profiles.length,
      linked: profiles.length - orphans.length,
      orphans: orphans.length,
      bytes: sum(profiles, "bytes"),
      cacheBytes: sum(profiles, "cacheBytes"),
      orphanBytes: sum(orphans, "bytes"),
      archiveCount: archives.length,
      archiveBytes: sum(archives, "bytes"),
    },
  };
}

function applyCacheClean(
  scan: ProfileScanResult,
  operation: Operation,
): ProfileScanResult {
  const result = operation.result as CleanResult | null;
  if (!result || (result.profilesCleaned ?? 0) <= 0) return scan;

  const skippedItems = result.skipped ?? [];
  const skipped = new Set(
    skippedItems
      .filter((item) => !item.wholeKind && typeof item.name === "string")
      .map((item) => profileKey({ kind: item.kind ?? "chatgpt", name: item.name! })),
  );
  // 整类跳过（根目录异常、读不到归属）：这一类一个都没清，行上的缓存数不能动。
  const skippedKinds = new Set(
    skippedItems.filter((item) => item.wholeKind && item.kind).map((item) => item.kind!),
  );
  const target = parseProfileResourceId(operation.resourceId);
  const kindFilter = result.kind ?? null;
  let remainingFreedBytes = Math.max(0, result.freedBytes ?? 0);
  let remainingFreedFiles = Math.max(0, result.freedFiles ?? 0);

  const profiles = scan.profiles.map((profile) => {
    if (profile.archived || skipped.has(profileKey(profile)) || skippedKinds.has(profile.kind)) {
      return profile;
    }
    if (target && (profile.kind !== target.kind || profile.name !== target.name)) return profile;
    if (!target && kindFilter && profile.kind !== kindFilter) return profile;
    if (!target && result.scope === "linked" && !profile.linked) return profile;
    if (!target && result.scope === "orphan" && profile.linked) return profile;

    // 清理会完整移除该 Profile 已统计的可重建缓存目录。单条操作优先采用后端的
    // 实际释放量；批量操作没有逐项明细，使用扫描时的 cacheBytes 做确定性扣减。
    const freedBytes = target
      ? Math.min(profile.cacheBytes, remainingFreedBytes)
      : profile.cacheBytes;
    const freedFiles = target
      ? Math.min(profile.cacheFiles, remainingFreedFiles)
      : profile.cacheFiles;
    remainingFreedBytes -= freedBytes;
    remainingFreedFiles -= freedFiles;
    return {
      ...profile,
      bytes: Math.max(0, profile.bytes - freedBytes),
      files: Math.max(0, profile.files - freedFiles),
      cacheBytes: 0,
      cacheFiles: 0,
    };
  });
  return withRecomputedTotals(scan, profiles, scan.archives ?? []);
}

// Profile 操作的结果足以更新当前目录快照；无需为了移动或删除一项再次递归扫描全部目录。
export function applyProfileOperation(
  scan: ProfileScanResult | null,
  operation: Operation,
): ProfileScanResult | null {
  if (!scan || operation.state !== "succeeded") return scan;
  if (operation.kind === "profile-cache-clean") {
    return applyCacheClean(scan, operation);
  }
  const archive = operation.kind === "profile-orphan-archive";
  const restore = operation.kind === "profile-archive-restore";
  const purge = operation.kind === "profile-orphan-purge" || operation.kind === "profile-archive-purge";
  if (!archive && !restore && !purge) return scan;
  const target = parseProfileResourceId(operation.resourceId);
  if (!target) return scan;
  const fromArchive = restore || operation.kind === "profile-archive-purge";
  const source = fromArchive ? scan.archives ?? [] : scan.profiles;
  const previous = source.find(
    (profile) => profile.kind === target.kind && profile.name === target.name,
  );
  if (!previous) return scan;
  const result = operation.result as { name?: string; accountIds?: string[]; accountLabels?: string[] } | null;
  if ((archive || restore) && !result?.name) return scan;
  const isPrevious = (profile: ProfileInfo) => profileKey(profile) === profileKey(previous);
  let profiles = fromArchive ? scan.profiles : scan.profiles.filter((p) => !isPrevious(p));
  let archives = fromArchive ? (scan.archives ?? []).filter((p) => !isPrevious(p)) : scan.archives ?? [];
  if (archive || restore) {
    const accountIds = restore ? result?.accountIds ?? [] : [];
    const moved: ProfileInfo = {
      ...previous, name: result!.name!, archived: archive, linked: accountIds.length > 0,
      accountIds, accountLabels: restore ? result?.accountLabels ?? [] : [],
    };
    if (archive) archives = [...archives, moved];
    else profiles = [...profiles, moved];
  }
  return withRecomputedTotals(scan, profiles, archives);
}

interface AccountProfileResult {
  action?: "detach" | "archive" | "purge";
  name?: string;
  archived?: boolean;
  deleted?: boolean;
  missing?: boolean;
}

export function applyAccountProfileRemoval(
  scan: ProfileScanResult | null,
  accountId: string,
  rawResult: unknown,
): ProfileScanResult | null {
  if (!scan || !rawResult || typeof rawResult !== "object") return scan;
  const result = rawResult as AccountProfileResult;
  const source = scan.profiles.find(
    (profile) => profile.kind === "chatgpt" && profile.accountIds.includes(accountId),
  );
  if (!source) return scan;
  const isSource = (profile: ProfileInfo) => profileKey(profile) === profileKey(source);

  const accountIndex = source.accountIds.indexOf(accountId);
  const detached: ProfileInfo = {
    ...source,
    linked: source.accountIds.length > 1,
    accountIds: source.accountIds.filter((id) => id !== accountId),
    accountLabels: source.accountLabels.filter((_label, index) => index !== accountIndex),
  };
  if (result.action === "purge" && (result.deleted || result.missing)) {
    return withRecomputedTotals(
      scan,
      scan.profiles.filter((profile) => !isSource(profile)),
      scan.archives ?? [],
    );
  }
  if (result.action === "archive" && result.archived && result.name) {
    return withRecomputedTotals(
      scan,
      scan.profiles.filter((profile) => !isSource(profile)),
      [...(scan.archives ?? []), {
        ...detached,
        name: result.name,
        archived: true,
        linked: false,
        accountIds: [],
        accountLabels: [],
      }],
    );
  }
  // detach，或永久删除在落盘后失败并恢复成孤儿目录：账号关联消失，但目录仍在。
  return withRecomputedTotals(
    scan,
    scan.profiles.map((profile) => isSource(profile) ? detached : profile),
    scan.archives ?? [],
  );
}
