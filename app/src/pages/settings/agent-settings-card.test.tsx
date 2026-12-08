import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { makeBootstrap, tauri } from "@/test/harness";
import { __resetKeeperStoreForTests, useKeeperStore } from "@/store/keeperStore";
import { AgentSettingsCard } from "./agent-settings-card";

const ALLOWED_PATCH_KEYS = new Set([
  "intervalMinutes",
  "jitterMinutes",
  "headless",
  "statusCheckMinutes",
  "statusCheckOnStartup",
  "statusCheckEnabled",
  "promoCheckEnabled",
  "scheduledPromoCheckEnabled",
  "openPageTimeoutMinutes",
  "profileAutoCleanEnabled",
]);

function assertValidSettingsUpdate(params: Record<string, unknown> | undefined): void {
  expect(params).toBeDefined();
  const patch = params?.patch as Record<string, unknown> | undefined;
  expect(patch).toBeTypeOf("object");
  for (const key of Object.keys(patch ?? {})) {
    expect(ALLOWED_PATCH_KEYS.has(key), `unexpected settings patch key: ${key}`).toBe(true);
  }
}

beforeEach(async () => {
  vi.clearAllMocks();
  tauri.reset();
  __resetKeeperStoreForTests();
  await useKeeperStore.getState().bootstrapApp();
});

describe("Agent 配置保存", () => {
  it.each([false, true])("调度器状态为 %s 时，修改配置只提交合法可写字段", async (schedulerEnabled) => {
    const user = userEvent.setup();
    const bootstrap = makeBootstrap();
    const settings = { ...(bootstrap.settings as Record<string, unknown>), schedulerEnabled };
    tauri.emitBootstrap({ ...bootstrap, settings });
    let savedParams: Record<string, unknown> | undefined;
    tauri.onMethod("settings.update", (params) => {
      savedParams = params;
      assertValidSettingsUpdate(params);
      return { ...settings, ...(params.patch as object) };
    });

    render(<AgentSettingsCard />);
    fireEvent.change(screen.getByLabelText("调度间隔 (分钟)"), { target: { value: "90" } });
    await user.click(screen.getByRole("switch", { name: "自动巡检状态" }));
    await user.click(screen.getByRole("button", { name: "保存设置" }));

    await waitFor(() => expect(savedParams).toBeDefined());
    assertValidSettingsUpdate(savedParams);
    expect(savedParams?.patch).not.toHaveProperty("schedulerEnabled");
    expect(savedParams?.patch).toMatchObject({ intervalMinutes: 90, statusCheckEnabled: true });
    await waitFor(() => expect(screen.getByRole("button", { name: "保存设置" })).toBeDisabled());
    expect(useKeeperStore.getState().agentSettings).toMatchObject({
      intervalMinutes: 90, statusCheckEnabled: true, schedulerEnabled,
    });
    expect(tauri.methodSequence()).not.toContain("scheduler.start");
    expect(tauri.methodSequence()).not.toContain("scheduler.stop");
  });

  it("局部更新只发送提供的可写字段", async () => {
    tauri.emitBootstrap(makeBootstrap());
    await useKeeperStore.getState().updateAgentSettings({ headless: false });
    const call = tauri.calls.find((item) => item.command === "core_update_settings");
    expect(call?.args).toEqual({ patch: { headless: false } });
  });
});
