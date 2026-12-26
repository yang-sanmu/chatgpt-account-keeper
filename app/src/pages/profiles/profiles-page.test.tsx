// Profile 页：四类 Profile 的展示与操作路由。
//
// 这里最容易出错的是「按钮调了哪个命令、带没带类型」：漏了 kind，后端会按 ChatGPT
// 去找同名目录，清理或删除就落到了别的 Profile 上（或报不存在）。

import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

vi.mock("@tauri-apps/plugin-opener", () => ({
  revealItemInDir: vi.fn(async () => {}),
}));

import { ProfilesPage } from "./profiles-page";
import { useKeeperStore, __resetKeeperStoreForTests } from "@/store/keeperStore";
import { normalizeProfileScan } from "@/store/normalize";
import { makeOperation, makeProfileInfo, makeProfileScan, tauri } from "@/test/harness";
import { TooltipProvider } from "@/components/ui/tooltip";

function summary(kind: string, label: string, root: string, overrides: Record<string, unknown> = {}) {
  return {
    kind, label, root, count: 1, linked: 1, orphans: 0, busy: 0,
    bytes: 1000, cacheBytes: 400, trashCount: 0, trashBytes: 0, error: null,
    ...overrides,
  };
}

function seedScan() {
  const gpt = makeProfileInfo({ kind: "chatgpt", name: "acc_1", accountIds: ["acc_1"], accountLabels: ["gpt@example.com"] });
  const icloud = makeProfileInfo({ kind: "icloud", name: "icloud_a", accountIds: ["icloud_a"], accountLabels: ["我的 iCloud"] });
  const busyWindow = makeProfileInfo({ kind: "temporary-window", name: "tmp_a", accountIds: ["tmp_a"], accountLabels: ["购物窗口"], busy: true });
  const doOrphan = makeProfileInfo({ kind: "do", name: "doacc_gone", linked: false, accountIds: [], accountLabels: [] });
  const raw = {
    ...makeProfileScan({
      profiles: [gpt, icloud, busyWindow, doOrphan],
      orphans: [doOrphan],
      totals: { profiles: 4, linked: 3, orphans: 1, bytes: 4096, cacheBytes: 2048 },
    }),
    kinds: [
      summary("chatgpt", "ChatGPT", "profiles"),
      summary("temporary-window", "临时窗口", "temporary-windows", { busy: 1 }),
      summary("icloud", "iCloud", "icloud-profiles"),
      summary("do", "DO", "do-profiles", { linked: 0, orphans: 1 }),
    ],
    backups: { path: "C:/data/backups", count: 6, bytes: 2_600_000_000 },
  };
  const scan = normalizeProfileScan(raw);
  expect(scan).not.toBeNull();
  useKeeperStore.setState({ profileScan: scan, profileScanning: false, profileScanFailed: false });
}

function renderPage() {
  return render(
    <TooltipProvider>
      <ProfilesPage />
    </TooltipProvider>
  );
}

function rowOf(label: string): HTMLElement {
  const cell = screen.getByText(label);
  const row = cell.closest("tr");
  if (!row) throw new Error(`找不到「${label}」所在行`);
  return row as HTMLElement;
}

beforeEach(() => {
  vi.clearAllMocks();
  tauri.reset();
  __resetKeeperStoreForTests();
});

