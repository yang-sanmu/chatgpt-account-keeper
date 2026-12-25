import type {
  DoAccountCatalog,
  DoAccountView,
  DoCatalogRegion,
  DoCatalogSize,
  DoDropletView,
  DoSnapshotView,
} from "@/ipc/coreBindings";

export const REGION_CN_NAMES: Record<string, string> = {
  sgp1: "新加坡",
  blr1: "班加罗尔（印度）",
  sfo1: "旧金山 1",
  sfo2: "旧金山 2",
  sfo3: "旧金山 3",
  nyc1: "纽约 1",
  nyc2: "纽约 2",
  nyc3: "纽约 3",
  fra1: "法兰克福",
  lon1: "伦敦",
  ams2: "阿姆斯特丹 2",
  ams3: "阿姆斯特丹 3",
  tor1: "多伦多",
  syd1: "悉尼",
  atl1: "亚特兰大",
};

export interface NormalizedCatalogRegion {
  slug: string;
  name: string;
  available: boolean;
  sizes: string[];
}

export interface NormalizedCatalogSize {
  slug: string;
  memoryMb: number;
  vcpus: number;
  diskGb: number;
  transferTb: number;
  priceMonthly: number;
  priceHourly: number;
  regions: string[];
  available: boolean;
  description: string;
}

export const FALLBACK_REGIONS: NormalizedCatalogRegion[] = [
  { slug: "sgp1", name: "Singapore 1", available: true, sizes: [] },
  { slug: "blr1", name: "Bangalore 1", available: true, sizes: [] },
  { slug: "sfo1", name: "San Francisco 1", available: true, sizes: [] },
  { slug: "sfo2", name: "San Francisco 2", available: true, sizes: [] },
  { slug: "sfo3", name: "San Francisco 3", available: true, sizes: [] },
  { slug: "nyc1", name: "New York 1", available: true, sizes: [] },
  { slug: "nyc2", name: "New York 2", available: true, sizes: [] },
  { slug: "nyc3", name: "New York 3", available: true, sizes: [] },
  { slug: "fra1", name: "Frankfurt 1", available: true, sizes: [] },
  { slug: "lon1", name: "London 1", available: true, sizes: [] },
  { slug: "ams2", name: "Amsterdam 2", available: true, sizes: [] },
  { slug: "ams3", name: "Amsterdam 3", available: true, sizes: [] },
  { slug: "tor1", name: "Toronto 1", available: true, sizes: [] },
  { slug: "syd1", name: "Sydney 1", available: true, sizes: [] },
  { slug: "atl1", name: "Atlanta 1", available: true, sizes: [] },
];

export const FALLBACK_SIZES: NormalizedCatalogSize[] = [
  {
    slug: "s-1vcpu-512mb-10gb",
    memoryMb: 512,
    vcpus: 1,
    diskGb: 10,
    transferTb: 0.5,
    priceMonthly: 4,
    priceHourly: 0.00595,
    regions: [],
    available: true,
    description: "Basic",
  },
  {
    slug: "s-1vcpu-1gb",
    memoryMb: 1024,
    vcpus: 1,
    diskGb: 25,
    transferTb: 1,
    priceMonthly: 6,
    priceHourly: 0.00893,
    regions: [],
    available: true,
    description: "Basic",
  },
  {
    slug: "s-1vcpu-1gb-amd",
    memoryMb: 1024,
    vcpus: 1,
    diskGb: 25,
    transferTb: 1,
    priceMonthly: 7,
    priceHourly: 0.01042,
    regions: [],
    available: true,
    description: "Basic AMD",
  },
  {
    slug: "s-1vcpu-1gb-intel",
    memoryMb: 1024,
    vcpus: 1,
    diskGb: 25,
    transferTb: 1,
    priceMonthly: 7,
    priceHourly: 0.01042,
    regions: [],
    available: true,
    description: "Basic Intel",
  },
  {
    slug: "s-1vcpu-2gb",
    memoryMb: 2048,
    vcpus: 1,
    diskGb: 50,
    transferTb: 2,
    priceMonthly: 12,
    priceHourly: 0.01786,
    regions: [],
    available: true,
    description: "Basic",
  },
  {
    slug: "s-2vcpu-2gb",
    memoryMb: 2048,
    vcpus: 2,
    diskGb: 60,
    transferTb: 3,
    priceMonthly: 18,
    priceHourly: 0.02679,
    regions: [],
    available: true,
    description: "Basic",
  },
  {
    slug: "s-2vcpu-4gb",
    memoryMb: 4096,
    vcpus: 2,
    diskGb: 80,
    transferTb: 4,
    priceMonthly: 24,
    priceHourly: 0.03571,
    regions: [],
    available: true,
    description: "Basic",
  },
  {
    slug: "s-4vcpu-8gb",
    memoryMb: 8192,
    vcpus: 4,
    diskGb: 160,
    transferTb: 5,
    priceMonthly: 48,
    priceHourly: 0.07143,
    regions: [],
    available: true,
    description: "Basic",
  },
];

