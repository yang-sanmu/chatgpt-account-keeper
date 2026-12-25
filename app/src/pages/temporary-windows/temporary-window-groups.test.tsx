import { Profiler, useRef } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { tauri, makeBootstrap, makeOperation } from "@/test/harness";
import {
  __resetKeeperStoreForTests,
  reconcileById,
  TEMP_WINDOW_GROUP_ALL,
  TEMP_WINDOW_GROUP_UNGROUPED,
  useKeeperStore,
} from "@/store/keeperStore";
import type { TemporaryWindowGroup, TemporaryWindowResult } from "@/ipc/types";
import { TemporaryWindowsPage } from "./temporary-windows-page";
import { VirtualizedWindowGrid, computeVirtualGridWindow } from "./virtualized-window-grid";

const baseNode = {
  id: "custom_jp",
  name: "日本直连",
  type: "http",
  server: "localhost",
  port: 3000,
  enabled: true,
  missing: false,
  latencyMs: 85,
  latencyOk: true,
  latencyMessage: null,
  latencyTestedAt: "2026-12-10T00:00:00Z",
  localPort: null,
};

function makeWindow(overrides: Partial<TemporaryWindowResult> = {}): TemporaryWindowResult {
  return {
    id: "tmp_a",
    name: "日本窗口",
    note: "购物测试",
    homepage: "https://example.com/",
    proxyId: "custom_jp",
    createdAt: "2026-10-19T00:00:00Z",
    updatedAt: "2026-10-19T00:00:00Z",
    timezone: "Asia/Tokyo",
    locale: "ja-JP",
    exitIp: "203.0.113.1",
    detectedAt: "2026-10-19T00:00:00Z",
    proxyName: "日本直连",
    proxyUnavailable: false,
    state: "closed",
    openedAt: null,
    ...overrides,
  };
}

function makeGroup(overrides: Partial<TemporaryWindowGroup> = {}): TemporaryWindowGroup {
  return {
    id: "twg_work",
    name: "工作",
    sortOrder: 0,
    createdAt: "2026-12-10T00:00:00Z",
    updatedAt: "2026-12-10T00:00:00Z",
    ...overrides,
  };
}

