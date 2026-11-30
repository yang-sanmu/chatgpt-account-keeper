import { beforeEach, expect, it } from "vitest";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { tauri, makeBootstrap, makeOperation } from "@/test/harness";
import { __resetKeeperStoreForTests, useKeeperStore } from "@/store/keeperStore";
import { TemporaryWindowsPage } from "./temporary-windows-page";
import type { TemporaryWindowResult } from "@/ipc/generated";

const windowRecord: TemporaryWindowResult = { id: "tmp_a", name: "日本窗口", note: "购物测试", homepage: "https://example.com/",
  proxyId: "custom_jp", createdAt: "2026-10-19T00:00:00Z", updatedAt: "2026-10-19T00:00:00Z", timezone: "Asia/Tokyo",
  locale: "ja-JP", exitIp: "203.0.113.1", detectedAt: "2026-10-19T00:00:00Z", proxyName: "日本直连",
  proxyUnavailable: false, state: "closed", openedAt: null };
const node = { id: "custom_jp", name: "日本直连", type: "http", server: "localhost", port: 3000, enabled: true, missing: false,
  latencyMs: null, latencyOk: null, latencyMessage: null, latencyTestedAt: null, localPort: null };

beforeEach(async () => {
  tauri.reset(); __resetKeeperStoreForTests();
  await useKeeperStore.getState().bootstrapApp();
  tauri.emitBootstrap(makeBootstrap({ temporaryWindows: [windowRecord] }));
  useKeeperStore.setState(state => ({ proxies: { ...state.proxies, nodes: [node, { ...node, id: "disabled", name: "停用节点", enabled: false }] } }));
  tauri.onMethod("temporaryWindows.list", () => useKeeperStore.getState().temporaryWindows);
});

it("creates a named window with a node selected directly, then starts automatic detection", async () => {
  const user = userEvent.setup(); let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("temporaryWindows.save", params => { submitted = params; return { ...windowRecord, ...params, id: "tmp_new", timezone: null }; });
  tauri.onMethod("temporaryWindows.detectRegion", () => makeOperation({ state: "succeeded" }));
  render(<TemporaryWindowsPage />);
  await user.click(screen.getByRole("button", { name: "新增窗口" }));
  await user.click(screen.getByLabelText("名称")); await user.paste("临时购物");
  await user.click(screen.getByLabelText("备注")); await user.paste("独立登录态");
  await user.clear(screen.getByLabelText("默认主页"));
  await user.paste("https://example.org/");
  await user.click(screen.getByRole("combobox", { name: "选择出口节点" }));
  expect(screen.queryByRole("option", { name: /停用节点/ })).not.toBeInTheDocument();
  await user.click(screen.getByRole("option", { name: /日本直连/ }));
  await user.click(screen.getByRole("button", { name: "保存" }));
  await waitFor(() => expect(submitted).toEqual({
    name: "临时购物",
    note: "独立登录态",
    homepage: "https://example.org/",
    proxyId: "custom_jp",
    timezoneMode: "auto",
    localeMode: "auto",
  }));
  await waitFor(() => expect(tauri.methodSequence()).toContain("temporaryWindows.detectRegion"));
  expect(tauri.calls.find(call => call.args?.method === "temporaryWindows.save")?.args?.commandId).toBeDefined();
});