const FALLBACK_SIZE_MAP = new Map(FALLBACK_SIZES.map((s) => [s.slug, s]));

export type CatalogSource = "account" | "pool_fallback" | "static_fallback";

export interface ResolvedCatalog {
  source: CatalogSource;
  hasLiveRegions: boolean;
  hasLiveSizes: boolean;
  regions: NormalizedCatalogRegion[];
  sizes: NormalizedCatalogSize[];
  sizeMap: Map<string, NormalizedCatalogSize>;
  regionMap: Map<string, NormalizedCatalogRegion>;
  syncedAt: string | null;
}

export interface RegionSizeIssue {
  kind: "region_unknown" | "region_unavailable" | "size_unavailable";
  region: string;
  size: string;
  cheapest: NormalizedCatalogSize | null;
  advisory: boolean;
  message: string;
}

function normalizeRegion(r: DoCatalogRegion): NormalizedCatalogRegion {
  return {
    slug: r.slug.trim().toLowerCase(),
    name: r.name,
    available: r.available,
    sizes: (r.sizes ?? []).map((s) => s.trim().toLowerCase()).filter(Boolean),
  };
}

function normalizeSize(s: DoCatalogSize): NormalizedCatalogSize {
  return {
    slug: s.slug.trim().toLowerCase(),
    memoryMb: s.memoryMb,
    vcpus: s.vcpus,
    diskGb: s.diskGb,
    transferTb: s.transferTb ?? 0,
    priceMonthly: s.priceMonthly ?? 0,
    priceHourly: s.priceHourly ?? 0,
    regions: (s.regions ?? [])
      .map((r) => r.trim().toLowerCase())
      .filter(Boolean),
    available: s.available,
    description: s.description,
  };
}

export interface PoolCostEstimate {
  perHour: string;
  perDay: string;
  perMonth: string;
  dropletCount: number;
  knownCount: number;
  unknownCount: number;
  sizeBreakdown: string;
}

export function formatMonthlyPrice(priceMonthly: number): string {
  if (!Number.isFinite(priceMonthly) || priceMonthly <= 0) return "";
  const formatted = Number.isInteger(priceMonthly)
    ? String(priceMonthly)
    : priceMonthly.toFixed(2).replace(/\.?0+$/, "");
  return `$${formatted}/月`;
}

export function formatMemory(memoryMb: number): string {
  if (!Number.isFinite(memoryMb) || memoryMb <= 0) return "";
  if (memoryMb < 1024) return `${memoryMb}MB`;
  const gb = memoryMb / 1024;
  return `${Number.isInteger(gb) ? gb : gb.toFixed(1)}GB`;
}

export function formatRegionLabel(slug: string, apiName?: string): string {
  const norm = slug.trim().toLowerCase();
  if (!norm) return "";
  const cn = REGION_CN_NAMES[norm];
  if (cn) return `${norm} · ${cn}`;
  const cleanName = apiName?.trim();
  if (cleanName && cleanName.toLowerCase() !== norm) {
    return `${norm} · ${cleanName}`;
  }
  return norm;
}

