import { describe, expect, it } from "vitest";
import { normalizeProfileScan } from "../normalize";
import { applyAccountProfileRemoval, applyProfileOperation } from "../profileUpdates";
import { makeOperation, makeProfileInfo, makeProfileScan } from "@/test/harness";

it("preserves actionable archives through scan normalization", () => {
  const archive = { name: "old__2026", archived: true, linked: false, nonStandardReference: false, accountIds: [], accountLabels: [], busy: false, bytes: 25, files: 1, cacheBytes: 0, cacheFiles: 0 };
  const scan = normalizeProfileScan({ ...makeProfileScan(), archives: [archive] });
  // 旧版核心不返回 kind，那时只有 ChatGPT Profile。
  expect(scan?.archives).toEqual([{ ...archive, kind: "chatgpt" }]);
  expect(normalizeProfileScan({ ...makeProfileScan(), archives: [{}] })).toBeNull();
});

describe("Profile cache updates", () => {
  it("uses a successful single-profile clean result without rescanning", () => {
    const linked = makeProfileInfo({
      name: "linked",
      linked: true,
      bytes: 1_000,
      files: 20,
      cacheBytes: 300,
      cacheFiles: 5,
    });
    const scan = normalizeProfileScan(makeProfileScan({ profiles: [linked], orphans: [] }))!;
    const next = applyProfileOperation(scan, makeOperation({
      kind: "profile-cache-clean",
      resourceId: "linked",
      state: "succeeded",
      result: { profilesCleaned: 1, freedBytes: 300, freedFiles: 5, skipped: [] },
    }));

    expect(next?.profiles[0]).toMatchObject({
      bytes: 700,
      files: 15,
      cacheBytes: 0,
      cacheFiles: 0,
    });
    expect(next?.totals.cacheBytes).toBe(0);
  });

  it("respects scope for a bulk clean", () => {
    const linked = makeProfileInfo({ name: "linked", linked: true, bytes: 500, cacheBytes: 100 });
    const orphan = makeProfileInfo({ name: "orphan", linked: false, bytes: 600, cacheBytes: 200 });
    const scan = normalizeProfileScan(makeProfileScan({ profiles: [linked, orphan], orphans: [orphan] }))!;
    const next = applyProfileOperation(scan, makeOperation({
      kind: "profile-cache-clean",
      resourceId: null,
      state: "succeeded",
      result: { profilesCleaned: 1, freedBytes: 100, scope: "linked", skipped: [] },
    }));

    expect(next?.profiles.find((profile) => profile.name === "linked")?.cacheBytes).toBe(0);
    expect(next?.profiles.find((profile) => profile.name === "orphan")?.cacheBytes).toBe(200);
    expect(next?.totals.cacheBytes).toBe(200);
  });
});

describe("account-centered Profile lifecycle", () => {
  it("removes a purged account Profile from an existing storage snapshot", () => {
    const profile = makeProfileInfo({
      name: "acc-1",
      linked: true,
      accountIds: ["acc-1"],
      accountLabels: ["user@example.com"],
      bytes: 1_000,
    });
    const scan = normalizeProfileScan(makeProfileScan({ profiles: [profile], orphans: [] }))!;

    const next = applyAccountProfileRemoval(scan, "acc-1", {
      action: "purge",
      deleted: true,
    });

    expect(next?.profiles).toEqual([]);
    expect(next?.totals.profiles).toBe(0);
    expect(next?.totals.bytes).toBe(0);
  });

  it("turns a retained Profile into an orphan when only the account is detached", () => {
    const profile = makeProfileInfo({
      name: "acc-1",
      linked: true,
      accountIds: ["acc-1"],
      accountLabels: ["user@example.com"],
    });
    const scan = normalizeProfileScan(makeProfileScan({ profiles: [profile], orphans: [] }))!;

    const next = applyAccountProfileRemoval(scan, "acc-1", { action: "detach" });

    expect(next?.profiles[0]).toMatchObject({ linked: false, accountIds: [], accountLabels: [] });
    expect(next?.orphans).toHaveLength(1);
  });
});