it("creates a fixed timezone/locale window without running exit detection and disables probe action", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("temporaryWindows.save", params => {
    submitted = params;
    return {
      ...windowRecord,
      ...params,
      id: "tmp_fixed",
      exitIp: null,
      detectedAt: null,
    };
  });
  render(<TemporaryWindowsPage />);
  await user.click(screen.getByRole("button", { name: "新增窗口" }));
  await user.click(screen.getByLabelText("名称"));
  await user.paste("固定美西窗口");
  await user.click(screen.getByRole("combobox", { name: "选择出口节点" }));
  await user.click(screen.getByRole("option", { name: /日本直连/ }));
  await user.click(screen.getByRole("button", { name: "固定配置" }));
  expect(screen.getByRole("button", { name: "保存" })).toBeDisabled();
  await user.click(screen.getByRole("button", { name: "美西 · en-US" }));
  expect(screen.getByLabelText("时区 (IANA)")).toHaveValue("America/Los_Angeles");
  expect(screen.getByLabelText("语言 (BCP 47)")).toHaveValue("en-US");
  await user.click(screen.getByRole("button", { name: "保存" }));
  await waitFor(() => expect(submitted).toEqual({
    name: "固定美西窗口",
    note: "",
    homepage: "https://chatgpt.com/",
    proxyId: "custom_jp",
    timezoneMode: "fixed",
    localeMode: "fixed",
    timezone: "America/Los_Angeles",
    locale: "en-US",
  }));
  expect(tauri.methodSequence()).not.toContain("temporaryWindows.detectRegion");
  const card = within(screen.getByRole("article", { name: "临时窗口 固定美西窗口" }));
  expect(card.getByText("固定")).toBeInTheDocument();
  expect(card.getByText("America/Los_Angeles")).toBeInTheDocument();
  expect(card.getByText("en-US")).toBeInTheDocument();
  expect(card.getByText("固定时区与语言，打开时不探测")).toBeInTheDocument();
  expect(card.getByRole("button", { name: "探测时区" })).toBeDisabled();
});

it("supports mixed auto/fixed configuration and validates invalid timezone or locale inputs", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("temporaryWindows.save", params => {
    submitted = params;
    return {
      ...windowRecord,
      ...params,
      id: "tmp_mixed",
      timezone: null,
      exitIp: null,
      detectedAt: null,
    };
  });
  tauri.onMethod("temporaryWindows.detectRegion", () => makeOperation({ state: "succeeded" }));
  render(<TemporaryWindowsPage />);
  await user.click(screen.getByRole("button", { name: "新增窗口" }));
  await user.click(screen.getByLabelText("名称"));
  await user.paste("混合窗口");
  await user.click(screen.getByRole("combobox", { name: "选择出口节点" }));
  await user.click(screen.getByRole("option", { name: /日本直连/ }));
  await user.click(screen.getByRole("button", { name: "固定配置" }));
  await user.click(screen.getByLabelText("时区 (IANA)"));
  await user.paste("Invalid/Zone");
  expect(screen.getByText(/请输入有效的 IANA 时区/)).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "保存" })).toBeDisabled();

  await user.click(screen.getByRole("checkbox", { name: "时区自动推测" }));
  expect(screen.getByLabelText("时区 (IANA)")).toBeDisabled();
  await user.click(screen.getByLabelText("语言 (BCP 47)"));
  await user.paste("zh_CN");
  expect(screen.getByText(/请输入有效的语言标签/)).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "保存" })).toBeDisabled();

  await user.clear(screen.getByLabelText("语言 (BCP 47)"));
  await user.paste("en-US");
  await user.click(screen.getByRole("button", { name: "保存" }));
  await waitFor(() => expect(submitted).toEqual({
    name: "混合窗口",
    note: "",
    homepage: "https://chatgpt.com/",
    proxyId: "custom_jp",
    timezoneMode: "auto",
    localeMode: "fixed",
    locale: "en-US",
  }));
  await waitFor(() => expect(tauri.methodSequence()).toContain("temporaryWindows.detectRegion"));
  const card = within(screen.getByRole("article", { name: "临时窗口 混合窗口" }));
  expect(card.getByText("时区自动 · 语言固定")).toBeInTheDocument();
  expect(card.getByRole("button", { name: "探测时区" })).toBeEnabled();
});