export function formatSizeLabel(size: NormalizedCatalogSize): string {
  const parts: string[] = [];
  const price = formatMonthlyPrice(size.priceMonthly);
  if (price) parts.push(price);
  const specParts: string[] = [];
  if (size.vcpus > 0) specParts.push(`${size.vcpus}C`);
  const mem = formatMemory(size.memoryMb);
  if (mem) specParts.push(mem);
  if (size.diskGb > 0) specParts.push(`${size.diskGb}GB`);
  if (specParts.length > 0) parts.push(specParts.join("/"));
  return parts.length > 0 ? `${size.slug}（${parts.join(" · ")}）` : size.slug;
}

export function formatSizeShortPrice(
  slug: string,
  sizeMap: Map<string, NormalizedCatalogSize>,
): string {
  const norm = slug.trim().toLowerCase();
  const found = sizeMap.get(norm) ?? FALLBACK_SIZE_MAP.get(norm);
  return found ? formatMonthlyPrice(found.priceMonthly) : "";
}

function sortSizes(sizes: NormalizedCatalogSize[]): NormalizedCatalogSize[] {
  return [...sizes].sort((a, b) => {
    const ap = a.priceMonthly > 0 ? a.priceMonthly : Number.POSITIVE_INFINITY;
    const bp = b.priceMonthly > 0 ? b.priceMonthly : Number.POSITIVE_INFINITY;
    if (ap !== bp) return ap - bp;
    if (a.memoryMb !== b.memoryMb) return a.memoryMb - b.memoryMb;
    if (a.vcpus !== b.vcpus) return a.vcpus - b.vcpus;
    if (a.diskGb !== b.diskGb) return a.diskGb - b.diskGb;
    return a.slug.localeCompare(b.slug);
  });
}

export function isRegionDeployable(
  region: { available: boolean; sizes?: string[] | null },
  hasLiveRegions: boolean,
): boolean {
  return !hasLiveRegions || (region.available && (region.sizes?.length ?? 0) > 0);
}

function sortRegions(
  regions: NormalizedCatalogRegion[],
  hasLiveRegions = true,
): NormalizedCatalogRegion[] {
  return [...regions].sort((a, b) => {
    const aDep = isRegionDeployable(a, hasLiveRegions) ? 1 : 0;
    const bDep = isRegionDeployable(b, hasLiveRegions) ? 1 : 0;
    if (aDep !== bDep) return bDep - aDep;
    const aAvail = a.available ? 1 : 0;
    const bAvail = b.available ? 1 : 0;
    if (aAvail !== bAvail) return bAvail - aAvail;
    return a.slug.localeCompare(b.slug);
  });
}

function buildResolvedCatalog(
  catalog: DoAccountCatalog | null,
  source: CatalogSource,
): ResolvedCatalog {
  const rawRegions = catalog?.regions ?? [];
  const rawSizes = catalog?.sizes ?? [];
  const hasLiveRegions = rawRegions.length > 0;
  const hasLiveSizes = rawSizes.length > 0;
  const regions = hasLiveRegions
    ? sortRegions(rawRegions.map(normalizeRegion), true)
    : [...FALLBACK_REGIONS];
  const sizes = hasLiveSizes
    ? sortSizes(rawSizes.map(normalizeSize))
    : [...FALLBACK_SIZES];

  // Live size metadata overrides fallback metadata, while keeping fallback metadata
  // for common sizes if a restricted token only returned /v2/regions.
  const sizeMap = new Map<string, NormalizedCatalogSize>(FALLBACK_SIZE_MAP);
  for (const s of sizes) {
    sizeMap.set(s.slug, s);
  }
  const regionMap = new Map<string, NormalizedCatalogRegion>();
  for (const r of regions) {
    regionMap.set(r.slug, r);
  }
  return {
    source: hasLiveRegions || hasLiveSizes ? source : "static_fallback",
    hasLiveRegions,
    hasLiveSizes,
    regions,
    sizes,
    sizeMap,
    regionMap,
    syncedAt: catalog?.syncedAt || null,
  };
}