describe("Profile 页", () => {
  it("四类 Profile 都显示，并展示备份占用", () => {
    seedScan();
    renderPage();
    expect(screen.getByText("gpt@example.com")).toBeInTheDocument();
    expect(screen.getByText("我的 iCloud")).toBeInTheDocument();
    expect(screen.getByText("购物窗口")).toBeInTheDocument();
    expect(screen.getByText("doacc_gone")).toBeInTheDocument();
    expect(screen.getByText(/数据库备份 6 份/)).toBeInTheDocument();
  });

  it("清理单个 iCloud Profile 时带上类型", async () => {
    seedScan();
    const calls: unknown[] = [];
    tauri.onMethod("profiles.cleanCache", (params) => {
      calls.push(params);
      return makeOperation({
        kind: "profile-cache-clean",
        state: "succeeded",
        result: { profilesCleaned: 1, freedBytes: 400, skipped: [] },
      });
    });
    renderPage();
    const user = userEvent.setup();
    await user.click(within(rowOf("我的 iCloud")).getByRole("button", { name: "清理缓存" }));
    await user.click(screen.getByRole("button", { name: "确认" }));
    await vi.waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toMatchObject({ name: "icloud_a", kind: "icloud" });
  });

  it("使用中的 Profile 不能清理，有归属的 Profile 不能在这里删除", () => {
    seedScan();
    renderPage();
    const busyRow = rowOf("购物窗口");
    expect(within(busyRow).getByRole("button", { name: /使用中/ })).toBeDisabled();
    expect(within(busyRow).queryByRole("button", { name: "彻底删除" })).not.toBeInTheDocument();
    expect(within(rowOf("我的 iCloud")).queryByRole("button", { name: "彻底删除" })).not.toBeInTheDocument();
  });

  it("删除 DO 孤儿走带类型的删除命令，不走 ChatGPT 的", async () => {
    seedScan();
    const owned: unknown[] = [];
    tauri.onMethod("profiles.purgeOwnedOrphan", (params) => {
      owned.push(params);
      return makeOperation({ kind: "profile-orphan-purge", state: "succeeded", result: { deleted: true } });
    });
    tauri.onMethod("profiles.purgeOrphan", () => {
      throw new Error("不应调用 ChatGPT 孤儿删除");
    });
    renderPage();
    const user = userEvent.setup();
    await user.click(within(rowOf("doacc_gone")).getByRole("button", { name: "彻底删除" }));
    await user.click(screen.getByRole("button", { name: "确认" }));
    await vi.waitFor(() => expect(owned).toHaveLength(1));
    expect(owned[0]).toMatchObject({ kind: "do", name: "doacc_gone" });
  });

  it("按类型筛选后，清理全部只作用于该类型", async () => {
    seedScan();
    const calls: unknown[] = [];
    tauri.onMethod("profiles.cleanCache", (params) => {
      calls.push(params);
      return makeOperation({
        kind: "profile-cache-clean",
        state: "succeeded",
        result: { profilesCleaned: 1, freedBytes: 400, skipped: [], kind: "icloud" },
      });
    });
    renderPage();
    const user = userEvent.setup();
    await user.click(screen.getByRole("tab", { name: "iCloud" }));
    expect(screen.queryByText("gpt@example.com")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "清理iCloud缓存" }));
    await user.click(screen.getByRole("button", { name: "确认" }));
    await vi.waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toMatchObject({ scope: "all", kind: "icloud" });
  });

  it("旧版核心的扫描结果（没有 kind、kinds、backups）仍能显示并清理", async () => {
    const legacy = { ...makeProfileInfo({ name: "acc_old", accountLabels: ["old@example.com"] }) };
    delete (legacy as Record<string, unknown>).kind;
    const scan = normalizeProfileScan(
      makeProfileScan({ profiles: [legacy], orphans: [], totals: { profiles: 1, linked: 1, cacheBytes: 512 } })
    );
    expect(scan?.profiles[0]?.kind).toBe("chatgpt");
    useKeeperStore.setState({ profileScan: scan, profileScanning: false, profileScanFailed: false });
    renderPage();
    expect(screen.getByText("old@example.com")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "清理全部缓存" })).toBeEnabled();
  });

  it("再次进入页面时在后台重扫，避免对其它页面已删除的条目操作", async () => {
    seedScan();
    let scans = 0;
    tauri.onMethod("profiles.scan", () => {
      scans++;
      return makeOperation({ id: "op-rescan", kind: "profile-scan", state: "queued" });
    });
    renderPage();
    await vi.waitFor(() => expect(scans).toBe(1));
    // 旧快照仍然显示，不会先清空
    expect(screen.getByText("我的 iCloud")).toBeInTheDocument();
  });

  it("有整类没能清理时报部分失败，不报完成", async () => {
    seedScan();
    tauri.onMethod("profiles.cleanCache", () =>
      makeOperation({
        kind: "profile-cache-clean",
        state: "succeeded",
        result: {
          profilesCleaned: 2,
          freedBytes: 800,
          skipped: [{ kind: "chatgpt", name: "profiles", wholeKind: true, reason: "根目录不可用" }],
        },
      })
    );
    const { notify } = await import("@/lib/notify");
    const warning = vi.spyOn(notify, "warning");
    const success = vi.spyOn(notify, "success");
    renderPage();
    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "清理全部缓存" }));
    await user.click(screen.getByRole("button", { name: "确认" }));
    await vi.waitFor(() => expect(warning).toHaveBeenCalled());
    expect(warning.mock.calls[0]?.[0]).toBe("部分类型未能清理");
    expect(success).not.toHaveBeenCalled();
  });
});

