import { describe, expect, it } from "vitest";
import type { DoAccountCatalog, DoAccountView, DoDropletView } from "@/ipc/coreBindings";
import {
  FALLBACK_REGIONS,
  checkRegionSizeCompatibility,
  countRegionsSupportingSize,
  estimatePoolCost,
  findCheapestCommonSizeForTargets,
  getAvailableSizesForRegion,
  mergeAccountCatalogs,
  resolveCatalogForAccount,
  resolveEffectiveRegion,
} from "./catalog";

function makeAccount(
  id: string,
  catalog: DoAccountCatalog | null,
): DoAccountView {
  return {
    id,
    name: id,
    sortOrder: 0,
    enabled: true,
    lifecycleStatus: "active",
    hasApiToken: true,
    tokenHint: "dop_v1_****1234",
    email: null,
    doAccountStatus: "active",
    dropletLimit: 10,
    balance: null,
    catalog,
    region: "",
    size: "",
    snapshotMode: "cloud_init",
    pinnedSnapshotId: "",
    defaultCount: null,
    profileRel: `do-profiles/${id}`,
    profileExists: false,
    browserEngine: "chrome",
    browserState: "closed",
    browserOpenedAt: null,
    proxyId: null,
    proxyName: null,
    proxyUnavailable: false,
    timezoneMode: "auto",
    localeMode: "auto",
    timezone: null,
    locale: null,
    exitIp: null,
    detectedAt: null,
    note: "",
    lastSyncedAt: null,
    lastError: null,
    snapshotCount: 0,
    activeDropletCount: 0,
    tempMotherCount: 0,
    snapshotStale: false,
    createdAt: "2026-12-25T00:00:00Z",
    updatedAt: "2026-12-25T00:00:00Z",
  };
}

function makeDroplet(
  accountId: string,
  dropletId: string,
  sizeSlug: string,
): DoDropletView {
  return {
    accountId,
    accountName: accountId,
    dropletId,
    name: `vpn-${dropletId}`,
    region: "sfo3",
    sizeSlug,
    status: "active",
    publicIpv4: "198.51.100.1",
    tags: ["vpn-pool"],
    batchTag: null,
    isTempMother: false,
    presetId: null,
    useCloudInit: true,
    importedVlessNodeId: null,
    importedHy2NodeId: null,
    createdAt: null,
    syncedAt: "2026-12-25T00:00:00Z",
  };
}