export function mergeCatalogList(
  catalogs: (DoAccountCatalog | null | undefined)[],
): DoAccountCatalog | null {
  const withCatalog = catalogs.filter(
    (c): c is DoAccountCatalog =>
      Boolean(c && ((c.regions?.length ?? 0) > 0 || (c.sizes?.length ?? 0) > 0)),
  );
  if (withCatalog.length === 0) return null;

  const regionAcc = new Map<
    string,
    { slug: string; name: string; available: boolean; sizes: Set<string> }
  >();
  const sizeAcc = new Map<string, NormalizedCatalogSize>();
  let latestSyncedAt = "";

  for (const cat of withCatalog) {
    if (cat.syncedAt && cat.syncedAt > latestSyncedAt) {
      latestSyncedAt = cat.syncedAt;
    }
    for (const rawR of cat.regions ?? []) {
      const r = normalizeRegion(rawR);
      const deployableSizes = r.available ? r.sizes : [];
      const prev = regionAcc.get(r.slug);
      if (!prev) {
        regionAcc.set(r.slug, {
          slug: r.slug,
          name: r.name,
          available: r.available,
          sizes: new Set(deployableSizes),
        });
      } else {
        if (!prev.name && r.name) prev.name = r.name;
        if (r.available) prev.available = true;
        for (const s of deployableSizes) prev.sizes.add(s);
      }
    }
    for (const rawS of cat.sizes ?? []) {
      const s = normalizeSize(rawS);
      const prev = sizeAcc.get(s.slug);
      if (!prev) {
        sizeAcc.set(s.slug, { ...s, regions: [...s.regions] });
      } else {
        const mergedRegions = new Set([...prev.regions, ...s.regions]);
        sizeAcc.set(s.slug, {
          ...prev,
          available: prev.available || s.available,
          priceMonthly: s.priceMonthly > 0 ? s.priceMonthly : prev.priceMonthly,
          priceHourly: s.priceHourly > 0 ? s.priceHourly : prev.priceHourly,
          regions: [...mergedRegions],
        });
      }
    }
  }

  return {
    regions: sortRegions(
      [...regionAcc.values()].map((r) => ({
        slug: r.slug,
        name: r.name,
        available: r.available,
        sizes: [...r.sizes],
      })),
      true,
    ),
    sizes: sortSizes([...sizeAcc.values()]),
    syncedAt: latestSyncedAt,
  };
}

export function mergeAccountCatalogs(
  accounts: DoAccountView[],
): DoAccountCatalog | null {
  return mergeCatalogList(accounts.map((a) => a.catalog));
}

export function resolveCatalogForAccount(
  fetchedCatalog: DoAccountCatalog | null,
  account: DoAccountView | undefined,
  allAccounts: DoAccountView[],
): ResolvedCatalog {
  if (
    fetchedCatalog &&
    ((fetchedCatalog.regions?.length ?? 0) > 0 ||
      (fetchedCatalog.sizes?.length ?? 0) > 0)
  ) {
    return buildResolvedCatalog(fetchedCatalog, "account");
  }
  if (
    account?.catalog &&
    ((account.catalog.regions?.length ?? 0) > 0 ||
      (account.catalog.sizes?.length ?? 0) > 0)
  ) {
    return buildResolvedCatalog(account.catalog, "account");
  }
  const merged = mergeAccountCatalogs(allAccounts);
  if (merged) {
    return buildResolvedCatalog(merged, "pool_fallback");
  }
  return buildResolvedCatalog(null, "static_fallback");
}

export function resolvePoolCatalog(
  accounts: DoAccountView[],
  extraCatalog?: DoAccountCatalog | null,
): ResolvedCatalog {
  const merged = mergeCatalogList([
    ...accounts.map((a) => a.catalog),
    extraCatalog,
  ]);
  if (merged) {
    return buildResolvedCatalog(merged, "pool_fallback");
  }
  return buildResolvedCatalog(null, "static_fallback");
}

