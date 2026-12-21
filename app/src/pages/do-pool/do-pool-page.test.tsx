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
});