it("switches an existing window between auto and fixed modes during editing", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("temporaryWindows.save", params => {
    submitted = params;
    return {
      ...windowRecord,
      ...params,
      timezone: params.timezoneMode === "auto" ? null : String(params.timezone),
      locale: params.localeMode === "auto" ? null : String(params.locale),
      exitIp: null,
      detectedAt: null,
    };
  });
  tauri.onMethod("temporaryWindows.detectRegion", () => makeOperation({ state: "succeeded" }));
  render(<TemporaryWindowsPage />);

  await user.click(screen.getByRole("button", { name: "编辑" }));
  await user.click(screen.getByRole("button", { name: "固定配置" }));
  expect(screen.getByLabelText("时区 (IANA)")).toHaveValue("Asia/Tokyo");
  expect(screen.getByLabelText("语言 (BCP 47)")).toHaveValue("ja-JP");
  await user.click(screen.getByRole("button", { name: "保存" }));
  await waitFor(() => expect(submitted?.timezoneMode).toBe("fixed"));
  expect(tauri.methodSequence()).not.toContain("temporaryWindows.detectRegion");

  await user.click(screen.getByRole("button", { name: "编辑" }));
  await user.click(screen.getByRole("button", { name: "自动推测" }));
  await user.click(screen.getByRole("button", { name: "保存" }));
  await waitFor(() => expect(submitted?.timezoneMode).toBe("auto"));
  await waitFor(() => expect(tauri.methodSequence()).toContain("temporaryWindows.detectRegion"));
});

it("cleans only the selected window after explicit confirmation, keeping its configuration visible", async () => {
  const user = userEvent.setup();
  tauri.onMethod("temporaryWindows.clearData", () => makeOperation({ state: "succeeded" }));
  render(<TemporaryWindowsPage />);
  await user.click(screen.getByRole("button", { name: "清理浏览数据" }));
  expect(tauri.methodSequence()).not.toContain("temporaryWindows.clearData");
  expect(screen.getByRole("alertdialog")).toHaveTextContent("名称、备注、默认主页和出口节点配置将保留");
  await user.click(screen.getByRole("button", { name: "确认清理" }));
  await waitFor(() => expect(tauri.calls.find(call => call.args?.method === "temporaryWindows.clearData")?.args?.params).toEqual({ id: "tmp_a" }));
  expect(screen.getByRole("heading", { name: "日本窗口" })).toBeInTheDocument();
  expect(tauri.methodSequence()).not.toContain("temporaryWindows.remove");
});

it("keeps a cleanup confirmation open when another window finishes probing", async () => {
  const user = userEvent.setup();
  const second = { ...windowRecord, id: "tmp_b", name: "第二窗口" };
  useKeeperStore.setState({ temporaryWindows: [windowRecord, second] });
  const probing = makeOperation({ id: "probe-b", kind: "temporary-window-detectRegion", resourceId: second.id, state: "running" });
  tauri.onMethod("temporaryWindows.detectRegion", () => probing);
  render(<TemporaryWindowsPage />);
  await user.click(within(screen.getByRole("article", { name: "临时窗口 第二窗口" })).getByRole("button", { name: "探测时区" }));
  await user.click(within(screen.getByRole("article", { name: "临时窗口 日本窗口" })).getByRole("button", { name: "清理浏览数据" }));
  await act(async () => tauri.emitAgentEvent("operation.changed", { ...probing, state: "succeeded" }));
  expect(screen.getByRole("alertdialog")).toHaveTextContent("日本窗口");
  expect(screen.getByRole("button", { name: "确认清理" })).toBeEnabled();
  expect(tauri.methodSequence()).not.toContain("temporaryWindows.clearData");
});