// 这组用例每条要渲染上百张卡片，单独跑约 4 秒；全量并行时机器忙，会贴着默认 15 秒超时失败。
describe("Temporary window groups & performance", { timeout: 30_000 }, () => {
  beforeEach(async () => {
    tauri.reset();
    __resetKeeperStoreForTests();
    await useKeeperStore.getState().bootstrapApp();
    tauri.emitBootstrap(makeBootstrap({ temporaryWindows: [], temporaryWindowGroups: [] }));
    useKeeperStore.setState((state) => ({
      proxies: { ...state.proxies, nodes: [baseNode] },
    }));
    tauri.onMethod("temporaryWindows.list", () => useKeeperStore.getState().temporaryWindows);
    tauri.onMethod("temporaryWindows.listGroups", () => useKeeperStore.getState().temporaryWindowGroups);
  });

  it("defaults to 未分组 tab, isolates cards per tab, supports group CRUD and delete fallback", async () => {
    const user = userEvent.setup();
    const gWork = makeGroup({ id: "twg_work", name: "工作", sortOrder: 0 });
    const gShop = makeGroup({ id: "twg_shop", name: "电商", sortOrder: 1 });
    const wUngrouped = makeWindow({ id: "tmp_u1", name: "默认窗口", groupId: null });
    const wWork = makeWindow({ id: "tmp_w1", name: "办公主力", groupId: gWork.id });
    const wShop = makeWindow({ id: "tmp_s1", name: "亚马逊店铺", groupId: gShop.id });

    useKeeperStore.setState({
      temporaryWindowGroups: [gWork, gShop],
      temporaryWindows: [wUngrouped, wWork, wShop],
    });

    tauri.onMethod("temporaryWindows.createGroup", (params) =>
      makeGroup({ id: "twg_new", name: String(params.name), sortOrder: 2 })
    );
    tauri.onMethod("temporaryWindows.renameGroup", (params) => ({
      ...gWork,
      id: String(params.id),
      name: String(params.name),
    }));
    tauri.onMethod("temporaryWindows.removeGroup", (params) =>
      useKeeperStore.getState().temporaryWindowGroups.filter((g) => g.id !== params.id)
    );

    render(<TemporaryWindowsPage />);

    // 默认处于「未分组」标签页，只挂载未分组窗口，不挂载其他分组卡片
    const tablist = screen.getByRole("tablist", { name: "临时窗口分组" });
    expect(within(tablist).getByRole("tab", { name: /未分组/ })).toHaveAttribute("aria-selected", "true");
    expect(screen.getByRole("article", { name: "临时窗口 默认窗口" })).toBeInTheDocument();
    expect(screen.queryByRole("article", { name: "临时窗口 办公主力" })).not.toBeInTheDocument();
    expect(screen.queryByRole("article", { name: "临时窗口 亚马逊店铺" })).not.toBeInTheDocument();

    // 切换到「工作」标签页
    await user.click(within(tablist).getByRole("tab", { name: /工作/ }));
    expect(screen.getByRole("article", { name: "临时窗口 办公主力" })).toBeInTheDocument();
    expect(screen.queryByRole("article", { name: "临时窗口 默认窗口" })).not.toBeInTheDocument();

    // 切换到「全部分组」视图可同时看到全部窗口及所属分组标签
    await user.click(within(tablist).getByRole("tab", { name: /全部分组/ }));
    expect(screen.getByRole("article", { name: "临时窗口 默认窗口" })).toBeInTheDocument();
    expect(screen.getByRole("article", { name: "临时窗口 办公主力" })).toBeInTheDocument();
    expect(screen.getByRole("article", { name: "临时窗口 亚马逊店铺" })).toBeInTheDocument();

    // 新建分组校验保留名与重名，随后成功创建并自动切换
    await user.click(screen.getByRole("button", { name: "新建分组" }));
    const nameInput = screen.getByLabelText("分组名称");
    await user.type(nameInput, "未分组");
    expect(screen.getByRole("alert")).toHaveTextContent("内置保留名称");
    expect(screen.getByRole("button", { name: "创建分组" })).toBeDisabled();

    await user.clear(nameInput);
    await user.type(nameInput, "工作");
    expect(screen.getByRole("alert")).toHaveTextContent("已存在同名分组");

    await user.clear(nameInput);
    await user.type(nameInput, "测试环境");
    await user.click(screen.getByRole("button", { name: "创建分组" }));
    await waitFor(() =>
      expect(within(tablist).getByRole("tab", { name: /测试环境/ })).toHaveAttribute(
        "aria-selected",
        "true"
      )
    );

    // 重命名「工作」分组
    await user.click(screen.getByRole("button", { name: "管理分组 工作" }));
    await user.click(screen.getByRole("menuitem", { name: "重命名分组" }));
    const renameInput = screen.getByLabelText("分组名称");
    await user.clear(renameInput);
    await user.type(renameInput, "办公主力组");
    await user.click(screen.getByRole("button", { name: "保存名称" }));
    await waitFor(() =>
      expect(within(tablist).getByRole("tab", { name: /办公主力组/ })).toBeInTheDocument()
    );

    // 删除「办公主力组」：弹出影响说明，确认后该组窗口自动移回「未分组」
    await user.click(within(tablist).getByRole("tab", { name: /办公主力组/ }));
    await user.click(screen.getByRole("button", { name: "管理分组 办公主力组" }));
    await user.click(screen.getByRole("menuitem", { name: "删除分组" }));
    expect(screen.getByRole("alertdialog")).toHaveTextContent("1 个临时窗口");
    expect(screen.getByRole("alertdialog")).toHaveTextContent("移回「未分组」");
    await user.click(screen.getByRole("button", { name: "确认删除分组" }));

    await waitFor(() =>
      expect(within(tablist).getByRole("tab", { name: /未分组/ })).toHaveAttribute(
        "aria-selected",
        "true"
      )
    );
    expect(screen.getByRole("article", { name: "临时窗口 办公主力" })).toBeInTheDocument();
    expect(screen.getByRole("article", { name: "临时窗口 默认窗口" })).toBeInTheDocument();
  });

  it("pre-selects active custom group on create, supports quick-move on card, live edit group switch, batch move, and cross-group search jump", async () => {
    const user = userEvent.setup();
    const gWork = makeGroup({ id: "twg_work", name: "工作", sortOrder: 0 });
    const gShop = makeGroup({ id: "twg_shop", name: "电商", sortOrder: 1 });
    const w1 = makeWindow({ id: "tmp_1", name: "未分组一号", groupId: null, state: "open" });
    const w2 = makeWindow({ id: "tmp_2", name: "未分组二号", groupId: null });
    const wShop = makeWindow({
      id: "tmp_3",
      name: "跨境店铺",
      groupId: gShop.id,
      linkedAccounts: [{ site: "Amazon", accounts: ["seller@shop.test"] }],
    });

    useKeeperStore.setState({
      temporaryWindowGroups: [gWork, gShop],
      temporaryWindows: [w1, w2, wShop],
    });

    const savePayloads: Record<string, unknown>[] = [];
    const movePayloads: Record<string, unknown>[] = [];
    tauri.onMethod("temporaryWindows.save", (params) => {
      savePayloads.push(params);
      return makeWindow({
        ...w1,
        ...params,
        id: String(params.id ?? "tmp_created_in_work"),
        groupId: (params.groupId as string | null | undefined) ?? null,
      });
    });
    tauri.onMethod("temporaryWindows.moveToGroup", (params) => {
      movePayloads.push(params);
      const ids = new Set(params.ids as string[]);
      const targetGroupId = (params.groupId as string | null) ?? null;
      return useKeeperStore
        .getState()
        .temporaryWindows.map((win) =>
          ids.has(win.id) ? { ...win, groupId: targetGroupId } : win
        );
    });

    render(<TemporaryWindowsPage />);

    // 1. 在「未分组」搜索位于「电商」的账号，弹出跨分组命中提示并一键跳转
    await user.type(screen.getByRole("textbox", { name: "搜索临时窗口" }), "seller@shop.test");
    expect(screen.getByText(/其他分组中还有匹配窗口/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /电商.*\(1\)/ }));
    expect(screen.getByRole("article", { name: "临时窗口 跨境店铺" })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "清空搜索" }));

    // 2. 在自定义分组「工作」中点「新增窗口」自动预选该分组
    await user.click(screen.getByRole("tab", { name: /工作/ }));
    await user.click(screen.getByRole("button", { name: "新增窗口" }));
    expect(screen.getByRole("combobox", { name: "选择所属分组" })).toHaveTextContent("工作");
    await user.type(screen.getByLabelText("名称"), "工作新窗口");
    await user.click(screen.getByRole("combobox", { name: "选择出口节点" }));
    await user.click(screen.getByRole("option", { name: /日本直连/ }));
    await user.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(savePayloads).toHaveLength(1));
    expect(savePayloads[0]?.groupId).toBe(gWork.id);

    // 3. 切回「未分组」：运行中的窗口也允许通过卡片「移动分组」快捷移动
    await user.click(screen.getByRole("tab", { name: /未分组/ }));
    const openCard = within(screen.getByRole("article", { name: "临时窗口 未分组一号" }));
    const moveBtn = openCard.getByRole("button", { name: "移动分组" });
    expect(moveBtn).toBeEnabled();
    await user.click(moveBtn);
    await user.click(screen.getByRole("menuitem", { name: "工作" }));
    await waitFor(() =>
      expect(movePayloads[0]).toEqual({ ids: ["tmp_1"], groupId: gWork.id })
    );

    // 4. 批量分组模式：勾选剩余窗口一键移动到「电商」
    await user.click(screen.getByRole("button", { name: "批量分组" }));
    await user.click(screen.getByRole("checkbox", { name: "选择窗口 未分组二号" }));
    await user.click(screen.getByRole("combobox", { name: "选择批量移动目标分组" }));
    await user.click(screen.getByRole("option", { name: "电商" }));
    await user.click(screen.getByRole("button", { name: "确认移动" }));
    await waitFor(() =>
      expect(movePayloads[1]).toEqual({ ids: ["tmp_2"], groupId: gShop.id })
    );
  });

  it("preserves object identity on structural reconciliation and isolates inactive tabs and unrelated operations for performance", async () => {
    const g1 = makeGroup({ id: "twg_1", name: "分组一", sortOrder: 0 });
    const g2 = makeGroup({ id: "twg_2", name: "分组二", sortOrder: 1 });
    const manyWindows: TemporaryWindowResult[] = [];
    for (let i = 0; i < 120; i += 1) {
      manyWindows.push(
        makeWindow({
          id: `tmp_${i}`,
          name: `窗口 ${i}`,
          groupId: i < 20 ? null : i < 70 ? g1.id : g2.id,
          ...(i % 2 === 0
            ? { linkedAccounts: [{ site: "ChatGPT", accounts: [`u${i}@test.com`] }] }
            : {}),
        })
      );
    }

    const cloneWindow = (win: TemporaryWindowResult): TemporaryWindowResult => ({
      ...win,
      ...(win.linkedAccounts
        ? {
            linkedAccounts: win.linkedAccounts.map((entry) => ({
              site: entry.site,
              accounts: [...entry.accounts] as [string, ...string[]],
            })),
          }
        : {}),
    });

    // 1. 验证默认递归比较结构共享：仅 1 个窗口状态变动时，其余 119 个窗口（含嵌套数组）保持完全相同的对象引用
    const updatedIncoming = manyWindows.map((win) =>
      win.id === "tmp_5" ? { ...cloneWindow(win), state: "open" as const } : cloneWindow(win)
    );
    const reconciled = reconcileById(manyWindows, updatedIncoming);
    expect(reconciled).not.toBe(manyWindows);
    expect(reconciled[5]).not.toBe(manyWindows[5]);
    expect(reconciled[0]).toBe(manyWindows[0]);
    expect(reconciled[119]).toBe(manyWindows[119]);

    // 完全一致的重复快照直接返回旧数组引用（零通知）
    const identicalCopy = manyWindows.map(cloneWindow);
    const unchanged = reconcileById(manyWindows, identicalCopy);
    expect(unchanged).toBe(manyWindows);

    // 2. 验证标签页按需挂载与不相关任务零重渲染：总共 120 个窗口，在「未分组」下仅挂载 20 张卡片
    const onPageRender = vi.fn();
    useKeeperStore.setState({
      temporaryWindowGroups: [g1, g2],
      temporaryWindows: manyWindows,
      temporaryWindowActiveGroup: TEMP_WINDOW_GROUP_UNGROUPED,
    });
    render(
      <Profiler id="temp-windows-page" onRender={onPageRender}>
        <TemporaryWindowsPage />
      </Profiler>
    );
    await waitFor(() => expect(screen.getAllByRole("article")).toHaveLength(20));

    // 3. 验证虚拟化窗口计算：500 张卡片在 1100x700 视口中只挂载可视区 + overscan 切片
    const slice = computeVirtualGridWindow({
      totalItems: 500,
      containerWidth: 1100,
      viewportHeight: 700,
      scrollTop: 0,
      gridOffsetTop: 0,
      rowHeight: 256,
    });
    expect(slice.columns).toBe(3);
    expect(slice.endIndex - slice.startIndex).toBeLessThanOrEqual(24);
    expect(slice.paddingTop).toBe(0);
    expect(slice.paddingBottom).toBeGreaterThan(30000);

    const midSlice = computeVirtualGridWindow({
      totalItems: 500,
      containerWidth: 1100,
      viewportHeight: 700,
      scrollTop: 20000,
      gridOffsetTop: 0,
      rowHeight: 256,
    });
    expect(midSlice.startIndex).toBeGreaterThan(150);
    expect(midSlice.endIndex - midSlice.startIndex).toBeLessThanOrEqual(33);
    expect(midSlice.paddingTop).toBeGreaterThan(15000);

    // 滚动到深处后列表因筛选骤减时，钳制滚动位置避免 startRow > endRow 导致空白页
    const shrunkSlice = computeVirtualGridWindow({
      totalItems: 50,
      containerWidth: 1100,
      viewportHeight: 700,
      scrollTop: 20000,
      gridOffsetTop: 0,
      rowHeight: 256,
    });
    expect(shrunkSlice.startIndex).toBeLessThan(shrunkSlice.endIndex);
    expect(shrunkSlice.endIndex).toBe(50);
    expect(shrunkSlice.paddingTop).toBeLessThan(6000);
    expect(shrunkSlice.paddingBottom).toBe(0);

    // 4. 不相关操作事件（账号巡检）与完全一致的重复快照均不唤醒页面重渲染
    const rendersBefore = onPageRender.mock.calls.length;
    await act(async () => {
      tauri.emitAgentEvent(
        "operation.changed",
        makeOperation({ id: "op_unrelated", kind: "account-refreshStatus", resourceId: "acc_1", state: "running" })
      );
      tauri.emitAgentEvent("temporaryWindows.changed", manyWindows.map((win) => ({ ...win })));
    });
    expect(onPageRender.mock.calls.length).toBe(rendersBefore);
    expect(screen.getAllByRole("article")).toHaveLength(20);
    expect(useKeeperStore.getState().temporaryWindowActiveGroup).toBe(TEMP_WINDOW_GROUP_UNGROUPED);
    expect(TEMP_WINDOW_GROUP_ALL).toBe("__all__");
  });

  it("never mounts all cards on initial render or small-to-large switch when viewport is measurable", () => {
    const bigItems = Array.from({ length: 500 }, (_, i) => ({ id: `w_${i}` }));
    const smallItems = bigItems.slice(0, 10);
    const renderItemSpy = vi.fn((item: { id: string }) => (
      <div key={item.id} data-testid="vcard">
        {item.id}
      </div>
    ));

    const origWidth = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientWidth");
    const origHeight = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
    Object.defineProperty(HTMLElement.prototype, "clientWidth", { configurable: true, get: () => 1100 });
    Object.defineProperty(HTMLElement.prototype, "clientHeight", { configurable: true, get: () => 700 });

    try {
      function Harness({ items }: { items: readonly { id: string }[] }) {
        const ref = useRef<HTMLDivElement | null>(null);
        return (
          <div ref={ref}>
            <VirtualizedWindowGrid items={items} scrollContainerRef={ref} renderItem={renderItemSpy} />
          </div>
        );
      }

      // 1. 直接打开 500 项大分组：首帧不得挂载 500 张卡片，稳定后仅挂载可见切片（<= 24 张）
      const view = render(<Harness items={bigItems} />);
      expect(renderItemSpy.mock.calls.length).toBeLessThanOrEqual(48);
      expect(view.getAllByTestId("vcard").length).toBeLessThanOrEqual(24);
      expect(view.getAllByTestId("vcard").length).toBeGreaterThan(0);

      // 2. 切到 10 项小分组后再切回 500 项大分组：同样不得出现 500 张全量挂载
      renderItemSpy.mockClear();
      view.rerender(<Harness items={smallItems} />);
      expect(view.getAllByTestId("vcard")).toHaveLength(10);

      renderItemSpy.mockClear();
      view.rerender(<Harness items={bigItems} />);
      expect(renderItemSpy.mock.calls.length).toBeLessThanOrEqual(48);
      expect(view.getAllByTestId("vcard").length).toBeLessThanOrEqual(24);
    } finally {
      if (origWidth) Object.defineProperty(HTMLElement.prototype, "clientWidth", origWidth);
      else delete (HTMLElement.prototype as { clientWidth?: number }).clientWidth;
      if (origHeight) Object.defineProperty(HTMLElement.prototype, "clientHeight", origHeight);
      else delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
    }
  });
});