export function resolveEffectiveRegion(opts: {
  explicitRegion?: string;
  accountRegion?: string;
  snapshotMode: string;
  pinnedSnapshotId?: string;
  useCloudInitOverride?: boolean | null;
  accountSnapshots: DoSnapshotView[];
}): string {
  const explicit = opts.explicitRegion?.trim();
  if (explicit) return explicit.toLowerCase();
  const accReg = opts.accountRegion?.trim();
  if (accReg) return accReg.toLowerCase();
  const useCloudInit =
    opts.useCloudInitOverride === true
      ? true
      : opts.useCloudInitOverride === false
        ? false
        : opts.snapshotMode === "cloud_init";
  if (useCloudInit) return "sgp1";
  if (opts.snapshotMode === "pinned") {
    const pinned = opts.pinnedSnapshotId?.trim();
    if (pinned) {
      const found = opts.accountSnapshots.find((s) => s.snapshotId === pinned);
      if (found?.regions[0]) return found.regions[0].toLowerCase();
    }
    return "";
  }
  return opts.accountSnapshots[0]?.regions[0]?.toLowerCase() ?? "";
}

export function isBasicLowCostSize(size: NormalizedCatalogSize): boolean {
  const slug = size.slug.toLowerCase();
  return (
    (slug.startsWith("s-") || size.description.toLowerCase().startsWith("basic")) &&
    (size.priceMonthly === 0 || size.priceMonthly <= 48)
  );
}

export function getAvailableSizesForRegion(
  catalog: ResolvedCatalog,
  regionSlug: string,
): {
  basic: NormalizedCatalogSize[];
  other: NormalizedCatalogSize[];
  all: NormalizedCatalogSize[];
  isRegionFiltered: boolean;
} {
  const normRegion = regionSlug.trim().toLowerCase();
  const reg = normRegion ? catalog.regionMap.get(normRegion) : undefined;

  let list: NormalizedCatalogSize[];
  let isRegionFiltered = false;

  if (catalog.hasLiveRegions && reg) {
    isRegionFiltered = true;
    if (!reg.available || reg.sizes.length === 0) {
      list = [];
    } else {
      // DigitalOcean /v2/regions.sizes is the source of truth for per-region provisioning.
      list = sortSizes(
        reg.sizes.map((slug) => {
          const norm = slug.toLowerCase();
          return (
            catalog.sizeMap.get(norm) ?? {
              slug: norm,
              memoryMb: 0,
              vcpus: 0,
              diskGb: 0,
              transferTb: 0,
              priceMonthly: 0,
              priceHourly: 0,
              regions: [normRegion],
              available: true,
              description: "",
            }
          );
        }),
      );
    }
  } else {
    list = catalog.sizes.filter((s) => s.available);
    if (list.length === 0) {
      list = [...FALLBACK_SIZES];
    }
  }

  const basic: NormalizedCatalogSize[] = [];
  const other: NormalizedCatalogSize[] = [];
  for (const s of list) {
    if (isBasicLowCostSize(s)) {
      basic.push(s);
    } else {
      other.push(s);
    }
  }

  return { basic, other, all: list, isRegionFiltered };
}

export function getCheapestSizeForRegion(
  catalog: ResolvedCatalog,
  regionSlug: string,
): NormalizedCatalogSize | null {
  const { all, isRegionFiltered } = getAvailableSizesForRegion(
    catalog,
    regionSlug,
  );
  if (!isRegionFiltered || all.length === 0) return null;
  return all.find((s) => s.priceMonthly > 0) ?? all[0] ?? null;
}

export function formatRegionOptionLabel(
  region: NormalizedCatalogRegion,
  catalog: ResolvedCatalog,
  availabilityRatio?: { ok: number; total: number },
): string {
  const base = formatRegionLabel(region.slug, region.name);
  if (!catalog.hasLiveRegions) return base;

  if (!region.available || region.sizes.length === 0) {
    return `${base}（不可用）`;
  }

  const cheapest = getCheapestSizeForRegion(catalog, region.slug);
  const priceTag = cheapest ? formatMonthlyPrice(cheapest.priceMonthly) : "";
  const notes: string[] = [];
  if (
    availabilityRatio &&
    availabilityRatio.total > 1 &&
    availabilityRatio.ok < availabilityRatio.total
  ) {
    notes.push(`${availabilityRatio.ok}/${availabilityRatio.total} 账号可用`);
  }
  if (priceTag) {
    notes.push(`最低 ${priceTag}`);
  }
  return notes.length > 0 ? `${base}（${notes.join(" · ")}）` : base;
}