describe("do-pool catalog helpers", () => {
  it("fallback regions cover sfo1, sfo2, sfo3, nyc2, ams2, and atl1 without fabricating conflicts", () => {
    const slugs = FALLBACK_REGIONS.map((r) => r.slug);
    expect(slugs).toContain("sfo1");
    expect(slugs).toContain("sfo2");
    expect(slugs).toContain("sfo3");
    expect(slugs).toContain("nyc2");
    expect(slugs).toContain("ams2");
    expect(slugs).toContain("atl1");

    const fallback = resolveCatalogForAccount(null, undefined, []);
    expect(fallback.source).toBe("static_fallback");
    expect(
      checkRegionSizeCompatibility(fallback, "sfo3", "s-1vcpu-512mb-10gb"),
    ).toBeNull();
  });

  it("treats /v2/regions sizes as the source of truth even when /v2/sizes still lists sfo3", () => {
    const liveCatalog: DoAccountCatalog = {
      regions: [
        {
          slug: "sfo3",
          name: "San Francisco 3",
          available: true,
          sizes: ["s-1vcpu-1gb", "s-1vcpu-2gb"],
        },
        {
          slug: "sfo1",
          name: "San Francisco 1",
          available: false,
          sizes: [],
        },
      ],
      sizes: [
        {
          slug: "s-1vcpu-512mb-10gb",
          memoryMb: 512,
          vcpus: 1,
          diskGb: 10,
          transferTb: 0.5,
          priceMonthly: 4,
          priceHourly: 0.00595,
          regions: ["sfo3"], // stale /v2/sizes claim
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
          regions: ["sfo3"],
          available: true,
          description: "Basic",
        },
      ],
      syncedAt: "2026-12-25T10:00:00Z",
    };

    const resolved = resolveCatalogForAccount(liveCatalog, undefined, []);
    const sizes = getAvailableSizesForRegion(resolved, "sfo3");
    expect(sizes.isRegionFiltered).toBe(true);
    expect(sizes.all.map((s) => s.slug)).toEqual(["s-1vcpu-1gb", "s-1vcpu-2gb"]);

    const issue = checkRegionSizeCompatibility(
      resolved,
      "sfo3",
      "s-1vcpu-512mb-10gb",
    );
    expect(issue?.kind).toBe("size_unavailable");
    expect(issue?.cheapest?.slug).toBe("s-1vcpu-1gb");

    const unavailIssue = checkRegionSizeCompatibility(
      resolved,
      "sfo1",
      "s-1vcpu-1gb",
    );
    expect(unavailIssue?.kind).toBe("region_unavailable");

    const support = countRegionsSupportingSize(resolved, "s-1vcpu-512mb-10gb");
    expect(support).toEqual({
      supported: 0,
      totalAvailable: 1,
      sampleSlugs: [],
    });
  });

  it("estimates pool cost using actual synced and fallback droplet rates and tracks unknown sizes", () => {
    const acc = makeAccount("a1", {
      regions: [],
      sizes: [
        {
          slug: "c-2",
          memoryMb: 4096,
          vcpus: 2,
          diskGb: 25,
          transferTb: 4,
          priceMonthly: 42,
          priceHourly: 0.0625,
          regions: ["sfo3"],
          available: true,
          description: "CPU-Optimized",
        },
      ],
      syncedAt: "2026-12-25T10:00:00Z",
    });

    const estimate = estimatePoolCost(
      [
        makeDroplet("a1", "1", "s-1vcpu-1gb"),
        makeDroplet("a1", "2", "c-2"),
        makeDroplet("a1", "3", "custom-unknown-size"),
      ],
      [acc],
    );

    expect(estimate.knownCount).toBe(2);
    expect(estimate.unknownCount).toBe(1);
    expect(estimate.perHour).toBe((0.00893 + 0.0625).toFixed(3));
  });

  it("ignores sizes from unavailable regions during merge, intersects common sizes across accounts, and resolves snapshot regions", () => {
    const accA = makeAccount("a", {
      regions: [
        { slug: "sfo1", name: "San Francisco 1", available: false, sizes: ["s-1vcpu-512mb-10gb"] },
        { slug: "sfo2", name: "San Francisco 2", available: true, sizes: ["s-1vcpu-1gb", "s-1vcpu-2gb"] },
      ],
      sizes: [
        { slug: "s-1vcpu-1gb", memoryMb: 1024, vcpus: 1, diskGb: 25, transferTb: 1, priceMonthly: 6, priceHourly: 0.00893, regions: ["sfo2"], available: true, description: "Basic" },
        { slug: "s-1vcpu-2gb", memoryMb: 2048, vcpus: 1, diskGb: 50, transferTb: 2, priceMonthly: 12, priceHourly: 0.01786, regions: ["sfo2", "sfo3"], available: true, description: "Basic" },
      ],
      syncedAt: "2026-12-25T10:00:00Z",
    });
    const accB = makeAccount("b", {
      regions: [
        { slug: "sfo1", name: "San Francisco 1", available: true, sizes: ["s-1vcpu-2gb"] },
        { slug: "sfo3", name: "San Francisco 3", available: true, sizes: ["s-1vcpu-1gb-amd", "s-1vcpu-2gb"] },
      ],
      sizes: [
        { slug: "s-1vcpu-1gb-amd", memoryMb: 1024, vcpus: 1, diskGb: 25, transferTb: 1, priceMonthly: 7, priceHourly: 0.01042, regions: ["sfo3"], available: true, description: "Basic AMD" },
        { slug: "s-1vcpu-2gb", memoryMb: 2048, vcpus: 1, diskGb: 50, transferTb: 2, priceMonthly: 12, priceHourly: 0.01786, regions: ["sfo2", "sfo3"], available: true, description: "Basic" },
      ],
      syncedAt: "2026-12-25T10:01:00Z",
    });

    const merged = mergeAccountCatalogs([accA, accB])!;
    const sfo1 = merged.regions!.find((r) => r.slug === "sfo1")!;
    expect(sfo1.available).toBe(true);
    expect(sfo1.sizes).toEqual(["s-1vcpu-2gb"]);

    const catA = resolveCatalogForAccount(null, accA, []);
    const catB = resolveCatalogForAccount(null, accB, []);
    const common = findCheapestCommonSizeForTargets(
      [
        { catalog: catA, region: "sfo2" },
        { catalog: catB, region: "sfo3" },
      ],
      catA.sizeMap,
    );
    expect(common?.slug).toBe("s-1vcpu-2gb");

    const resolvedSnapRegion = resolveEffectiveRegion({
      accountRegion: "",
      snapshotMode: "pinned",
      pinnedSnapshotId: "snap-2",
      accountSnapshots: [
        {
          accountId: "a",
          accountName: "a",
          snapshotId: "snap-1",
          name: "s1",
          regions: ["sgp1"],
          sizeGb: 2,
          minDiskSize: 10,
          presetId: null,
          presetKeyFingerprint: null,
          matchesActivePreset: true,
          createdAt: null,
          syncedAt: "2026-12-25T10:00:00Z",
        },
        {
          accountId: "a",
          accountName: "a",
          snapshotId: "snap-2",
          name: "s2",
          regions: ["sfo3"],
          sizeGb: 2,
          minDiskSize: 10,
          presetId: null,
          presetKeyFingerprint: null,
          matchesActivePreset: true,
          createdAt: null,
          syncedAt: "2026-12-25T10:00:00Z",
        },
      ],
    });
    expect(resolvedSnapRegion).toBe("sfo3");
  });
});