describe("multi-kind Profile snapshot", () => {
  it("rejects unknown kinds instead of guessing", () => {
    const bad = makeProfileInfo({ kind: "firefox" });
    expect(normalizeProfileScan(makeProfileScan({ profiles: [bad], orphans: [] }))).toBeNull();
  });

  it("cleans only the targeted kind when two kinds share a directory name", () => {
    const tw = makeProfileInfo({ kind: "temporary-window", name: "same", bytes: 900, cacheBytes: 400 });
    const gpt = makeProfileInfo({ kind: "chatgpt", name: "same", bytes: 800, cacheBytes: 300 });
    const scan = normalizeProfileScan(makeProfileScan({ profiles: [tw, gpt], orphans: [] }))!;
    const next = applyProfileOperation(scan, makeOperation({
      kind: "profile-cache-clean",
      resourceId: "temporary-window:same",
      state: "succeeded",
      result: { profilesCleaned: 1, freedBytes: 400, freedFiles: 5, skipped: [] },
    }));
    expect(next?.profiles.find((p) => p.kind === "temporary-window")?.cacheBytes).toBe(0);
    expect(next?.profiles.find((p) => p.kind === "chatgpt")?.cacheBytes).toBe(300);
  });

  it("bulk clean of one kind leaves other kinds and keeps per-kind summaries in sync", () => {
    const ic = makeProfileInfo({ kind: "icloud", name: "icloud_a", bytes: 1000, cacheBytes: 600 });
    const dob = makeProfileInfo({ kind: "do", name: "doacc_a", bytes: 500, cacheBytes: 200 });
    const raw = {
      ...makeProfileScan({ profiles: [ic, dob], orphans: [] }),
      kinds: [
        { kind: "icloud", label: "iCloud", root: "icloud-profiles", count: 1, linked: 1, orphans: 0, busy: 0, bytes: 1000, cacheBytes: 600, trashCount: 0, trashBytes: 0, error: null },
        { kind: "do", label: "DO", root: "do-profiles", count: 1, linked: 1, orphans: 0, busy: 0, bytes: 500, cacheBytes: 200, trashCount: 0, trashBytes: 0, error: null },
      ],
    };
    const scan = normalizeProfileScan(raw)!;
    const next = applyProfileOperation(scan, makeOperation({
      kind: "profile-cache-clean",
      resourceId: null,
      state: "succeeded",
      result: { profilesCleaned: 1, freedBytes: 600, scope: "all", kind: "icloud", skipped: [] },
    }))!;
    expect(next.kinds.find((k) => k.kind === "icloud")).toMatchObject({ cacheBytes: 0, bytes: 400 });
    expect(next.kinds.find((k) => k.kind === "do")).toMatchObject({ cacheBytes: 200, bytes: 500 });
  });

  it("purging an owned orphan removes only that kind's entry", () => {
    const orphan = makeProfileInfo({ kind: "do", name: "doacc_gone", linked: false });
    const scan = normalizeProfileScan(makeProfileScan({ profiles: [orphan], orphans: [orphan] }))!;
    const next = applyProfileOperation(scan, makeOperation({
      kind: "profile-orphan-purge",
      resourceId: "do:doacc_gone",
      state: "succeeded",
      result: { deleted: true },
    }));
    expect(next?.profiles).toHaveLength(0);
    expect(next?.totals.orphans).toBe(0);
  });
});

describe("clean-all snapshot updates", () => {
  function fourKinds() {
    const rows = [
      makeProfileInfo({ kind: "chatgpt", name: "acc_1", cacheBytes: 100, bytes: 500 }),
      makeProfileInfo({ kind: "temporary-window", name: "tmp_a", cacheBytes: 200, bytes: 500 }),
      makeProfileInfo({ kind: "icloud", name: "icloud_a", cacheBytes: 300, bytes: 500 }),
      makeProfileInfo({ kind: "do", name: "doacc_a", cacheBytes: 400, bytes: 500 }),
    ];
    return normalizeProfileScan(makeProfileScan({ profiles: rows, orphans: [] }))!;
  }

  it("clean-all without a kind tag zeroes every kind", () => {
    const next = applyProfileOperation(fourKinds(), makeOperation({
      kind: "profile-cache-clean", resourceId: null, state: "succeeded",
      result: { profilesCleaned: 4, freedBytes: 1000, scope: "all", kind: null, skipped: [] },
    }))!;
    expect(next.profiles.map((p) => p.cacheBytes)).toEqual([0, 0, 0, 0]);
    expect(next.totals.cacheBytes).toBe(0);
  });

  it("a whole-kind skip leaves that kind's rows untouched", () => {
    const next = applyProfileOperation(fourKinds(), makeOperation({
      kind: "profile-cache-clean", resourceId: null, state: "succeeded",
      result: {
        profilesCleaned: 3, freedBytes: 900, scope: "all", kind: null,
        skipped: [{ kind: "chatgpt", name: "profiles", wholeKind: true, reason: "根目录不可用" }],
      },
    }))!;
    expect(next.profiles.find((p) => p.kind === "chatgpt")?.cacheBytes).toBe(100);
    expect(next.profiles.filter((p) => p.kind !== "chatgpt").every((p) => p.cacheBytes === 0)).toBe(true);
  });
});