export function checkRegionSizeCompatibility(
  catalog: ResolvedCatalog,
  regionSlug: string,
  sizeSlug: string,
): RegionSizeIssue | null {
  if (!catalog.hasLiveRegions) return null;
  const regSlug = regionSlug.trim().toLowerCase();
  const szSlug = sizeSlug.trim().toLowerCase();
  if (!regSlug || !szSlug) return null;

  const advisory = catalog.source !== "account";
  const reg = catalog.regionMap.get(regSlug);
  if (!reg) {
    if (advisory) return null;
    return {
      kind: "region_unknown",
      region: regSlug,
      size: szSlug,
      cheapest: null,
      advisory,
      message: `区域 ${regSlug} 不在该账号的 DigitalOcean 地区列表中，拉起可能会失败。`,
    };
  }
  if (!reg.available || reg.sizes.length === 0) {
    return {
      kind: "region_unavailable",
      region: regSlug,
      size: szSlug,
      cheapest: null,
      advisory,
      message: `${advisory ? "已同步目录显示：" : ""}当前账号无法在区域 ${formatRegionLabel(reg.slug, reg.name)} 创建新实例，请改选其他可用区域。`,
    };
  }
  if (!reg.sizes.some((s) => s.toLowerCase() === szSlug)) {
    const cheapest = getCheapestSizeForRegion(catalog, regSlug);
    const szPrice = formatSizeShortPrice(szSlug, catalog.sizeMap);
    const szLabel = szPrice ? `${szSlug}（${szPrice}）` : szSlug;
    const cheapText = cheapest
      ? `该区最低可用机型为 ${cheapest.slug}${cheapest.priceMonthly > 0 ? `（${formatMonthlyPrice(cheapest.priceMonthly)}）` : ""}`
      : "请从上方下拉列表改选该区支持的机型";
    return {
      kind: "size_unavailable",
      region: regSlug,
      size: szSlug,
      cheapest,
      advisory,
      message: `区域 ${formatRegionLabel(reg.slug, reg.name)} 当前不支持机型 ${szLabel}，${cheapText}。`,
    };
  }
  return null;
}

export function countRegionsSupportingSize(
  catalog: ResolvedCatalog,
  sizeSlug: string,
): { supported: number; totalAvailable: number; sampleSlugs: string[] } | null {
  if (!catalog.hasLiveRegions) return null;
  const norm = sizeSlug.trim().toLowerCase();
  if (!norm) return null;
  const availRegions = catalog.regions.filter(
    (r) => r.available && r.sizes.length > 0,
  );
  if (availRegions.length === 0) return null;
  const matching = availRegions.filter((r) =>
    r.sizes.some((s) => s.toLowerCase() === norm),
  );
  return {
    supported: matching.length,
    totalAvailable: availRegions.length,
    sampleSlugs: matching.map((r) => r.slug),
  };
}

