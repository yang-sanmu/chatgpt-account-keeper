import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DoPoolArtifacts, DoPoolState } from "@/ipc/coreBindings";

const mockAgentCall = vi.fn();

vi.mock("@/ipc/bridge", () => ({
  agentCall: (...args: unknown[]) => mockAgentCall(...args),
  subscribeTauriEvents: vi.fn(async () => []),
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
      baseImage: "debian-12-x64",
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
});