it("live state changes allow metadata-only editing while open, and block destructive actions until Chrome is closed", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("temporaryWindows.save", (params) => {
    submitted = params;
    return { ...windowRecord, ...params, state: "open" };
  });
  render(<TemporaryWindowsPage />);
  await waitFor(() => expect(screen.getByRole("button", { name: "打开" })).toBeEnabled());
  act(() => tauri.emitAgentEvent("temporaryWindows.changed", [{ ...windowRecord, state: "open" }]));
  expect(screen.getByRole("button", { name: "清理浏览数据" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "删除" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "关闭" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "编辑" })).toBeEnabled();

  await user.click(screen.getByRole("button", { name: "编辑" }));
  expect(screen.getByRole("status")).toHaveTextContent("窗口正在运行");
  expect(screen.getByRole("combobox", { name: "选择出口节点" })).toBeDisabled();
  expect(screen.getByLabelText("默认主页")).toBeDisabled();
  await user.click(screen.getByRole("button", { name: "+ Google" }));
  await user.type(screen.getByLabelText("Google 添加账号"), "live@gmail.com{Enter}");
  await user.click(screen.getByRole("button", { name: "保存" }));
  await waitFor(() =>
    expect(submitted?.linkedAccounts).toEqual([{ site: "Google", accounts: ["live@gmail.com"] }])
  );
  expect(tauri.methodSequence()).not.toContain("temporaryWindows.detectRegion");

  act(() => tauri.emitAgentEvent("temporaryWindows.changed", [{ ...windowRecord, state: "close_failed" }]));
  expect(screen.getByRole("button", { name: "编辑" })).toBeDisabled();

  act(() => tauri.emitAgentEvent("temporaryWindows.changed", [windowRecord]));
  expect(screen.getByRole("button", { name: "清理浏览数据" })).toBeEnabled();
});

it("configures multi-site multi-account linked accounts and filters by site, account across all sites, and search query", async () => {
  const user = userEvent.setup();
  const win1: TemporaryWindowResult = {
    ...windowRecord,
    id: "tmp_1",
    name: "窗口一",
    linkedAccounts: [
      { site: "Google", accounts: ["alice@gmail.com", "bob@gmail.com"] },
      { site: "GitHub", accounts: ["alice-dev"] },
    ],
  };
  const win2: TemporaryWindowResult = {
    ...windowRecord,
    id: "tmp_2",
    name: "窗口二",
    linkedAccounts: [
      { site: "Google", accounts: ["bob@gmail.com"] },
      { site: "Claude", accounts: ["claude-pro@example.com"] },
    ],
  };
  const win3: TemporaryWindowResult = {
    ...windowRecord,
    id: "tmp_3",
    name: "无关联窗口",
    linkedAccounts: [],
  };
  useKeeperStore.setState({ temporaryWindows: [win1, win2, win3] });
  render(<TemporaryWindowsPage />);

  // Filter across ALL websites via account filter while site filter is "全部网站"
  await user.click(screen.getByRole("combobox", { name: "按网站账号筛选" }));
  await user.click(screen.getByRole("option", { name: /claude-pro@example\.com · Claude/ }));
  expect(screen.getByRole("article", { name: "临时窗口 窗口二" })).toBeInTheDocument();
  expect(screen.queryByRole("article", { name: "临时窗口 窗口一" })).not.toBeInTheDocument();
  expect(screen.queryByRole("article", { name: "临时窗口 无关联窗口" })).not.toBeInTheDocument();

  // Clear filters and filter by site -> account two-level cascade
  await user.click(screen.getByRole("button", { name: "清除筛选" }));
  await user.click(screen.getByRole("combobox", { name: "按网站筛选" }));
  await user.click(screen.getByRole("option", { name: /Google \(2\)/ }));
  expect(screen.getByRole("article", { name: "临时窗口 窗口一" })).toBeInTheDocument();
  expect(screen.getByRole("article", { name: "临时窗口 窗口二" })).toBeInTheDocument();
  expect(screen.queryByRole("article", { name: "临时窗口 无关联窗口" })).not.toBeInTheDocument();

  await user.click(screen.getByRole("combobox", { name: "按网站账号筛选" }));
  await user.click(screen.getByRole("option", { name: /alice@gmail\.com \(1\)/ }));
  expect(screen.getByRole("article", { name: "临时窗口 窗口一" })).toBeInTheDocument();
  expect(screen.queryByRole("article", { name: "临时窗口 窗口二" })).not.toBeInTheDocument();

  // Filter unlinked windows
  await user.click(screen.getByRole("combobox", { name: "按网站筛选" }));
  await user.click(screen.getByRole("option", { name: /未关联账号/ }));
  expect(screen.getByRole("article", { name: "临时窗口 无关联窗口" })).toBeInTheDocument();
  expect(screen.queryByRole("article", { name: "临时窗口 窗口一" })).not.toBeInTheDocument();

  // Full-text search matches linked account identifier and highlights matched site badge
  await user.click(screen.getByRole("button", { name: "清除筛选" }));
  await user.type(screen.getByRole("textbox", { name: "搜索临时窗口" }), "GitHub");
  const matchedCard = within(screen.getByRole("article", { name: "临时窗口 窗口一" }));
  expect(matchedCard.getByText("GitHub")).toHaveClass("text-accent");
  expect(screen.queryByRole("article", { name: "临时窗口 窗口二" })).not.toBeInTheDocument();

  await user.clear(screen.getByRole("textbox", { name: "搜索临时窗口" }));
  await user.type(screen.getByRole("textbox", { name: "搜索临时窗口" }), "alice-dev");
  expect(screen.getByRole("article", { name: "临时窗口 窗口一" })).toBeInTheDocument();
  expect(screen.queryByRole("article", { name: "临时窗口 窗口二" })).not.toBeInTheDocument();
});