export function findCheapestCommonSizeForTargets(
  targets: { catalog: ResolvedCatalog; region: string }[],
  fallbackSizeMap: Map<string, NormalizedCatalogSize>,
): NormalizedCatalogSize | null {
  const liveTargets = targets.filter(
    (t) => t.catalog.hasLiveRegions && t.region.trim().length > 0,
  );
  if (liveTargets.length === 0) return null;

  let common: Set<string> | null = null;
  const mergedSizeMap = new Map<string, NormalizedCatalogSize>(fallbackSizeMap);

  for (const { catalog, region } of liveTargets) {
    for (const [slug, meta] of catalog.sizeMap.entries()) {
      if (!mergedSizeMap.has(slug) || meta.priceMonthly > 0) {
        mergedSizeMap.set(slug, meta);
      }
    }
    const { all, isRegionFiltered } = getAvailableSizesForRegion(
      catalog,
      region,
    );
    if (!isRegionFiltered || all.length === 0) return null;
    const set = new Set(all.map((s) => s.slug));
    if (common === null) {
      common = set;
    } else {
      const intersection = new Set<string>();
      for (const slug of common) {
        if (set.has(slug)) intersection.add(slug);
      }
      common = intersection;
    }
    if (common.size === 0) return null;
  }

  if (!common || common.size === 0) return null;
  const sorted = sortSizes(
    [...common].map(
      (slug) =>
        mergedSizeMap.get(slug) ?? {
          slug,
          memoryMb: 0,
          vcpus: 0,
          diskGb: 0,
          transferTb: 0,
          priceMonthly: 0,
          priceHourly: 0,
          regions: [],
          available: true,
          description: "",
        },
    ),
  );
  return sorted.find((s) => s.priceMonthly > 0) ?? sorted[0] ?? null;
}

export function formatHourlyCostLabel(cost: PoolCostEstimate): string {
  if (cost.dropletCount > 0 && cost.knownCount === 0) {
    return "未知单价";
  }
  return `${cost.unknownCount > 0 ? "≥" : ""}$${cost.perHour}/小时`;
}

export function estimatePoolCost(
  droplets: DoDropletView[],
  accounts: DoAccountView[],
): PoolCostEstimate {
  if (droplets.length === 0) {
    return {
      perHour: "0.000",
      perDay: "0.00",
      perMonth: "0",
      dropletCount: 0,
      knownCount: 0,
      unknownCount: 0,
      sizeBreakdown: "",
    };
  }

  const perAccountMaps = new Map<string, Map<string, NormalizedCatalogSize>>();
  const mergedMap = new Map<string, NormalizedCatalogSize>(FALLBACK_SIZE_MAP);

  for (const acc of accounts) {
    const rawSizes = acc.catalog?.sizes ?? [];
    if (rawSizes.length === 0) continue;
    const m = new Map<string, NormalizedCatalogSize>();
    for (const rawS of rawSizes) {
      const s = normalizeSize(rawS);
      m.set(s.slug, s);
      if (s.priceHourly > 0 || s.priceMonthly > 0) {
        mergedMap.set(s.slug, s);
      }
    }
    perAccountMaps.set(acc.id, m);
  }

  let hourlyTotal = 0;
  let monthlyTotal = 0;
  let knownCount = 0;
  let unknownCount = 0;
  const priceCounts = new Map<string, number>();

  for (const d of droplets) {
    const slug = d.sizeSlug.trim().toLowerCase();
    const size =
      perAccountMaps.get(d.accountId)?.get(slug) ?? mergedMap.get(slug);
    const hourly =
      size && size.priceHourly > 0
        ? size.priceHourly
        : size && size.priceMonthly > 0
          ? size.priceMonthly / 672
          : 0;
    const monthly =
      size && size.priceMonthly > 0
        ? size.priceMonthly
        : hourly > 0
          ? hourly * 672
          : 0;

    if (hourly > 0) {
      hourlyTotal += hourly;
      monthlyTotal += monthly;
      knownCount += 1;
      const bucket = formatMonthlyPrice(Math.round(monthly * 100) / 100) || slug;
      priceCounts.set(bucket, (priceCounts.get(bucket) ?? 0) + 1);
    } else {
      unknownCount += 1;
    }
  }

  const breakdownParts = [...priceCounts.entries()]
    .sort((a, b) => b[1] - a[1])
    .slice(0, 3)
    .map(([price, count]) => `${count}台 ${price}`);

  return {
    perHour: hourlyTotal.toFixed(3),
    perDay: (hourlyTotal * 24).toFixed(2),
    perMonth: Number.isInteger(monthlyTotal)
      ? String(monthlyTotal)
      : monthlyTotal.toFixed(2).replace(/\.?0+$/, ""),
    dropletCount: droplets.length,
    knownCount,
    unknownCount,
    sizeBreakdown: breakdownParts.join(" + "),
  };
}
