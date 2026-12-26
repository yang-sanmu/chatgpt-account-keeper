import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DoPoolArtifacts, DoPoolState } from "@/ipc/coreBindings";

const mockAgentCall = vi.fn();
let latestOnAgentEvent: ((e: { name: string; payload?: unknown }) => void) | null = null;

vi.mock("@/ipc/bridge", () => ({
  agentCall: (...args: unknown[]) => mockAgentCall(...args),
  subscribeTauriEvents: vi.fn(
    async (handlers: { onAgentEvent?: (e: { name: string; payload?: unknown }) => void }) => {
      latestOnAgentEvent = handlers.onAgentEvent ?? null;
      return [];
    },
  ),
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn(async () => null),
}));

vi.mock("@tauri-apps/plugin-opener", () => ({
  revealItemInDir: vi.fn(async () => {}),
}));

import { DoPoolPage } from "./do-pool-page";

const sampleState: DoPoolState = {
  settings: {
    defaultTag: "vpn-pool",
    defaultSize: "s-1vcpu-512mb-10gb",
    defaultCount: 10,
    clashScriptPath: "",
    apiNetworkMode: "account_proxy",
    scriptNamePrefix: "[自建] DO",
    includeHy2InScript: false,
    createDedicatedGroup: false,
    dedicatedGroupName: "DO 节点池",
    updatedAt: "2026-12-21T00:00:00Z",
  },
  presets: [
    {
      id: "dopreset_1",
      name: "默认预设",
      isActive: true,
      baseImage: "debian-13-x64",
      vlessPort: 56702,
      hy2Port: 443,
      sniDomain: "aws.amazon.com",
      sourceVpsId: null,
      realityPublicKey: "mYYQnuw4zlGOOS7K3jt50Gg-Csdanuun3a3My9eu1EM",
      realityShortId: "9a94742335ae2f1c",
      certFingerprint: "a".repeat(64),
      keyFingerprint: "b".repeat(64),
      hasSecrets: true,
      createdAt: "2026-12-21T00:00:00Z",
      updatedAt: "2026-12-21T00:00:00Z",
    },
  ],
  accounts: [
    {
      id: "doacc_1",
      name: "do-sgp",
      sortOrder: 0,
      enabled: true,
      lifecycleStatus: "active",
      hasApiToken: true,
      tokenHint: "dop_v1_****1234",
      email: "sgp@example.com",
      doAccountStatus: "active",
      dropletLimit: 10,
      balance: {
        accountBalance: "-100.00",
        monthToDateBalance: "-95.00",
        monthToDateUsage: "5.00",
        generatedAt: "2026-12-21T00:00:00Z",
      },
      catalog: null,
      region: "sgp1",
      size: "",
      snapshotMode: "auto",
      pinnedSnapshotId: "",
      defaultCount: 10,
      profileRel: "do-profiles/doacc_1",
      profileExists: true,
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
      note: "主力号",
      lastSyncedAt: "2026-12-21T01:00:00Z",
      lastError: null,
      snapshotCount: 1,
      activeDropletCount: 1,
      tempMotherCount: 0,
      snapshotStale: false,
      createdAt: "2026-12-21T00:00:00Z",
      updatedAt: "2026-12-21T01:00:00Z",
    },
  ],
  snapshots: [],
  droplets: [
    {
      accountId: "doacc_1",
      accountName: "do-sgp",
      dropletId: "1001",
      name: "vpn-do-sgp-001",
      region: "sgp1",
      sizeSlug: "s-1vcpu-512mb-10gb",
      status: "active",
      publicIpv4: "198.51.100.88",
      tags: ["vpn-pool", "batch-1221-1000"],
      batchTag: "batch-1221-1000",
      isTempMother: false,
      presetId: "dopreset_1",
      useCloudInit: false,
      importedVlessNodeId: null,
      importedHy2NodeId: null,
      createdAt: "2026-12-21T01:00:00Z",
      syncedAt: "2026-12-21T01:05:00Z",
    },
  ],
  runs: [],
  activeActions: [],
  defaultClashScriptPath: "C:\\Users\\Test\\Script.js",
  autoDown: {
    fixedTimesEnabled: false,
    fixedTimes: [],
    countdownActive: false,
    countdownDurationMinutes: null,
    countdownTargetAt: null,
    includeTempMothers: true,
    removeImportedProxies: true,
    nextFixedAt: null,
    nextFixedSlot: null,
    nextRunAt: null,
    nextRunKind: null,
    waitingBusyRetry: false,
    lastTriggeredAt: null,
    lastTriggerKind: null,
    lastTriggerLabel: null,
    lastStatus: null,
    lastSummary: null,
    lastRunId: null,
    updatedAt: "2026-12-21T00:00:00Z",
  },
};