it("supports optional clearing of linked accounts without letting another window operation reset the checkbox", async () => {
  const user = userEvent.setup();
  const second = { ...windowRecord, id: "tmp_b", name: "第二窗口", linkedAccounts: [] };
  useKeeperStore.setState({
    temporaryWindows: [
      { ...windowRecord, linkedAccounts: [{ site: "Google", accounts: ["a@gmail.com"] }] },
      second,
    ],
  });
  let resolveDetect: (() => void) | undefined;
  const detectOp = makeOperation({ id: "op-detect-b", kind: "temporary-window-detectRegion", resourceId: second.id, state: "running" });
  tauri.onMethod("temporaryWindows.detectRegion", () => detectOp);
  tauri.onMethod("temporaryWindows.clearData", () => makeOperation({ state: "succeeded" }));
  render(<TemporaryWindowsPage />);

  await user.click(within(screen.getByRole("article", { name: "临时窗口 第二窗口" })).getByRole("button", { name: "探测时区" }));
  await user.click(within(screen.getByRole("article", { name: "临时窗口 日本窗口" })).getByRole("button", { name: "清理浏览数据" }));
  const checkbox = screen.getByRole("checkbox", { name: /同时清空关联账号记录/ });
  await user.click(checkbox);
  expect(checkbox).toBeChecked();

  // Another window completing its operation must NOT uncheck this window's clearLinkedAccounts checkbox.
  await act(async () => {
    tauri.emitAgentEvent("operation.changed", { ...detectOp, state: "succeeded" });
    resolveDetect?.();
  });
  expect(checkbox).toBeChecked();

  await user.click(screen.getByRole("button", { name: "确认清理" }));
  await waitFor(() =>
    expect(tauri.calls.find((call) => call.args?.method === "temporaryWindows.clearData")?.args?.params).toEqual({
      id: "tmp_a",
      clearLinkedAccounts: true,
    })
  );
});

