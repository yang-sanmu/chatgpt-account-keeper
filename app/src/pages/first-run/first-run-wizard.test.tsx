import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { DEFAULT_STARTUP_INFO, makeAccount, makeBootstrap, tauri } from "@/test/harness";
import { __resetKeeperStoreForTests, useKeeperStore } from "@/store/keeperStore";
import { App } from "@/App";
import { FirstRunWizard } from "./first-run-wizard";

beforeEach(() => {
  vi.clearAllMocks();
  tauri.reset();
  __resetKeeperStoreForTests();
});

describe("P1 首次引导与坏钥恢复", () => {
  it("首次引导仅保留新建空库、选择已有数据目录与 v0.2.21 中转提示", () => {
    render(<FirstRunWizard />);
    expect(screen.getByText("新建空库")).toBeVisible();
    expect(screen.getByText("选择已有数据目录")).toBeVisible();
    expect(screen.getByText(/v0\.2\.21/)).toBeVisible();
    expect(screen.queryByText(/从旧版本导入/)).not.toBeInTheDocument();
  });

  it("环境变量覆盖数据目录时展示明确提示并禁用选择目录入口", () => {
    useKeeperStore.setState({
      startupInfo: {
        ...DEFAULT_STARTUP_INFO,
        initialized: false,
        dataDirectory: "D:\\override-data",
        dataDirectoryFromEnv: true,
      },
    });
    render(<FirstRunWizard />);
    expect(screen.getByText("当前数据目录由环境变量覆盖")).toBeVisible();
    expect(screen.getByText("D:\\override-data")).toBeVisible();
    expect(screen.getByText(/已禁用界面目录切换/)).toBeVisible();
  });

  it("启动检测到坏钥时阻断写入并需二次确认才重置主密钥", async () => {
    const user = userEvent.setup();
    let broken = true;
    tauri.onInvoke("get_startup_info", () => ({
      ...DEFAULT_STARTUP_INFO,
      coreError: broken
        ? {
            code: "KEY_CORRUPTED",
            message: "主密钥文件内容损坏，已停止写入以防覆盖原密钥",
            retryable: false,
          }
        : null,
    }));
    tauri.onInvoke("core_reset_key_and_secrets", (args) => {
      expect(args).toEqual({ confirm: true });
      broken = false;
      const snapshot = makeBootstrap();
      tauri.emitBootstrap(snapshot);
      return snapshot;
    });

    render(<App />);

    expect(await screen.findByText("核心存储启动受阻")).toBeVisible();
    expect(screen.getByText(/KEY_CORRUPTED/)).toBeVisible();
    expect(tauri.calls.some((c) => c.command === "core_reset_key_and_secrets")).toBe(false);

    await user.click(screen.getByRole("button", { name: "重置主密钥并清空凭据" }));
    expect(await screen.findByText("确认重置主密钥并清空旧加密凭据？")).toBeVisible();
    expect(tauri.calls.some((c) => c.command === "core_reset_key_and_secrets")).toBe(false);

    await user.click(screen.getByRole("button", { name: "确认重置" }));
    await waitFor(() =>
      expect(tauri.calls.some((c) => c.command === "core_reset_key_and_secrets")).toBe(true)
    );
    await waitFor(() =>
      expect(screen.queryByText("核心存储启动受阻")).not.toBeInTheDocument()
    );
  });

  it("未保存账号备注草稿在 hide_to_tray 隐藏到托盘后依然保留，保存时直连 core_update_account", async () => {
    await useKeeperStore.getState().bootstrapApp();
    tauri.emitBootstrap(
      makeBootstrap({
        accounts: [makeAccount({ id: "acc-1", note: "原始备注" })],
      })
    );
    tauri.onMethod("accounts.update", (params) =>
      makeAccount({
        id: String(params.id),
        note: String((params.patch as { note?: string })?.note ?? ""),
      })
    );

    useKeeperStore.getState().editAccount("acc-1", { note: "未保存草稿" });
    await useKeeperStore.getState().minimizeToTray(false);

    expect(tauri.calls.some((c) => c.command === "hide_to_tray")).toBe(true);
    expect(useKeeperStore.getState().accounts["acc-1"]?.draft?.note).toBe("未保存草稿");

    await useKeeperStore.getState().saveAccount("acc-1", { note: "未保存草稿" });
    const updateCall = tauri.calls.find((c) => c.command === "core_update_account");
    expect(updateCall?.args).toEqual({ id: "acc-1", patch: { note: "未保存草稿" } });
    expect(useKeeperStore.getState().accounts["acc-1"]?.baseline.note).toBe("未保存草稿");
    expect(useKeeperStore.getState().accounts["acc-1"]?.draft).toEqual({});
  });
});
