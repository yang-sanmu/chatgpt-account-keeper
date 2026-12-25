import { StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { makeAccount, makeBootstrap, tauri } from "@/test/harness";
import { __resetKeeperStoreForTests, useKeeperStore } from "@/store/keeperStore";
import { TooltipProvider } from "@/components/ui/tooltip";
import { AppShell } from "@/components/layout/app-shell";
import { ChatGptPage } from "./chatgpt-page";
import { SettingsPage } from "@/pages/settings/settings-page";
import { ProxiesPage } from "@/pages/proxies/proxies-page";
import { AgentSettingsCard } from "@/pages/settings/agent-settings-card";

const store = () => useKeeperStore.getState();

beforeEach(async () => {
  vi.clearAllMocks();
  tauri.reset();
  __resetKeeperStoreForTests();
  await store().bootstrapApp();
  tauri.emitBootstrap(
    makeBootstrap({
      accounts: [makeAccount({ id: "acc-1", email: "user@example.com" })],
      groups: [{ id: "grp-1", name: "主力分组", proxyId: null, timezone: null, locale: null }],
      conversations: {
        日常问答: { topic: "编程", minRounds: 2, maxRounds: 4 },
      },
    })
  );
  tauri.onMethod("history.listAccounts", () => []);
  tauri.onMethod("mail.getSettings", () => ({
    imapHost: null,
    imapPort: 993,
    imapTls: true,
    imapUser: null,
    imapPasswordConfigured: false,
    autoReloginDefault: false,
    reloginHeadless: null,
  }));
});

describe("Doppel 导航外壳与 ChatGPT 模块整合", () => {
  it("侧栏显示 Doppel 品牌与三层导航，且底部不再保留调度按钮", async () => {
    const user = userEvent.setup();
    render(
      <TooltipProvider>
        <AppShell>
          <div>content</div>
        </AppShell>
      </TooltipProvider>
    );

    expect(screen.getByText("Doppel")).toBeInTheDocument();
    expect(screen.getByText("工作台")).toBeInTheDocument();
    expect(screen.getByText("工具")).toBeInTheDocument();
    expect(screen.getByText("底座与系统")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /ChatGPT/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "代理节点" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "启动调度" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "停止调度" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "会话策略" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "历史" })).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /ChatGPT/ }));
    expect(store().nav).toBe("chatgpt");
  });

  it("ChatGPT 大 Tab 整合五个子标签，并在顶栏控制调度启停", async () => {
    const user = userEvent.setup();
    store().setNav("chatgpt");
    render(
      <TooltipProvider>
        <ChatGptPage />
      </TooltipProvider>
    );

    // 顶栏调度控制按钮
    const startBtn = screen.getByRole("button", { name: "启动调度" });
    await user.click(startBtn);
    expect(store().schedulerStartDialogOpen).toBe(true);

    // 切换到账号分组子标签
    await user.click(screen.getByRole("tab", { name: /账号分组/ }));
    expect(store().gptTab).toBe("groups");
    expect(screen.getByText("主力分组")).toBeInTheDocument();

    // 切换到会话策略子标签
    await user.click(screen.getByRole("tab", { name: /会话策略/ }));
    expect(store().gptTab).toBe("conversations");
    expect(screen.getByText("日常问答")).toBeInTheDocument();

    // 切换到运行历史子标签
    await user.click(screen.getByRole("tab", { name: /运行历史/ }));
    expect(store().gptTab).toBe("history");
    expect(screen.getByText("未选择账号")).toBeInTheDocument();

    // 切换到配置子标签：包含自启开关、调度巡检配置与接码邮箱配置
    await user.click(screen.getByRole("tab", { name: /配置/ }));
    expect(store().gptTab).toBe("settings");
    expect(screen.getByLabelText("启动后自动开始调度")).toBeInTheDocument();
    expect(screen.getByText("调度与巡检配置")).toBeInTheDocument();
    expect(screen.getByText("接码邮箱与自动重登（IMAP）")).toBeInTheDocument();
    expect(screen.queryByLabelText("自动清理 Profile 缓存")).not.toBeInTheDocument();
  });

  it("全局设置只保留桌面偏好、Profile 缓存维护与关于信息，代理节点页不再包含账号分组", async () => {
    const user = userEvent.setup();
    let updatedPatch: Record<string, unknown> | undefined;
    tauri.onMethod("settings.update", (params) => {
      updatedPatch = params.patch as Record<string, unknown>;
      return { ...(store().agentSettings as object), ...updatedPatch };
    });

    const { unmount } = render(<SettingsPage />);
    expect(screen.getByText("桌面偏好")).toBeInTheDocument();
    expect(screen.getByLabelText("自动清理 Profile 缓存")).toBeInTheDocument();
    expect(screen.getByText("关于与许可")).toBeInTheDocument();
    expect(screen.queryByText("调度与巡检配置")).not.toBeInTheDocument();
    expect(screen.queryByText("接码邮箱与自动重登（IMAP）")).not.toBeInTheDocument();
    expect(screen.queryByText("启动后自动开始调度")).not.toBeInTheDocument();

    await user.click(screen.getByRole("switch", { name: "自动清理 Profile 缓存" }));
    await waitFor(() => expect(updatedPatch).toEqual({ profileAutoCleanEnabled: true }));
    unmount();

    render(
      <TooltipProvider>
        <ProxiesPage />
      </TooltipProvider>
    );
    expect(screen.getByRole("heading", { name: "代理节点" })).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "账号分组" })).not.toBeInTheDocument();
  });

  it("离开账号子标签或 ChatGPT 页时清理历史抽屉，且调度运行中在侧栏显示状态提示", async () => {
    store().setNav("chatgpt");
    store().setGptTab("accounts");
    store().openHistoryDrawer("acc-1");
    expect(store().historyDrawerAccountId).toBe("acc-1");

    store().setGptTab("groups");
    expect(store().historyDrawerAccountId).toBeNull();

    store().setGptTab("accounts");
    store().openHistoryDrawer("acc-1");
    store().setNav("settings");
    expect(store().historyDrawerAccountId).toBeNull();

    act(() => {
      tauri.emitAgentEvent("scheduler.changed", {
        running: true,
        enabled: true,
        accounts: {},
        lastResults: {},
      });
    });

    render(
      <TooltipProvider>
        <AppShell>
          <div>content</div>
        </AppShell>
      </TooltipProvider>
    );
    expect(screen.getByRole("button", { name: /ChatGPT.*调度运行中/ })).toBeInTheDocument();
  });

  it("调度与巡检配置在未修改时跟随外部同步，已修改时保留草稿", () => {
    render(<AgentSettingsCard />);
    const intervalInput = screen.getByLabelText("调度间隔 (分钟)");
    const saveButton = screen.getByRole("button", { name: "保存设置" });
    expect(saveButton).toBeDisabled();

    // 未修改草稿时收到外部 settings.changed：直接同步最新值且不出现假脏态。
    act(() => {
      tauri.emitAgentEvent("settings.changed", {
        ...(store().agentSettings as object),
        intervalMinutes: 45,
      });
    });
    expect(intervalInput).toHaveValue(45);
    expect(saveButton).toBeDisabled();

    // 用户开始编辑后再收到外部同步：保留用户输入。
    fireEvent.change(intervalInput, { target: { value: "88" } });
    expect(saveButton).toBeEnabled();
    act(() => {
      tauri.emitAgentEvent("settings.changed", {
        ...(store().agentSettings as object),
        intervalMinutes: 60,
      });
    });
    expect(intervalInput).toHaveValue(88);
    expect(saveButton).toBeEnabled();
  });

  it("StrictMode 下未修改的草稿也会跟随外部同步", () => {
    // StrictMode 会把 setState updater 调两次。updater 里若有副作用（改 ref），
    // 第二次调用看到的是被第一次改过的状态，外部同步就被吞掉。
    render(
      <StrictMode>
        <AgentSettingsCard />
      </StrictMode>
    );
    const intervalInput = screen.getByLabelText("调度间隔 (分钟)");
    act(() => {
      tauri.emitAgentEvent("settings.changed", {
        ...(store().agentSettings as object),
        intervalMinutes: 45,
      });
    });
    expect(intervalInput).toHaveValue(45);
    expect(screen.getByRole("button", { name: "保存设置" })).toBeDisabled();
  });
});