it("imports Chrome profiles through the scan and batch configuration wizard with App-Bound and proxy-extension warnings", async () => {
  const user = userEvent.setup();
  let scanCount = 0;
  let importedParams: Record<string, unknown> | undefined;
  tauri.onMethod("temporaryWindows.scanChromeProfiles", () => {
    scanCount += 1;
    return makeOperation({
      kind: "temporary-window-scanChromeProfiles",
      state: "succeeded",
      result: {
        userDataDir: "C:\\Users\\Test\\AppData\\Local\\Google\\Chrome\\User Data",
        exists: true,
        hasLocalState: true,
        hasOsCrypt: true,
        hasDpapiKey: true,
        hasAppBoundEncryption: true,
        chromeRunning: scanCount === 1,
        lockReason: scanCount === 1 ? "检测到 Google Chrome 正在运行（lockfile 已锁定）" : null,
        availableBytes: 50 * 1024 ** 3,
        profiles: [
          {
            directory: "Default",
            displayName: "个人主号",
            email: "main@gmail.com",
            gaiaName: "Main",
            totalBytes: 200 * 1024 * 1024,
            withoutCacheBytes: 50 * 1024 * 1024,
            cacheBytes: 150 * 1024 * 1024,
            hasCookies: true,
            hasSync: true,
            syncState: "enabled",
            proxyExtensions: [{ id: "padekgcemlokbadohgkifijomclgjgif", name: "Proxy SwitchyOmega" }],
            alreadyImportedCount: 0,
          },
        ],
      },
    });
  });
  tauri.onMethod("temporaryWindows.importChromeProfiles", (params) => {
    importedParams = params;
    return makeOperation({
      kind: "temporary-window-importChromeProfiles",
      state: "succeeded",
      result: {
        userDataDir: "C:\\Users\\Test\\AppData\\Local\\Google\\Chrome\\User Data",
        hasAppBoundEncryption: true,
        total: 1,
        succeededCount: 1,
        failedCount: 0,
        imported: [
          {
            directory: "Default",
            windowId: "tmp_imported",
            name: "个人主号",
            proxyExtensions: [{ id: "padekgcemlokbadohgkifijomclgjgif", name: "Proxy SwitchyOmega" }],
            hasSync: true,
            syncState: "enabled",
          },
        ],
        failed: [],
      },
    });
  });

  render(<TemporaryWindowsPage />);
  await user.click(screen.getByRole("button", { name: "从 Chrome 导入" }));

  // First scan detects running Chrome, shows App-Bound Encryption warning and proxy extension warning, and blocks import.
  await waitFor(() =>
    expect(screen.getByText("检测到 Google Chrome 正在运行（lockfile 已锁定）")).toBeInTheDocument()
  );
  expect(screen.getByText(/检测到 Windows App-Bound 加密/)).toBeInTheDocument();
  expect(screen.getByText(/Proxy SwitchyOmega/)).toBeInTheDocument();
  expect(screen.getByRole("button", { name: /开始导入/ })).toBeDisabled();

  // Rescan after closing Chrome, assign proxy node, and import.
  await user.click(screen.getByRole("button", { name: "重新扫描" }));
  await waitFor(() =>
    expect(screen.queryByText("检测到 Google Chrome 正在运行（lockfile 已锁定）")).not.toBeInTheDocument()
  );
  await user.click(screen.getByRole("combobox", { name: "批量选择默认出口节点" }));
  await user.click(screen.getByRole("option", { name: /日本直连/ }));
  await user.click(screen.getByRole("button", { name: /开始导入/ }));

  await waitFor(() =>
    expect(importedParams).toEqual({
      userDataDir: "C:\\Users\\Test\\AppData\\Local\\Google\\Chrome\\User Data",
      skipCache: true,
      clearSessions: true,
      items: [
        {
          directory: "Default",
          name: "个人主号",
          note: "迁自 Chrome（Default）",
          homepage: "https://chatgpt.com/",
          proxyId: "custom_jp",
          timezoneMode: "auto",
          localeMode: "auto",
          linkedAccounts: [{ site: "Google", accounts: ["main@gmail.com"] }],
        },
      ],
    })
  );
  await waitFor(() => expect(screen.getByText(/已完成导入：成功 1 \/ 1 个/)).toBeInTheDocument());
  expect(screen.getByText(/Windows App-Bound 加密/)).toBeInTheDocument();
  expect(screen.getByText(/chrome:\/\/extensions/)).toBeInTheDocument();
});

it("searches notes and prevents opening unavailable nodes while allowing configuration repair", async () => {
  const user = userEvent.setup(); render(<TemporaryWindowsPage />);
  await user.type(screen.getByRole("textbox", { name: "搜索临时窗口" }), "购物");
  expect(screen.getByRole("article", { name: "临时窗口 日本窗口" })).toBeInTheDocument();
  act(() => useKeeperStore.setState(state => ({ proxies: { ...state.proxies, nodes: [] } })));
  const card = within(screen.getByRole("article", { name: "临时窗口 日本窗口" }));
  expect(card.getByRole("button", { name: "打开" })).toBeDisabled();
  expect(card.getByRole("button", { name: "编辑" })).toBeEnabled();
});