const sampleArtifacts: DoPoolArtifacts = {
  ipCount: 1,
  ipsPlain: "198.51.100.88\n",
  ipsClashArray: '    "198.51.100.88",\n',
  nodesCsv: "ip,account\n198.51.100.88,do-sgp\n",
  clashScript: 'function main(config) {\n  const poolIPs = [\n    "198.51.100.88",\n  ];\n  return config;\n}\n',
  shadowrocketLinks: "vless://uuid@198.51.100.88:56702",
  maskedAccountsJson: '{"accounts":[{"name":"do-sgp","token":"dop_v1_****1234"}]}',
  deliveryJson: '{"mode":"delivery","accounts":[]}',
  files: [],
};

describe("DoPoolPage", () => {
  beforeEach(() => {
    latestOnAgentEvent = null;
    mockAgentCall.mockReset();
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") return sampleState;
      if (method === "doPool.renderArtifacts") return sampleArtifacts;
      if (method === "vps.list") return { nodes: [], sshHosts: [], environment: {}, challenges: [], active: [] };
      return null;
    });
  });

  it("renders account card, switches to droplets tab, and opens delivery drawer", async () => {
    const user = userEvent.setup();
    render(<DoPoolPage />);

    expect(await screen.findByText("do-sgp")).toBeInTheDocument();
    expect(screen.getByText("sgp@example.com")).toBeInTheDocument();
    expect(screen.getByText("默认预设")).toBeInTheDocument();

    // 切换到节点池实例 Tab 查看公网 IP
    await user.click(screen.getByRole("tab", { name: /节点池实例/ }));
    expect(await screen.findByText("198.51.100.88")).toBeInTheDocument();

    // 打开交付配置抽屉，检查 IP 列表、JSON 账号列表与 Clash 覆写脚本
    await user.click(screen.getByRole("button", { name: /交付配置/ }));
    expect(await screen.findByText("DO 节点池 · 部署交付中心")).toBeInTheDocument();
    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.renderArtifacts", expect.anything());
    });
    expect(screen.getByRole("button", { name: "覆盖完整扩展覆写脚本" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "仅替换原脚本 IP 数组" })).toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: /JSON 账号列表/ }));
    expect(await screen.findByText(/dop_v1_\*\*\*\*1234/)).toBeInTheDocument();
  });

  it("uses Debian 13 for new cloud-init presets", async () => {
    const user = userEvent.setup();
    render(<DoPoolPage />);
    await screen.findByText("do-sgp");
    await user.click(screen.getByRole("button", { name: "预设密钥与设置" }));
    expect(await screen.findByDisplayValue("debian-13-x64")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "本地一键生成并激活" }));
    expect(mockAgentCall).toHaveBeenCalledWith("doPool.createPresetLocal", {
      input: expect.objectContaining({ baseImage: "debian-13-x64" }),
    });
  });

  it("[B01] freezes selected targets and aborts destroy if target disappears before confirm", async () => {
    let currentState = sampleState;
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") return currentState;
      if (method === "doPool.renderArtifacts") return sampleArtifacts;
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);
    await screen.findByText("do-sgp");

    await user.click(screen.getByRole("tab", { name: /节点池实例/ }));
    await screen.findByText("198.51.100.88");

    // 勾选唯一实例并打开「销毁选中」确认框
    const checkboxes = screen.getAllByRole("checkbox");
    await user.click(checkboxes[1]!);
    await user.click(screen.getByRole("button", { name: /销毁选中/ }));
    expect(await screen.findByText("确认销毁选中的 1 台实例？")).toBeInTheDocument();

    // 在用户点击确认前，后台同步使该实例消失
    currentState = { ...sampleState, droplets: [] };
    latestOnAgentEvent?.({ name: "doPool.changed", payload: {} });
    await waitFor(() => {
      expect(
        mockAgentCall.mock.calls.filter(([m]) => m === "doPool.state").length,
      ).toBeGreaterThanOrEqual(2);
    });

    // 点击确认：绝不允许下发空 droplets 的 doPool.down 退化为整池销毁
    await user.click(screen.getByRole("button", { name: "确认销毁停费" }));
    expect(mockAgentCall).not.toHaveBeenCalledWith("doPool.down", expect.anything());
  });

  it("[B08] rejects empty or zero totalCount in Up dialog instead of falling back to defaults", async () => {
    const user = userEvent.setup();
    render(<DoPoolPage />);
    await screen.findByText("do-sgp");

    await user.click(screen.getByRole("button", { name: /批量拉起/ }));
    expect(await screen.findByText("批量拉起 DO 节点池")).toBeInTheDocument();

    // 切换到「按账号顺序分配总台数」并清空输入框
    const modeSelect = screen.getByDisplayValue("按各账号配置数量");
    await user.selectOptions(modeSelect, "total");
    const numInput = screen.getByDisplayValue("40");
    await user.clear(numInput);

    const submitBtn = screen.getByRole("button", { name: "立即批量拉起" });
    expect(submitBtn).toBeDisabled();
    expect(screen.getByRole("alert")).toHaveTextContent("1~2000");

    await user.type(numInput, "0");
    expect(submitBtn).toBeDisabled();

    await user.clear(numInput);
    await user.type(numInput, "12");
    expect(submitBtn).toBeEnabled();
    await user.click(submitBtn);

    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.up", {
        input: expect.objectContaining({
          countMode: "total",
          totalCount: 12,
          countPerAccount: 0,
          tag: null,
        }),
      });
    });
  });

  it("[B15] invalidates stale artifacts and re-fetches when droplets change while drawer is open", async () => {
    let currentState = sampleState;
    let currentArtifacts = sampleArtifacts;
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") return currentState;
      if (method === "doPool.renderArtifacts") return currentArtifacts;
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);
    await screen.findByText("do-sgp");

    await user.click(screen.getByRole("button", { name: /交付配置/ }));
    expect(await screen.findByText(/198\.51\.100\.88/)).toBeInTheDocument();
    const callsBefore = mockAgentCall.mock.calls.filter(
      ([m]) => m === "doPool.renderArtifacts",
    ).length;

    // 后台换 IP / 同步后公网 IP 变更，触发 doPool.changed
    currentState = {
      ...sampleState,
      droplets: [
        {
          ...sampleState.droplets[0]!,
          dropletId: "1002",
          publicIpv4: "203.0.113.99",
          syncedAt: "2026-12-21T02:00:00Z",
        },
      ],
    };
    currentArtifacts = {
      ...sampleArtifacts,
      ipsPlain: "203.0.113.99\n",
      clashScript: 'function main(config) {\n  const poolIPs = [\n    "203.0.113.99",\n  ];\n  return config;\n}\n',
    };
    latestOnAgentEvent?.({ name: "doPool.changed", payload: {} });

    await waitFor(() => {
      expect(
        mockAgentCall.mock.calls.filter(([m]) => m === "doPool.renderArtifacts").length,
      ).toBeGreaterThan(callsBefore);
    });
    expect(await screen.findByText(/203\.0\.113\.99/)).toBeInTheDocument();
  });

  it("[B05-R2] disables JSON import button while a DO task is active", async () => {
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") {
        return { ...sampleState, activeActions: ["down"] };
      }
      return null;
    });

    render(<DoPoolPage />);
    await screen.findByText("do-sgp");
    expect(screen.getByRole("button", { name: /导入 JSON/ })).toBeDisabled();
  });

  it("defaults new account to cloud_init, supports Up regionOverride, distinguishes filtered empty state [F7], and shows DO warning cleanly", async () => {
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") {
        return {
          ...sampleState,
          accounts: [
            {
              ...sampleState.accounts[0]!,
              doAccountStatus: "warning",
            },
            {
              ...sampleState.accounts[0]!,
              id: "doacc_2",
              name: "do-empty",
              doAccountStatus: "active",
              activeDropletCount: 0,
            },
          ],
        };
      }
      if (method === "doPool.renderArtifacts") return sampleArtifacts;
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);

    // #4 DO warning 提醒展示而不误报锁号
    expect(await screen.findByText("DO warning")).toBeInTheDocument();
    expect(screen.getByText(/DO warning 提醒/)).toBeInTheDocument();

    // #1 新增 DO 账号默认选中免快照 cloud_init（推荐）
    await user.click(screen.getByRole("button", { name: /新增 DO 账号/ }));
    expect(
      await screen.findByDisplayValue("免快照 cloud-init 自动装 sing-box（推荐）"),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "取消" }));

    // #2 拉起弹窗支持「临时统一区域」
    await user.click(screen.getByRole("button", { name: /批量拉起/ }));
    const regionSelect = await screen.findByDisplayValue("跟随各账号自身区域");
    await user.selectOptions(regionSelect, "fra1");
    await user.click(screen.getByRole("button", { name: "立即批量拉起" }));
    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.up", {
        input: expect.objectContaining({
          regionOverride: "fra1",
        }),
      });
    });

    // [F7] 实例表筛选为空时不误报“费用 $0/小时”，且支持一键清空筛选
    await user.click(screen.getByRole("tab", { name: /节点池实例/ }));
    await screen.findByText("198.51.100.88");
    const accFilter = screen.getByDisplayValue("全部账号");
    await user.selectOptions(accFilter, "doacc_2");
    expect(
      await screen.findByText(/当前筛选条件下没有匹配的实例（全池仍有 1 台实例/),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "清空筛选条件" }));
    expect(await screen.findByText("198.51.100.88")).toBeInTheDocument();
  });

  it("renders dynamic synced regions/sizes, flags sfo3+$4 incompatibility with one-click fix, supports live refresh, and estimates actual droplet cost", async () => {
    const syncedCatalog = {
      regions: [
        {
          slug: "sfo2",
          name: "San Francisco 2",
          available: true,
          sizes: ["s-1vcpu-1gb", "s-1vcpu-2gb"],
        },
        {
          slug: "sfo3",
          name: "San Francisco 3",
          available: true,
          sizes: ["s-1vcpu-1gb", "s-1vcpu-2gb"],
        },
        {
          slug: "sgp1",
          name: "Singapore 1",
          available: true,
          sizes: ["s-1vcpu-512mb-10gb", "s-1vcpu-1gb", "s-1vcpu-2gb"],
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
          regions: ["sgp1"],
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
          regions: ["sgp1", "sfo2", "sfo3"],
          available: true,
          description: "Basic",
        },
        {
          slug: "s-1vcpu-2gb",
          memoryMb: 2048,
          vcpus: 1,
          diskGb: 50,
          transferTb: 2,
          priceMonthly: 12,
          priceHourly: 0.01786,
          regions: ["sgp1", "sfo2", "sfo3"],
          available: true,
          description: "Basic",
        },
      ],
      syncedAt: "2026-12-25T10:00:00Z",
    };

    const stateWithCatalog: DoPoolState = {
      ...sampleState,
      accounts: [
        {
          ...sampleState.accounts[0]!,
          region: "sfo3",
          size: "",
          catalog: syncedCatalog,
        },
      ],
      droplets: [
        {
          ...sampleState.droplets[0]!,
          dropletId: "2001",
          region: "sfo3",
          sizeSlug: "s-1vcpu-1gb",
        },
        {
          ...sampleState.droplets[0]!,
          dropletId: "2002",
          name: "vpn-do-sgp-002",
          publicIpv4: "198.51.100.89",
          region: "sfo2",
          sizeSlug: "s-1vcpu-2gb",
        },
      ],
    };

    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") return stateWithCatalog;
      if (method === "doPool.fetchCatalog") return syncedCatalog;
      if (method === "doPool.renderArtifacts") return sampleArtifacts;
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);

    // 顶部实时费用按实际机型汇总：$0.00893 + $0.01786 = $0.027/小时
    expect(await screen.findByText("$0.027/小时")).toBeInTheDocument();
    // 账号卡片直接提示 sfo3 不支持默认 $4 机型
    expect(
      screen.getByText(/区域 sfo3 · 旧金山 3 当前不支持机型 s-1vcpu-512mb-10gb/),
    ).toBeInTheDocument();

    // 打开账号配置弹窗：可见 sfo2，不可用 sfo1 为 disabled，且有一键切换最低配按钮
    await user.click(screen.getByRole("button", { name: "配置" }));
    const accRegionSelect = await screen.findByLabelText("目标区域");
    expect(accRegionSelect).toHaveValue("sfo3");
    expect(
      screen.getByRole("option", { name: /sfo2 · 旧金山 2（最低 \$6\/月）/ }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: /sfo1 · 旧金山 1（不可用）/ }),
    ).toBeDisabled();

    // 点击刷新地区/机型触发 doPool.fetchCatalog（显式直连传 ""）
    await user.click(screen.getByRole("button", { name: /刷新地区\/机型/ }));
    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.fetchCatalog", {
        input: {
          accountId: "doacc_1",
          apiToken: null,
          proxyId: "",
        },
      });
    });

    // 一键改用该区最低可用机型 s-1vcpu-1gb（$6/月），冲突告警消失
    const fixBtn = screen.getByRole("button", {
      name: /改用 s-1vcpu-1gb（\$6\/月）/,
    });
    await user.click(fixBtn);
    expect(screen.getByLabelText("规格机型")).toHaveValue("s-1vcpu-1gb");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "取消" }));

    // 批量拉起弹窗：选择 sfo3 时提示冲突，支持一键临时改用 s-1vcpu-1gb 并携带 sizeOverride 提交
    await user.click(screen.getByRole("button", { name: /批量拉起/ }));
    expect(
      await screen.findByText(/检测到 1 个账号的区域与机型可能不兼容/),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", {
        name: /本次临时改用 s-1vcpu-1gb（\$6\/月）/,
      }),
    );
    expect(screen.getByLabelText("临时统一机型")).toHaveValue("s-1vcpu-1gb");
    await user.click(screen.getByRole("button", { name: "立即批量拉起" }));
    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.up", {
        input: expect.objectContaining({
          sizeOverride: "s-1vcpu-1gb",
        }),
      });
    });
  });

  it("drops in-flight catalog refresh and hides old account catalog when replacing API token", async () => {
    const oldCatalog = {
      regions: [
        {
          slug: "sfo3",
          name: "San Francisco 3",
          available: true,
          sizes: ["s-1vcpu-1gb"],
        },
      ],
      sizes: [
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

    const deferred: { resolve: ((v: typeof oldCatalog) => void) | null } = {
      resolve: null,
    };
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") {
        return {
          ...sampleState,
          accounts: [
            {
              ...sampleState.accounts[0]!,
              region: "sfo3",
              size: "s-1vcpu-1gb",
              catalog: oldCatalog,
            },
          ],
        };
      }
      if (method === "doPool.fetchCatalog") {
        return new Promise((resolve) => {
          deferred.resolve = resolve;
        });
      }
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);

    // 账号卡片显示已配置机型的价格
    expect(await screen.findByText(/\$6\/月/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "配置" }));
    expect(
      await screen.findByText(/已按该账号实时同步（1 个可用区）/),
    ).toBeInTheDocument();

    // 发起旧 Token 的刷新请求（挂起中）
    await user.click(screen.getByRole("button", { name: /刷新地区\/机型/ }));
    expect(screen.getByRole("button", { name: /刷新中/ })).toBeDisabled();

    // 挂起期间输入新 Token：立即停止显示旧账号已同步态，且恢复按钮可点
    const tokenInput = screen.getByPlaceholderText(/输入新 Token 以替换/);
    await user.type(tokenInput, "dop_v1_brand_new_token_9999");
    expect(
      screen.queryByText(/已按该账号实时同步/),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: /刷新地区\/机型/ }),
    ).toBeEnabled();

    // 旧请求迟到返回：必须被丢弃，不能把旧账号目录复活成新 Token 的实时目录
    deferred.resolve?.(oldCatalog);
    await waitFor(() => {
      expect(
        screen.queryByText(/已按该账号实时同步/),
      ).not.toBeInTheDocument();
    });
  });

  it("configures multiple fixed auto-down times, starts countdown, shows live banner, and cancels countdown", async () => {
    const futureIso = new Date(Date.now() + 90 * 60_000).toISOString();
    let currentState: DoPoolState = sampleState;
    mockAgentCall.mockImplementation(async (method: string, params?: Record<string, unknown>) => {
      if (method === "doPool.state") return currentState;
      if (method === "doPool.saveAutoDownSchedule") {
        const input = (params as { input: { fixedTimesEnabled: boolean; fixedTimes: string[]; includeTempMothers: boolean; removeImportedProxies: boolean } }).input;
        const nextAutoDown = {
          ...currentState.autoDown,
          ...input,
          nextFixedAt: input.fixedTimesEnabled ? futureIso : null,
          nextFixedSlot: input.fixedTimes[0] ?? null,
        };
        currentState = { ...currentState, autoDown: nextAutoDown };
        return nextAutoDown;
      }
      if (method === "doPool.startAutoDownCountdown") {
        const input = (params as { input: { durationMinutes: number; includeTempMothers: boolean | null; removeImportedProxies: boolean | null } }).input;
        const nextAutoDown = {
          ...currentState.autoDown,
          countdownActive: true,
          countdownDurationMinutes: input.durationMinutes,
          countdownTargetAt: futureIso,
          includeTempMothers: input.includeTempMothers ?? currentState.autoDown.includeTempMothers,
          removeImportedProxies: input.removeImportedProxies ?? currentState.autoDown.removeImportedProxies,
        };
        currentState = { ...currentState, autoDown: nextAutoDown };
        return nextAutoDown;
      }
      if (method === "doPool.cancelAutoDownCountdown") {
        const nextAutoDown = {
          ...currentState.autoDown,
          countdownActive: false,
          countdownTargetAt: null,
        };
        currentState = { ...currentState, autoDown: nextAutoDown };
        return nextAutoDown;
      }
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);
    await screen.findByText("do-sgp");

    // 打开定时停费弹窗
    await user.click(screen.getByRole("button", { name: /定时停费/ }));
    expect(await screen.findByText("定时一键全删停费")).toBeInTheDocument();

    // 添加多个固定时间点（常用快捷 02:00 / 23:00 + 输入框按回车添加 18:45），再移除 23:00 验证增删与排序
    await user.click(screen.getByRole("button", { name: "02:00" }));
    await user.click(screen.getByRole("button", { name: "23:00" }));
    const timeInput = screen.getByLabelText("固定停费时间");
    await user.clear(timeInput);
    await user.type(timeInput, "18:45{Enter}");
    await user.click(screen.getByRole("button", { name: "删除固定时间 23:00" }));
    await user.click(screen.getByRole("button", { name: "保存固定时间与选项" }));

    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.saveAutoDownSchedule", {
        input: {
          fixedTimesEnabled: true,
          fixedTimes: ["02:00", "18:45"],
          includeTempMothers: true,
          removeImportedProxies: true,
        },
      });
    });

    // 校验 0 小时 0 分钟非法倒计时禁用按钮
    const hoursInput = screen.getByLabelText("倒计时小时");
    const minsInput = screen.getByLabelText("倒计时分钟");
    await user.clear(hoursInput);
    await user.type(hoursInput, "0");
    await user.clear(minsInput);
    await user.type(minsInput, "0");
    expect(screen.getByRole("button", { name: "开启倒计时" })).toBeDisabled();

    // 点击快捷时长「2 小时」并开启倒计时
    await user.click(screen.getByRole("button", { name: "2 小时" }));
    await user.click(screen.getByRole("button", { name: "开启倒计时" }));
    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.startAutoDownCountdown", {
        input: {
          durationMinutes: 120,
          includeTempMothers: true,
          removeImportedProxies: true,
        },
      });
    });

    // 关闭弹窗后，主页面显示倒计时与固定时间双开横幅，且支持直接取消倒计时
    const closeBtns = screen.getAllByRole("button", { name: "关闭" });
    await user.click(closeBtns[closeBtns.length - 1]!);
    expect(await screen.findByText(/倒计时停费：还剩/)).toBeInTheDocument();
    expect(screen.getByText(/每日定时停费：02:00 \/ 18:45/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "取消倒计时" }));
    await waitFor(() => {
      expect(mockAgentCall).toHaveBeenCalledWith("doPool.cancelAutoDownCountdown", {});
    });
    await waitFor(() => {
      expect(screen.queryByText(/倒计时停费：还剩/)).not.toBeInTheDocument();
    });
    expect(screen.getByText(/每日定时停费：02:00 \/ 18:45/)).toBeInTheDocument();
  });

  it("highlights failed auto-down when droplets are still running and jumps to logs from dialog", async () => {
    mockAgentCall.mockImplementation(async (method: string) => {
      if (method === "doPool.state") {
        return {
          ...sampleState,
          runs: [
            {
              id: "op_autodown_fail_1",
              action: "down",
              status: "failed",
              summary: null,
              log: "⏰ 定时一键全删停费已自动触发（固定时间 02:00）\n✗ 销毁失败",
              error: "代理不可用",
              startedAt: "2026-12-25T18:00:00Z",
              finishedAt: "2026-12-25T18:00:02Z",
            },
          ],
          autoDown: {
            ...sampleState.autoDown,
            lastTriggeredAt: "2026-12-25T18:00:00Z",
            lastTriggerKind: "fixed_time",
            lastTriggerLabel: "固定时间 02:00",
            lastStatus: "failed",
            lastSummary: "定时停费启动失败：代理不可用",
            lastRunId: "op_autodown_fail_1",
          },
        };
      }
      return null;
    });

    const user = userEvent.setup();
    render(<DoPoolPage />);
    expect(await screen.findByText("上次失败")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /定时停费/ }));
    expect(await screen.findByText("执行失败")).toBeInTheDocument();
    expect(screen.getByText("定时停费启动失败：代理不可用")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /查看日志/ }));
    expect(screen.queryByText("定时一键全删停费")).not.toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /任务日志/ })).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });
});
