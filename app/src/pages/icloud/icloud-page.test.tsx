import { beforeEach, expect, it, vi } from "vitest";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { tauri, makeBootstrap, makeOperation } from "@/test/harness";
import { __resetKeeperStoreForTests, useKeeperStore } from "@/store/keeperStore";
import type { IcloudAccountState, IcloudDeletePlan, IcloudOverviewState } from "@/ipc/types";
import { notify } from "@/lib/notify";
import {
  IcloudPage,
  buildLocalDeletePlan,
  emailRowKey,
  parseDeleteInput,
} from "./icloud-page";

const initial: IcloudAccountState = {
  accountId: "icloud_primary",
  displayName: "默认 iCloud",
  sortOrder: 0,
  profileRel: "icloud-profiles/primary",
  config: { enabled: false, intervalMinutes: 15, label: "G", note: "", networkMode: "direct" },
  status: "idle",
  bound: true,
  busy: false,
  browserOpen: false,
  nextRunAt: null,
  cooldownUntil: null,
  lastSyncAt: "2026-10-22T10:00:00Z",
  lastMessage: "已同步",
  pendingEmail: null,
  history: [],
  emails: Array.from({ length: 2 }, (_, index) => ({
    id: `id${index}`,
    email: `mail${index}@example.com`,
    label: "G",
    cloudNote: "云端备注",
    localNote: "",
    usage: "unknown",
    remoteState: "active",
    createdAt: "2026-10-22T09:00:00Z",
  })),
};

function makeSecondAccount(overrides: Partial<IcloudAccountState> = {}): IcloudAccountState {
  return {
    accountId: "icloud_second",
    displayName: "备用 iCloud",
    sortOrder: 1,
    profileRel: "icloud-profiles/icloud_second",
    config: { enabled: true, mode: "batch", batchSize: 3, intervalMinutes: 60, label: "Backup", note: "备", networkMode: "system" },
    status: "idle",
    bound: true,
    busy: false,
    browserOpen: false,
    nextRunAt: "2026-10-23T11:00:00Z",
    cooldownUntil: null,
    lastSyncAt: "2026-10-22T10:05:00Z",
    lastMessage: "备用账号已同步",
    pendingEmail: null,
    history: [
      { at: "2026-10-22T10:05:00Z", action: "sync", outcome: "ok", message: "备用号同步记录" },
    ],
    emails: [
      {
        id: "b0",
        email: "second0@icloud.com",
        label: "Backup",
        cloudNote: "备用云备注",
        localNote: "",
        usage: "unused",
        remoteState: "active",
        createdAt: "2026-10-22T09:30:00Z",
      },
      {
        id: "b1",
        email: "second1@icloud.com",
        label: "Backup",
        cloudNote: "",
        localNote: "备用本地",
        usage: "unknown",
        remoteState: "active",
        createdAt: "2026-10-22T08:30:00Z",
      },
    ],
    ...overrides,
  };
}

const wrap = (...accounts: IcloudAccountState[]): IcloudOverviewState => ({ accounts });
const primary = () => useKeeperStore.getState().icloud!.accounts[0]!;

async function openAccountTab(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(screen.getByRole("tab", { name: new RegExp(name) }));
}

beforeEach(async () => {
  tauri.reset();
  __resetKeeperStoreForTests();
  await useKeeperStore.getState().bootstrapApp();
  tauri.emitBootstrap(makeBootstrap({ icloud: wrap(structuredClone(initial)) }));
  tauri.onMethod("icloud.getState", () => useKeeperStore.getState().icloud);
  tauri.onMethod("icloud.planDelete", params => {
    const accounts = useKeeperStore.getState().icloud?.accounts ?? [];
    const emails = (params.emails as string[]) ?? [];
    return buildLocalDeletePlan(accounts, emails);
  });
  tauri.onMethod("icloud.updateLocal", params => {
    const overview = useKeeperStore.getState().icloud!;
    const items = (params.items as { accountId: string; id: string }[]) ?? [];
    return {
      accounts: overview.accounts.map(acc => {
        const ids = items.filter(item => item.accountId === acc.accountId).map(item => item.id);
        if (!ids.length) return acc;
        return {
          ...acc,
          emails: acc.emails.map(row =>
            ids.includes(row.id)
              ? {
                  ...row,
                  ...(params.usage ? { usage: params.usage as typeof row.usage } : {}),
                  ...(params.localNote !== undefined
                    ? { localNote: params.localNote as string }
                    : {}),
                }
              : row
          ),
        };
      }),
    };
  });
});

// -----------------------------------------------------------------------------
// 既有核心能力回归测试
// -----------------------------------------------------------------------------

it("single delete requires confirmation and sends only the chosen address", async () => {
  const user = userEvent.setup();
  let submitted: unknown;
  tauri.onMethod("icloud.delete", params => {
    submitted = params;
    return makeOperation({ kind: "icloud-delete", state: "succeeded" });
  });
  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "删除 mail0@example.com" }));
  expect(screen.getByLabelText("待删除邮箱（每行一个）")).toHaveValue("mail0@example.com");
  expect(tauri.methodSequence()).not.toContain("icloud.delete");
  await user.click(screen.getByRole("button", { name: "取消" }));
  expect(tauri.methodSequence()).not.toContain("icloud.delete");
  await user.click(screen.getByRole("button", { name: "删除 mail0@example.com" }));
  await user.click(screen.getByRole("button", { name: "永久删除 1 个邮箱" }));
  await waitFor(() => expect(submitted).toEqual({ emails: ["mail0@example.com"] }));
});

it("selecting all filtered missing emails removes them from the list after batch deletion", async () => {
  const user = userEvent.setup();
  let submitted: unknown;
  const state = {
    ...initial,
    emails: initial.emails.map(row => ({ ...row, remoteState: "missing" as const })),
  };
  useKeeperStore.setState({ icloud: wrap(state) });
  tauri.onMethod("icloud.delete", params => {
    submitted = params;
    tauri.emitAgentEvent(
      "icloud.changed",
      wrap({ ...state, emails: [], lastMessage: "删除完成：已删除 2 个" })
    );
    return makeOperation({ kind: "icloud-delete", state: "succeeded" });
  });
  render(<IcloudPage />);
  expect(screen.getByRole("button", { name: "删除 mail0@example.com" })).toBeEnabled();
  await user.selectOptions(screen.getByLabelText("云端状态筛选"), "missing");
  await user.click(screen.getByRole("button", { name: "选择全部筛选结果" }));
  await user.click(screen.getByRole("button", { name: "批量删除" }));
  expect(screen.getByLabelText("待删除邮箱（每行一个）")).toHaveValue(
    "mail0@example.com\nmail1@example.com"
  );
  expect(screen.getByText(/同步确认云端不存在的邮箱会移除本地记录/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "永久删除 2 个邮箱" }));
  await waitFor(() =>
    expect(screen.queryByRole("button", { name: "删除 mail0@example.com" })).not.toBeInTheDocument()
  );
  expect(submitted).toEqual({ emails: ["mail0@example.com", "mail1@example.com"] });
  expect(primary().emails).toEqual([]);
});

it("batch deletion accepts multiline input, validates and deduplicates before submission", async () => {
  const user = userEvent.setup();
  let submitted: unknown;
  tauri.onMethod("icloud.delete", params => {
    submitted = params;
    return makeOperation({ kind: "icloud-delete", state: "succeeded" });
  });
  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "批量删除" }));
  const input = screen.getByLabelText("待删除邮箱（每行一个）");
  await user.type(input, "bad address");
  expect(screen.getByRole("alert")).toHaveTextContent("邮箱格式有误");
  expect(screen.getByRole("button", { name: "永久删除 1 个邮箱" })).toBeDisabled();
  await user.clear(input);
  await user.type(input, "MAIL0@example.com\n\nmail1@example.com\nmail0@example.com");
  await user.click(screen.getByRole("button", { name: "永久删除 2 个邮箱" }));
  await waitFor(() =>
    expect(submitted).toEqual({ emails: ["mail0@example.com", "mail1@example.com"] })
  );
  expect(parseDeleteInput(" a@example.com\r\nA@example.com ").emails).toEqual(["a@example.com"]);
});

it("failed batch stays open with input and does not report success", async () => {
  const user = userEvent.setup();
  tauri.onMethod("icloud.delete", () =>
    makeOperation({
      state: "failed",
      error: { code: "INTERNAL", message: "同步失败", retryable: false, details: null },
    })
  );
  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "删除 mail0@example.com" }));
  await user.click(screen.getByRole("button", { name: "永久删除 1 个邮箱" }));
  await waitFor(() =>
    expect(screen.getByRole("alert")).toHaveTextContent("删除结果尚未完全确认")
  );
  expect(screen.getByLabelText("待删除邮箱（每行一个）")).toHaveValue("mail0@example.com");
});

it("an IPC timeout does not claim the backend deletion has stopped", async () => {
  const user = userEvent.setup();
  tauri.onMethod("icloud.delete", () => {
    throw new Error("请求超时：icloud.delete");
  });
  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "删除 mail0@example.com" }));
  await user.click(screen.getByRole("button", { name: "永久删除 1 个邮箱" }));
  await waitFor(() => expect(screen.getByRole("alert")).toBeInTheDocument());
  expect(screen.getByRole("alert")).not.toHaveTextContent("已停止");
  expect(screen.getByRole("alert")).toHaveTextContent("同步");
  expect(screen.getByLabelText("待删除邮箱（每行一个）")).toHaveValue("mail0@example.com");
});

for (const status of ["not_logged_in", "needs_login"] as const) {
  it(`shows enabled defaults and a login reminder while ${status}, then clears it after sync`, async () => {
    const user = userEvent.setup();
    const config = {
      ...initial.config,
      enabled: true,
      mode: "until_limit" as const,
      batchSize: 5,
      intervalMinutes: 61,
    };
    const state = { ...initial, config, status, bound: status === "needs_login", nextRunAt: null };
    useKeeperStore.setState({ icloud: wrap(state) });
    await act(async () => {
      render(<IcloudPage />);
    });
    await openAccountTab(user, "默认 iCloud");
    expect(screen.getByRole("alert")).toHaveTextContent(
      "自动申请已开启，但 iCloud 尚未登录或登录已失效"
    );
    expect(screen.getByText(/^下次自动申请：/)).toHaveTextContent("等待登录");
    await user.click(screen.getByRole("button", { name: "申请设置" }));
    expect(screen.getByLabelText("申请模式")).toHaveValue("until_limit");
    expect(screen.getByLabelText("限额后等待（分钟）")).toHaveValue(61);
    expect(screen.getByLabelText("出口节点")).toHaveTextContent("直连(不走代理)");
    expect(screen.getByRole("switch", { name: "自动申请 · 持续申请" })).toBeChecked();
    await user.click(screen.getByRole("button", { name: "取消" }));
    const nextRunAt = "2026-10-23T12:01:00Z";
    act(() =>
      tauri.emitAgentEvent("icloud.changed", wrap({ ...state, bound: true, status: "idle", nextRunAt }))
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByText(/^下次自动申请：/)).toHaveTextContent(
      new Date(nextRunAt).toLocaleString()
    );
  });
}

it("copies selected emails across pages, one per line, without marking ordinary copies used", async () => {
  useKeeperStore.setState({
    icloud: wrap({
      ...initial,
      emails: Array.from({ length: 52 }, (_, index) => ({
        ...initial.emails[0]!,
        id: `id${index}`,
        email: `mail${index}@example.com`,
      })),
    }),
  });
  const user = userEvent.setup();
  const write = vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue();
  render(<IcloudPage />);
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  await user.click(screen.getByRole("button", { name: "下一页" }));
  await user.click(screen.getByRole("checkbox", { name: "选择 mail50@example.com" }));
  await user.click(screen.getByRole("button", { name: "复制选中" }));
  expect(write).toHaveBeenCalledWith("mail0@example.com\nmail50@example.com");
  expect(tauri.methodSequence()).not.toContain("icloud.updateLocal");
  write.mockRestore();
}, 15_000);

it("clipboard failure cannot mark emails used", async () => {
  const user = userEvent.setup();
  const write = vi
    .spyOn(navigator.clipboard, "writeText")
    .mockRejectedValue(new Error("clipboard unavailable"));
  render(<IcloudPage />);
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  await user.click(screen.getByRole("button", { name: "复制并标记已使用" }));
  await waitFor(() => expect(write).toHaveBeenCalled());
  expect(tauri.methodSequence()).not.toContain("icloud.updateLocal");
  expect(primary().emails[0]!.usage).toBe("unknown");
  write.mockRestore();
});

it("successful combined copy changes usage only and preserves cloud notes", async () => {
  const user = userEvent.setup();
  const write = vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue();
  render(<IcloudPage />);
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  await user.click(screen.getByRole("button", { name: "复制并标记已使用" }));
  await waitFor(() => expect(primary().emails[0]!.usage).toBe("used"));
  expect(primary().emails[0]!.cloudNote).toBe("云端备注");
  write.mockRestore();
});

it("stores fixed label, cloud note, interval and explicit continuous opt-in", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("icloud.saveConfig", params => {
    submitted = params;
    return wrap({ ...initial, config: params.config as IcloudAccountState["config"] });
  });
  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  await user.clear(screen.getByLabelText("固定标签 *"));
  expect(screen.getByRole("button", { name: "保存设置" })).toBeDisabled();
  await user.type(screen.getByLabelText("固定标签 *"), "购物");
  await user.type(screen.getByLabelText("固定 iCloud 备注"), "备用");
  await user.click(screen.getByRole("switch", { name: "自动申请 · 持续申请" }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(submitted).toEqual({
      accountId: "icloud_primary",
      config: { enabled: true, intervalMinutes: 15, label: "购物", note: "备用", networkMode: "direct" },
    })
  );
});

it("saves a five-address hourly batch and switches to until-limit without a fixed quantity", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("icloud.saveConfig", params => {
    submitted = params;
    return wrap({ ...initial, config: params.config as IcloudAccountState["config"] });
  });
  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  await user.selectOptions(screen.getByLabelText("申请模式"), "batch");
  expect(screen.getByLabelText("每轮申请数量")).toHaveValue(5);
  expect(screen.getByLabelText("轮次间隔（分钟）")).toHaveValue(60);
  await user.click(screen.getByRole("switch", { name: "自动申请 · 持续申请" }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(submitted).toMatchObject({
      accountId: "icloud_primary",
      config: { enabled: true, mode: "batch", batchSize: 5, intervalMinutes: 60 },
    })
  );
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  await user.selectOptions(screen.getByLabelText("申请模式"), "until_limit");
  expect(screen.queryByLabelText("每轮申请数量")).not.toBeInTheDocument();
  expect(screen.getByLabelText("限额后等待（分钟）")).toHaveValue(60);
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(submitted).toMatchObject({
      accountId: "icloud_primary",
      config: { enabled: true, mode: "until_limit", intervalMinutes: 60 },
    })
  );
});

it("live cooldown and pending creation appear without losing unsaved settings", async () => {
  const user = userEvent.setup();
  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  await user.clear(screen.getByLabelText("固定标签 *"));
  await user.type(screen.getByLabelText("固定标签 *"), "新标签");
  act(() =>
    tauri.emitAgentEvent(
      "icloud.changed",
      wrap({
        ...initial,
        status: "uncertain",
        pendingEmail: "pending@example.com",
        lastMessage: "结果待核对",
      })
    )
  );
  expect(screen.getByLabelText("固定标签 *")).toHaveValue("新标签");
  await user.click(screen.getByRole("button", { name: "取消" }));
  expect(screen.getByRole("button", { name: "申请 1 个" })).toBeDisabled();
  expect(screen.getByText(/待核对地址：/)).toBeInTheDocument();
  expect(screen.getByText("pending@example.com")).toBeInTheDocument();
});

it("runs one automatic round despite stale browser state and shows the rescheduled time", async () => {
  const user = userEvent.setup();
  await act(async () => {
    render(<IcloudPage />);
  });
  await openAccountTab(user, "默认 iCloud");
  const enabled = {
    ...initial,
    config: { ...initial.config, enabled: true, mode: "batch" as const, batchSize: 5, intervalMinutes: 60 },
  };
  act(() => tauri.emitAgentEvent("icloud.changed", wrap({ ...enabled, browserOpen: true, busy: true })));
  expect(screen.getByRole("button", { name: "立即执行一轮" })).toBeEnabled();
  const nextRunAt = "2026-10-22T12:00:00Z";
  tauri.onMethod("icloud.runNow", () => {
    tauri.emitAgentEvent(
      "icloud.changed",
      wrap({ ...enabled, nextRunAt, lastMessage: "本轮结束，已申请 5 个邮箱" })
    );
    return makeOperation({ kind: "icloud-runNow", state: "succeeded" });
  });
  await user.click(screen.getByRole("button", { name: "立即执行一轮" }));
  await waitFor(() => expect(tauri.methodSequence()).toContain("icloud.runNow"));
  expect(tauri.methodSequence()).not.toContain("icloud.create");
  expect(screen.getByText(/^下次自动申请：/)).toHaveTextContent(new Date(nextRunAt).toLocaleString());
  expect(screen.getByRole("status")).toHaveTextContent("本轮结束，已申请 5 个邮箱");
});

it("prevents overlapping automatic rounds while keeping stop available", async () => {
  const user = userEvent.setup();
  const enabled = { ...initial, config: { ...initial.config, enabled: true } };
  useKeeperStore.setState({ icloud: wrap(enabled) });
  tauri.onMethod("icloud.runNow", () => makeOperation({ kind: "icloud-runNow", state: "running" }));
  tauri.onMethod("icloud.stop", () => wrap(initial));
  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  await user.click(screen.getByRole("button", { name: "立即执行一轮" }));
  expect(screen.getByRole("button", { name: "立即执行一轮" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "停止自动申请" })).toBeEnabled();
  await user.click(screen.getByRole("button", { name: "停止自动申请" }));
  await waitFor(() => expect(primary().config.enabled).toBe(false));
  act(() =>
    tauri.emitAgentEvent(
      "operation.changed",
      makeOperation({ kind: "icloud-runNow", state: "succeeded" })
    )
  );
  await waitFor(() => expect(screen.getByRole("button", { name: "立即执行一轮" })).toBeEnabled());
  expect(tauri.methodSequence().filter(method => method === "icloud.runNow")).toHaveLength(1);
});

it("shows the backend reason when an automatic round cannot start", async () => {
  const user = userEvent.setup();
  const errorSpy = vi.spyOn(notify, "error");
  const error = {
    code: "VALIDATION_FAILED" as const,
    message: "请先保存设置并开启自动申请",
    retryable: false,
  };
  tauri.onMethod("icloud.runNow", () =>
    makeOperation({ kind: "icloud-runNow", state: "failed", error })
  );
  try {
    render(<IcloudPage />);
    await openAccountTab(user, "默认 iCloud");
    await user.click(screen.getByRole("button", { name: "立即执行一轮" }));
    await waitFor(() => expect(errorSpy).toHaveBeenCalledWith("立即执行一轮失败", error));
    expect(screen.getByRole("button", { name: "立即执行一轮" })).toBeEnabled();
  } finally {
    errorSpy.mockRestore();
  }
});

it("opening uses the operation channel and local note editing does not modify cloud fields", async () => {
  const user = userEvent.setup();
  tauri.onMethod("icloud.open", () => makeOperation({ state: "succeeded" }));
  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  await user.click(screen.getByRole("button", { name: "打开 iCloud / 登录" }));
  await waitFor(() => expect(tauri.methodSequence()).toContain("icloud.open"));
  await user.click(screen.getByRole("button", { name: "编辑 mail0@example.com 的本地备注" }));
  await user.type(screen.getByRole("textbox", { name: "本地备注" }), "已用于购物");
  await user.click(screen.getByRole("button", { name: "保存本地备注" }));
  await waitFor(() => expect(primary().emails[0]!.localNote).toBe("已用于购物"));
  expect(primary().emails[0]!.cloudNote).toBe("云端备注");
});

it("runs batch deletion in background without blocking modal, survives remount, and notifies on completion", async () => {
  const user = userEvent.setup();
  const infoSpy = vi.spyOn(notify, "info");
  const successSpy = vi.spyOn(notify, "success");
  const write = vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue();
  const runningOp = makeOperation({
    id: "op-bg-del",
    kind: "icloud-delete",
    resourceId: "icloud_batch_delete",
    state: "running",
    stage: "syncing",
    progress: 0,
    message: "正在同步列表，准备删除 2 个邮箱",
    result: {
      total: 2,
      processed: 0,
      count: 0,
      skipped: 0,
      currentAccountId: "icloud_primary",
      currentAccountName: "默认 iCloud",
      currentEmail: null,
      remainingEmails: ["mail0@example.com", "mail1@example.com"],
    },
  });
  tauri.onMethod("icloud.delete", () => runningOp);

  try {
    const view = render(<IcloudPage />);
    await user.click(screen.getByRole("button", { name: "选择当前页" }));
    await user.click(screen.getByRole("button", { name: "批量删除" }));
    await user.click(screen.getByRole("button", { name: "永久删除 2 个邮箱" }));

    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(infoSpy).toHaveBeenCalledWith("已转入后台批量删除", expect.stringContaining("2 个邮箱"));
    expect(screen.getByText("正在后台删除")).toBeInTheDocument();
    expect(screen.getByText("正在同步云端列表并准备后台批量删除…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "停止批量删除" })).toBeEnabled();

    act(() => {
      tauri.emitAgentEvent("operation.changed", {
        ...runningOp,
        stage: "deleting",
        progress: 0.5,
        message: "正在删除 2 / 2：mail1@example.com（已删 1，跳过 0）",
        result: {
          total: 2,
          processed: 1,
          count: 1,
          skipped: 0,
          currentAccountId: "icloud_primary",
          currentAccountName: "默认 iCloud",
          currentEmail: "mail1@example.com",
          remainingEmails: ["mail1@example.com"],
        },
      });
      tauri.emitAgentEvent(
        "icloud.changed",
        wrap({
          ...initial,
          status: "deleting",
          busy: true,
          emails: [initial.emails[1]!],
          lastMessage: "正在删除 2 / 2：mail1@example.com",
        })
      );
    });

    expect(screen.getByRole("progressbar", { name: "批量删除进度" })).toHaveAttribute(
      "aria-valuenow",
      "50"
    );
    expect(screen.getByText("删除进度 1 / 2（50%）")).toBeInTheDocument();
    expect(screen.getByText("已删 1 · 跳过 0")).toBeInTheDocument();
    expect(screen.getByText("账号：默认 iCloud")).toBeInTheDocument();
    expect(screen.getByText("当前：mail1@example.com")).toBeInTheDocument();

    // 后台删除期间仍可选中并复制其他邮箱
    await user.click(screen.getByRole("checkbox", { name: "选择 mail1@example.com" }));
    await user.click(screen.getByRole("button", { name: "复制选中" }));
    expect(write).toHaveBeenCalledWith("mail1@example.com");

    // 卸载再重新挂载，进度条与停止按钮仍完整保留
    view.unmount();
    const remounted = render(<IcloudPage />);
    expect(remounted.getByRole("progressbar", { name: "批量删除进度" })).toHaveAttribute(
      "aria-valuenow",
      "50"
    );
    expect(remounted.getByRole("button", { name: "停止批量删除" })).toBeEnabled();

    // 离开页面后后台完成，仍弹出完成通知
    remounted.unmount();
    act(() => {
      tauri.emitAgentEvent(
        "icloud.changed",
        wrap({
          ...initial,
          status: "idle",
          busy: false,
          emails: [],
          lastMessage: "删除完成：已删除 2 个，跳过 0 个（本地和云端均未找到）",
        })
      );
      tauri.emitAgentEvent("operation.changed", {
        ...runningOp,
        state: "succeeded",
        stage: "complete",
        progress: 1,
        message: "删除完成：已删除 2 个，跳过 0 个",
        result: { ok: true, count: 2, skipped: 0 },
      });
    });

    await waitFor(() =>
      expect(successSpy).toHaveBeenCalledWith(
        "iCloud 邮箱批量删除完成",
        "删除完成：已删除 2 个，跳过 0 个"
      )
    );
  } finally {
    infoSpy.mockRestore();
    successSpy.mockRestore();
    write.mockRestore();
  }
});

it("stops background batch deletion and offers one-click retry for remaining emails", async () => {
  const user = userEvent.setup();
  const runningOp = makeOperation({
    id: "op-bg-cancel",
    kind: "icloud-delete",
    resourceId: "icloud_batch_delete",
    state: "running",
    stage: "deleting",
    progress: 0.5,
    message: "正在删除 2 / 2：mail1@example.com",
    result: {
      total: 2,
      processed: 1,
      count: 1,
      skipped: 0,
      currentAccountId: "icloud_primary",
      currentAccountName: "默认 iCloud",
      currentEmail: "mail1@example.com",
      remainingEmails: ["mail1@example.com"],
    },
  });
  tauri.onMethod("icloud.delete", () => runningOp);
  tauri.onMethod("icloud.cancelDelete", () => {
    tauri.emitAgentEvent("operation.changed", {
      ...runningOp,
      stage: "cancelling",
      message: "正在停止批量删除（已处理 1 / 2），等待当前邮箱完成…",
    });
    return wrap({ ...initial, status: "deleting", busy: true, lastMessage: "正在停止批量删除" });
  });

  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "批量删除" }));
  const input = screen.getByLabelText("待删除邮箱（每行一个）");
  await user.click(input);
  await user.paste("mail0@example.com\nmail1@example.com");
  await user.click(screen.getByRole("button", { name: "永久删除 2 个邮箱" }));

  await waitFor(() => expect(screen.getByRole("button", { name: "停止批量删除" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "停止批量删除" }));
  expect(tauri.methodSequence()).toContain("icloud.cancelDelete");

  act(() => {
    tauri.emitAgentEvent(
      "icloud.changed",
      wrap({
        ...initial,
        status: "idle",
        busy: false,
        lastMessage: "已停止批量删除：已删除 1 个，跳过 0 个，剩余 1 个未处理",
      })
    );
    tauri.emitAgentEvent("operation.changed", {
      ...runningOp,
      state: "cancelled",
      stage: "cancelled",
      progress: 0.5,
      message: "已停止批量删除：已删除 1 个，跳过 0 个，剩余 1 个未处理",
      result: {
        ok: false,
        cancelled: true,
        total: 2,
        processed: 1,
        count: 1,
        skipped: 0,
        remainingEmails: ["mail1@example.com"],
      },
    });
  });

  const recovery = screen.getByRole("region", { name: "未完成的批量删除" });
  expect(recovery).toHaveTextContent("批量删除已停止：已删除 1 个，跳过 0 个，剩余 1 个未处理");
  await user.click(screen.getByRole("button", { name: "继续删除剩余 1 个" }));
  expect(screen.getByLabelText("待删除邮箱（每行一个）")).toHaveValue("mail1@example.com");
});

it("shows reconciliation status and lets user sync directly from the pending banner", async () => {
  const user = userEvent.setup();
  const uncertainState: IcloudAccountState = {
    ...initial,
    config: { ...initial.config, enabled: true, mode: "until_limit", intervalMinutes: 61 },
    status: "uncertain",
    pendingEmail: "shoals_worth_0q@icloud.com",
    cooldownUntil: null,
    nextRunAt: null,
    lastMessage: "上次创建结果待核对：shoals_worth_0q@icloud.com，请先同步列表",
  };
  useKeeperStore.setState({ icloud: wrap(uncertainState) });
  tauri.onMethod("icloud.sync", () => {
    const resolved: IcloudAccountState = {
      ...uncertainState,
      status: "idle",
      pendingEmail: null,
      cooldownUntil: null,
      nextRunAt: "2027-01-01T00:00:00Z",
      lastMessage:
        "已同步 2 个 iCloud 邮箱；云端未找到待核对地址 shoals_worth_0q@icloud.com，已清除待核对标记",
    };
    tauri.emitAgentEvent("icloud.changed", wrap(resolved));
    return makeOperation({ kind: "icloud-sync", state: "succeeded" });
  });

  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  expect(screen.getByText(/^下次自动申请：/)).toHaveTextContent("等待核对结果");
  expect(screen.getByText("shoals_worth_0q@icloud.com")).toBeInTheDocument();

  await user.click(screen.getByRole("button", { name: "同步列表核对" }));
  await waitFor(() => expect(tauri.methodSequence()).toContain("icloud.sync"));
  await waitFor(() => expect(screen.queryByText(/待核对地址：/)).not.toBeInTheDocument());
  expect(screen.getByRole("status")).toHaveTextContent("已清除待核对标记");
});

it("shows scheduled auto-reconcile time when uncertain state has nextRunAt", async () => {
  const user = userEvent.setup();
  const scheduledUncertain: IcloudAccountState = {
    ...initial,
    config: { ...initial.config, enabled: true, mode: "until_limit", intervalMinutes: 61 },
    status: "uncertain",
    pendingEmail: "senders-guesses1u@icloud.com",
    cooldownUntil: null,
    nextRunAt: "2027-01-01T00:05:00Z",
    lastMessage: "自动同步后尚未确认 senders-guesses1u@icloud.com，将自动重试核对，期间不会重复创建",
  };
  useKeeperStore.setState({ icloud: wrap(scheduledUncertain) });

  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  expect(screen.getByText(/^下次自动核对：/)).toBeInTheDocument();
  expect(screen.getByText(/自动同步核对，期间不会重复创建/)).toBeInTheDocument();
});

it("clearing batchSize falls back to inheriting global without sending an invalid zero", async () => {
  const user = userEvent.setup();
  let submitted: Record<string, unknown> | undefined;
  tauri.onMethod("icloud.saveConfig", params => {
    submitted = params;
    return wrap({ ...initial, config: params.config as IcloudAccountState["config"] });
  });
  render(<IcloudPage />);
  await openAccountTab(user, "默认 iCloud");
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  await user.selectOptions(screen.getByLabelText("申请模式"), "batch");
  await user.clear(screen.getByLabelText("每轮申请数量"));
  await user.selectOptions(screen.getByLabelText("申请模式"), "until_limit");
  await user.click(screen.getByRole("switch", { name: "自动申请 · 持续申请" }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(submitted).toEqual({
      accountId: "icloud_primary",
      config: {
        enabled: true,
        mode: "until_limit",
        intervalMinutes: 60,
        label: "G",
        note: "",
        networkMode: "direct",
      },
    })
  );
});

// -----------------------------------------------------------------------------
// Phase 4 多账号总览、分账号切换、账号增删改与跨账号批量删除测试
// -----------------------------------------------------------------------------

it("overview mode displays switcher tabs, cooldown badge, source account column and filters by account", async () => {
  const user = userEvent.setup();
  const second = makeSecondAccount({
    status: "cooldown",
    cooldownUntil: "2026-10-23T12:00:00Z",
  });
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), second) });

  render(<IcloudPage />);

  // 顶部账号切换栏包含总览 Tab（数量正确）、各账号 Tab 及状态角标
  const tablist = screen.getByRole("tablist", { name: "iCloud 账号切换栏" });
  const allTab = within(tablist).getByRole("tab", { name: /全部账号 \(2\)/ });
  expect(allTab).toHaveAttribute("aria-selected", "true");
  const secondTab = within(tablist).getByRole("tab", { name: /备用 iCloud/ });
  expect(secondTab).toHaveTextContent("冷却中");

  // 总表包含「来源账户」列并同时展示两个账号的邮箱
  const table = screen.getByRole("table");
  expect(within(table).getByRole("columnheader", { name: "来源账户" })).toBeInTheDocument();
  expect(within(table).getByText("mail0@example.com")).toBeInTheDocument();
  expect(within(table).getByText("second0@icloud.com")).toBeInTheDocument();

  const rowPrimary = within(table).getByText("mail0@example.com").closest("tr")!;
  const rowSecond = within(table).getByText("second0@icloud.com").closest("tr")!;
  expect(within(rowPrimary).getByText("默认 iCloud")).toBeInTheDocument();
  expect(within(rowSecond).getByText("备用 iCloud")).toBeInTheDocument();

  // 按来源账户筛选仅保留对应账号邮箱
  const accountSelect = screen.getByLabelText("来源账户筛选");
  await user.selectOptions(accountSelect, "icloud_second");
  expect(within(table).queryByText("mail0@example.com")).not.toBeInTheDocument();
  expect(within(table).getByText("second0@icloud.com")).toBeInTheDocument();
  expect(within(table).getByText("second1@icloud.com")).toBeInTheDocument();

  // 清除筛选后恢复全部账户数据
  await user.click(screen.getByRole("button", { name: "清除筛选" }));
  expect(within(table).getByText("mail0@example.com")).toBeInTheDocument();
  expect(within(table).getByText("second0@icloud.com")).toBeInTheDocument();
});

it("switching to a single account tab scopes table, settings, operations and history to that account", async () => {
  const user = userEvent.setup();
  const firstWithHistory: IcloudAccountState = {
    ...structuredClone(initial),
    history: [{ at: "2026-10-22T09:00:00Z", action: "sync", outcome: "ok", message: "主号同步记录" }],
  };
  const second = makeSecondAccount();
  useKeeperStore.setState({ icloud: wrap(firstWithHistory, second) });

  let savedParams: Record<string, unknown> | undefined;
  let syncParams: Record<string, unknown> | undefined;
  tauri.onMethod("icloud.saveConfig", params => {
    savedParams = params;
    const overview = useKeeperStore.getState().icloud!;
    return {
      accounts: overview.accounts.map(acc =>
        acc.accountId === params.accountId
          ? { ...acc, config: params.config as IcloudAccountState["config"] }
          : acc
      ),
    };
  });
  tauri.onMethod("icloud.sync", params => {
    syncParams = params;
    return makeOperation({ kind: "icloud-sync", state: "succeeded" });
  });

  render(<IcloudPage />);
  await openAccountTab(user, "备用 iCloud");

  // 单账号视图下隐藏「来源账户」列和下拉筛选，仅展示该账号数据与操作历史
  expect(screen.queryByLabelText("来源账户筛选")).not.toBeInTheDocument();
  const table = screen.getByRole("table");
  expect(within(table).queryByRole("columnheader", { name: "来源账户" })).not.toBeInTheDocument();
  expect(within(table).queryByText("mail0@example.com")).not.toBeInTheDocument();
  expect(within(table).getByText("second0@icloud.com")).toBeInTheDocument();
  expect(screen.getByText("备用号同步记录")).toBeInTheDocument();
  expect(screen.queryByText("主号同步记录")).not.toBeInTheDocument();

  // 打开申请设置并保存时携带正确的 accountId
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  expect(screen.getByLabelText("固定标签 *")).toHaveValue("Backup");
  await user.clear(screen.getByLabelText("固定标签 *"));
  await user.type(screen.getByLabelText("固定标签 *"), "BackupV2");
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(savedParams).toMatchObject({
      accountId: "icloud_second",
      config: { label: "BackupV2", mode: "batch", batchSize: 3, intervalMinutes: 60 },
    })
  );

  // 点击同步列表路由到对应 accountId
  await user.click(screen.getByRole("button", { name: "同步列表" }));
  await waitFor(() => expect(syncParams).toEqual({ accountId: "icloud_second" }));
});

it("overview account cards route quick actions (open, sync, runNow, settings) to the exact account", async () => {
  const user = userEvent.setup();
  const second = makeSecondAccount();
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), second) });

  const called: { method: string; params: Record<string, unknown> }[] = [];
  for (const method of ["icloud.open", "icloud.sync", "icloud.runNow"] as const) {
    tauri.onMethod(method, params => {
      called.push({ method, params });
      return makeOperation({ kind: method.replace(".", "-"), state: "succeeded" });
    });
  }
  tauri.onMethod("icloud.saveConfig", params => {
    called.push({ method: "icloud.saveConfig", params });
    const overview = useKeeperStore.getState().icloud!;
    return {
      accounts: overview.accounts.map(acc =>
        acc.accountId === params.accountId
          ? { ...acc, config: params.config as IcloudAccountState["config"] }
          : acc
      ),
    };
  });

  render(<IcloudPage />);
  const secondCard = screen.getByRole("region", { name: "备用 iCloud" });

  await user.click(within(secondCard).getByRole("button", { name: "打开登录" }));
  await user.click(within(secondCard).getByRole("button", { name: "同步" }));
  await user.click(within(secondCard).getByRole("button", { name: "立即执行" }));
  await user.click(within(secondCard).getByRole("button", { name: "设置" }));
  await user.clear(screen.getByLabelText("固定标签 *"));
  await user.type(screen.getByLabelText("固定标签 *"), "CardEdited");
  await user.click(screen.getByRole("button", { name: "保存设置" }));

  await waitFor(() => expect(called).toHaveLength(4));
  expect(called[0]).toEqual({ method: "icloud.open", params: { accountId: "icloud_second" } });
  expect(called[1]).toEqual({ method: "icloud.sync", params: { accountId: "icloud_second" } });
  expect(called[2]).toEqual({ method: "icloud.runNow", params: { accountId: "icloud_second" } });
  expect(called[3]).toMatchObject({
    method: "icloud.saveConfig",
    params: { accountId: "icloud_second", config: { label: "CardEdited" } },
  });
});

it("supports adding, renaming and removing accounts with purgeProfile option and tab fallback", async () => {
  const user = userEvent.setup();
  let addedParams: unknown;
  let renamedParams: unknown;
  let removedParams: unknown;

  tauri.onMethod("icloud.addAccount", params => {
    addedParams = params;
    const created = makeSecondAccount({
      accountId: "icloud_work01",
      displayName: String(params.displayName),
      profileRel: "icloud-profiles/icloud_work01",
      emails: [],
      history: [],
    });
    return created;
  });

  tauri.onMethod("icloud.renameAccount", params => {
    renamedParams = params;
    const overview = useKeeperStore.getState().icloud!;
    return {
      accounts: overview.accounts.map(acc =>
        acc.accountId === params.accountId
          ? { ...acc, displayName: String(params.displayName) }
          : acc
      ),
    };
  });

  tauri.onMethod("icloud.removeAccount", params => {
    removedParams = params;
    const overview = useKeeperStore.getState().icloud!;
    return {
      accounts: overview.accounts.filter(acc => acc.accountId !== params.accountId),
    };
  });

  render(<IcloudPage />);

  // 1. 添加新账号
  await user.click(screen.getByRole("button", { name: "添加账号" }));
  expect(screen.getByRole("button", { name: "确认添加" })).toBeDisabled();
  await user.type(screen.getByLabelText("账号名称 *"), "  工作 Apple ID  ");
  await user.click(screen.getByRole("button", { name: "确认添加" }));
  await waitFor(() => expect(addedParams).toEqual({ displayName: "工作 Apple ID" }));

  // 添加成功后自动切到新账号 Tab
  expect(screen.getByRole("tab", { name: /工作 Apple ID/ })).toHaveAttribute(
    "aria-selected",
    "true"
  );

  // 2. 重命名该账号
  await user.click(screen.getByRole("button", { name: "重命名" }));
  const renameInput = screen.getByLabelText("新账号名称 *");
  expect(renameInput).toHaveValue("工作 Apple ID");
  expect(screen.getByRole("button", { name: "保存名称" })).toBeDisabled();
  await user.clear(renameInput);
  await user.type(renameInput, "美区主号");
  await user.click(screen.getByRole("button", { name: "保存名称" }));
  await waitFor(() =>
    expect(renamedParams).toEqual({ accountId: "icloud_work01", displayName: "美区主号" })
  );
  expect(screen.getByRole("tab", { name: /美区主号/ })).toBeInTheDocument();

  // 3. 浏览器打开时禁止移除
  act(() => {
    const overview = useKeeperStore.getState().icloud!;
    tauri.emitAgentEvent("icloud.changed", {
      accounts: overview.accounts.map(acc =>
        acc.accountId === "icloud_work01" ? { ...acc, browserOpen: true } : acc
      ),
    });
  });
  expect(screen.getByRole("button", { name: "移除账号" })).toBeDisabled();

  // 关闭浏览器后可移除并选择清理 Profile，移除后回退到全部账号视图
  act(() => {
    const overview = useKeeperStore.getState().icloud!;
    tauri.emitAgentEvent("icloud.changed", {
      accounts: overview.accounts.map(acc =>
        acc.accountId === "icloud_work01" ? { ...acc, browserOpen: false } : acc
      ),
    });
  });
  await user.click(screen.getByRole("button", { name: "移除账号" }));
  await user.click(screen.getByRole("checkbox", { name: /同时清理磁盘 Chrome Profile 目录/ }));
  await user.click(screen.getByRole("button", { name: "确认移除" }));

  await waitFor(() =>
    expect(removedParams).toEqual({ accountId: "icloud_work01", purgeProfile: true })
  );
  expect(screen.queryByRole("tab", { name: /美区主号/ })).not.toBeInTheDocument();
  expect(screen.getByRole("tab", { name: /全部账号 \(1\)/ })).toHaveAttribute(
    "aria-selected",
    "true"
  );
});

it("isolates cross-account row selection by accountId:id and dispatches mixed local updates accurately", async () => {
  const user = userEvent.setup();
  const second = makeSecondAccount({
    emails: [
      {
        // 故意与主账号的 id0 相同，验证 `${accountId}:${id}` 选中键不会冲突
        id: "id0",
        email: "second0@icloud.com",
        label: "Backup",
        cloudNote: "备云",
        localNote: "",
        usage: "unknown",
        remoteState: "active",
        createdAt: "2026-10-22T09:00:00Z",
      },
    ],
  });
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), second) });

  const localCalls: Record<string, unknown>[] = [];
  const prevHandler = tauri.onMethod;
  prevHandler("icloud.updateLocal", params => {
    localCalls.push(params);
    const overview = useKeeperStore.getState().icloud!;
    const items = (params.items as { accountId: string; id: string }[]) ?? [];
    return {
      accounts: overview.accounts.map(acc => {
        const ids = items.filter(item => item.accountId === acc.accountId).map(item => item.id);
        if (!ids.length) return acc;
        return {
          ...acc,
          emails: acc.emails.map(row =>
            ids.includes(row.id)
              ? {
                  ...row,
                  ...(params.usage ? { usage: params.usage as typeof row.usage } : {}),
                  ...(params.localNote !== undefined
                    ? { localNote: params.localNote as string }
                    : {}),
                }
              : row
          ),
        };
      }),
    };
  });

  render(<IcloudPage />);

  // 仅勾选主账号的 id0 时，备用账号的同 id 行保持未勾选
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  expect(screen.getByRole("checkbox", { name: "选择 second0@icloud.com" })).not.toBeChecked();

  // 再勾选备用账号的 id0，跨账号批量标记已使用
  await user.click(screen.getByRole("checkbox", { name: "选择 second0@icloud.com" }));
  await user.click(screen.getByRole("button", { name: "标记已使用" }));

  await waitFor(() => expect(localCalls).toHaveLength(1));
  expect(localCalls[0]).toEqual({
    items: [
      { accountId: "icloud_primary", id: "id0" },
      { accountId: "icloud_second", id: "id0" },
    ],
    usage: "used",
  });

  // 仅编辑备用账号邮箱的本地备注，不影响主账号同 id 邮箱
  await user.click(screen.getByRole("button", { name: "编辑 second0@icloud.com 的本地备注" }));
  await user.type(screen.getByRole("textbox", { name: "本地备注" }), "仅备用备注");
  await user.click(screen.getByRole("button", { name: "保存本地备注" }));

  await waitFor(() => expect(localCalls).toHaveLength(2));
  expect(localCalls[1]).toEqual({
    items: [{ accountId: "icloud_second", id: "id0" }],
    localNote: "仅备用备注",
  });
  const latest = useKeeperStore.getState().icloud!.accounts;
  expect(latest[0]!.emails[0]!.localNote).toBe("");
  expect(latest[1]!.emails[0]!.localNote).toBe("仅备用备注");
  expect(emailRowKey("icloud_primary", "id0")).toBe("icloud_primary:id0");
});

it("previews cross-account ownership via planDelete, submits mixed deletion, and shows account name in progress", async () => {
  const user = userEvent.setup();
  const second = makeSecondAccount();
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), second) });

  const planCalls: unknown[] = [];
  let deleteSubmitted: unknown;
  tauri.onMethod("icloud.planDelete", params => {
    planCalls.push(params);
    const accounts = useKeeperStore.getState().icloud?.accounts ?? [];
    return buildLocalDeletePlan(accounts, (params.emails as string[]) ?? []) satisfies IcloudDeletePlan;
  });

  const runningOp = makeOperation({
    id: "op-multi-del",
    kind: "icloud-delete",
    resourceId: "icloud_batch_delete",
    state: "running",
    stage: "deleting",
    progress: 0.33,
    message: "正在删除账号「备用 iCloud」中的 second0@icloud.com",
    result: {
      total: 3,
      processed: 1,
      count: 1,
      skipped: 0,
      currentAccountId: "icloud_second",
      currentAccountName: "备用 iCloud",
      currentEmail: "second0@icloud.com",
      remainingEmails: ["second0@icloud.com", "ghost@icloud.com"],
    },
  });
  tauri.onMethod("icloud.delete", params => {
    deleteSubmitted = params;
    return runningOp;
  });

  render(<IcloudPage />);

  // 跨账号勾选 2 个邮箱并打开批量删除弹窗
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  await user.click(screen.getByRole("checkbox", { name: "选择 second0@icloud.com" }));
  await user.click(screen.getByRole("button", { name: "批量删除" }));

  // 立即展示两个账号的归属预览并调用 planDelete
  const preview = screen.getByRole("region", { name: "删除归属预览" });
  expect(preview).toHaveTextContent("归属预览（共 2 个）");
  expect(preview).toHaveTextContent("默认 iCloud");
  expect(preview).toHaveTextContent("备用 iCloud");
  await waitFor(() =>
    expect(planCalls).toContainEqual({ emails: ["second0@icloud.com", "mail0@example.com"] })
  );

  // 追加一个未命中本地缓存的邮箱，展示未命中数量和 syncUnmatched 选项
  const textarea = screen.getByLabelText("待删除邮箱（每行一个）");
  await user.click(textarea);
  await user.paste("\nghost@icloud.com");

  expect(preview).toHaveTextContent("归属预览（共 3 个）");
  expect(preview).toHaveTextContent("未命中本地缓存");
  expect(preview).toHaveTextContent("1 个");
  const syncCheckbox = screen.getByRole("checkbox", {
    name: /对未命中本地缓存的 1 个邮箱/,
  });
  expect(syncCheckbox).toBeChecked();

  // 取消勾选自动同步未命中后提交，验证透传 syncUnmatched: false
  await user.click(syncCheckbox);
  await user.click(screen.getByRole("button", { name: "永久删除 3 个邮箱" }));

  await waitFor(() =>
    expect(deleteSubmitted).toEqual({
      emails: ["second0@icloud.com", "mail0@example.com", "ghost@icloud.com"],
      syncUnmatched: false,
    })
  );

  // 后台删除进度条展示当前正在处理的账号名与邮箱，切到任意单账号 Tab 依然可见
  expect(screen.getByText("账号：备用 iCloud")).toBeInTheDocument();
  expect(screen.getByText("当前：second0@icloud.com")).toBeInTheDocument();
  expect(screen.getByText("删除进度 1 / 3（33%）")).toBeInTheDocument();

  await openAccountTab(user, "默认 iCloud");
  expect(screen.getByText("账号：备用 iCloud")).toBeInTheDocument();
  expect(screen.getByText("当前：second0@icloud.com")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "停止批量删除" })).toBeEnabled();
});

it("buildLocalDeletePlan prefers non-missing owner over missing owner and preserves unmatched emails", () => {
  const accA: IcloudAccountState = {
    ...structuredClone(initial),
    emails: [
      { ...initial.emails[0]!, email: "dup@icloud.com", remoteState: "missing" },
      { ...initial.emails[1]!, email: "only-a@icloud.com", remoteState: "active" },
    ],
  };
  const accB = makeSecondAccount({
    emails: [
      { ...initial.emails[0]!, id: "b-dup", email: "dup@icloud.com", remoteState: "active" },
    ],
  });

  const plan = buildLocalDeletePlan([accA, accB], [
    "dup@icloud.com",
    "only-a@icloud.com",
    "unknown@icloud.com",
  ]);
  expect(plan).toEqual({
    total: 3,
    groups: [
      { accountId: "icloud_primary", displayName: "默认 iCloud", emails: ["only-a@icloud.com"] },
      { accountId: "icloud_second", displayName: "备用 iCloud", emails: ["dup@icloud.com"] },
    ],
    unmatched: ["unknown@icloud.com"],
  });
});

it("disables remove confirmation live if target account opens browser while dialog is open", async () => {
  const user = userEvent.setup();
  const second = makeSecondAccount();
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), second) });
  render(<IcloudPage />);

  const secondCard = screen.getByRole("region", { name: "备用 iCloud" });
  await user.click(within(secondCard).getByRole("button", { name: "移除" }));
  expect(screen.getByRole("button", { name: "确认移除" })).toBeEnabled();

  act(() => {
    tauri.emitAgentEvent(
      "icloud.changed",
      wrap(structuredClone(initial), { ...second, browserOpen: true })
    );
  });

  expect(screen.getByRole("button", { name: "确认移除" })).toBeDisabled();
  expect(screen.getByRole("alert")).toHaveTextContent(
    "该账号当前正在执行任务或浏览器处于打开状态"
  );
});

it("refreshes delete ownership preview immediately when icloud.changed adds a previously unmatched email", async () => {
  const user = userEvent.setup();
  const second = makeSecondAccount();
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), second) });
  let planCallCount = 0;
  tauri.onMethod("icloud.planDelete", params => {
    planCallCount += 1;
    const accounts = useKeeperStore.getState().icloud?.accounts ?? [];
    return buildLocalDeletePlan(accounts, (params.emails as string[]) ?? []);
  });

  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "批量删除" }));
  const input = screen.getByLabelText("待删除邮箱（每行一个）");
  await user.click(input);
  await user.paste("newly-synced@icloud.com");

  const preview = screen.getByRole("region", { name: "删除归属预览" });
  expect(preview).toHaveTextContent("未命中本地缓存");
  await waitFor(() => expect(planCallCount).toBeGreaterThanOrEqual(1));
  const beforeCalls = planCallCount;

  // 后台同步在备用账号中发现了该邮箱
  act(() => {
    tauri.emitAgentEvent(
      "icloud.changed",
      wrap(structuredClone(initial), {
        ...second,
        emails: [
          ...second.emails,
          {
            id: "b-new",
            email: "newly-synced@icloud.com",
            label: "Backup",
            cloudNote: "",
            localNote: "",
            usage: "unused",
            remoteState: "active",
            createdAt: "2026-10-22T11:00:00Z",
          },
        ],
      })
    );
  });

  expect(preview).toHaveTextContent("备用 iCloud");
  expect(preview).not.toHaveTextContent("未命中本地缓存");
  await waitFor(() => expect(planCallCount).toBeGreaterThan(beforeCalls));
});

it("renders empty state when no accounts exist and opens add-account dialog from CTA", async () => {
  const user = userEvent.setup();
  useKeeperStore.setState({ icloud: { accounts: [] } });
  render(<IcloudPage />);

  expect(screen.getByRole("tab", { name: /全部账号 \(0\)/ })).toBeInTheDocument();
  expect(screen.getByText("尚未添加 iCloud 账号")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "批量删除" })).toBeDisabled();

  await user.click(screen.getByRole("button", { name: "添加第一个 iCloud 账号" }));
  expect(screen.getByRole("dialog")).toBeInTheDocument();
  expect(screen.getByLabelText("账号名称 *")).toBeInTheDocument();
});

it("clears deleting and running tab badges immediately when delete operation reaches terminal state before icloud.changed", () => {
  useKeeperStore.setState({
    icloud: wrap({ ...structuredClone(initial), status: "deleting", busy: true }),
    operations: [
      makeOperation({
        id: "op-del-done",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "succeeded",
        stage: "complete",
        progress: 1,
        message: "删除完成",
      }),
    ],
  });

  render(<IcloudPage />);
  const primaryTab = screen.getByRole("tab", { name: /默认 iCloud/ });
  expect(primaryTab).not.toHaveTextContent("删除中");
  expect(primaryTab).not.toHaveTextContent("运行中");
});

it("recovery banner surfaces uncertain accounts with optional sync buttons while allowing direct retry", async () => {
  const user = userEvent.setup();
  let syncSubmitted: unknown;
  tauri.onMethod("icloud.sync", params => {
    syncSubmitted = params;
    return makeOperation({ kind: "icloud-sync", state: "succeeded" });
  });

  const secondUncertain = makeSecondAccount({
    status: "uncertain",
    pendingEmail: "check-me@icloud.com",
  });
  useKeeperStore.setState({
    icloud: wrap(structuredClone(initial), secondUncertain),
    operations: [
      makeOperation({
        id: "op-del-cancelled",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "cancelled",
        stage: "cancelled",
        progress: 0.5,
        message: "已停止批量删除",
        result: {
          total: 2,
          processed: 1,
          count: 1,
          skipped: 0,
          remainingEmails: ["second0@icloud.com"],
        },
      }),
    ],
  });

  render(<IcloudPage />);
  const recovery = screen.getByRole("region", { name: "未完成的批量删除" });
  expect(recovery).toHaveTextContent("备用 iCloud");
  expect(recovery).toHaveTextContent("自动先同步核对");
  const retryBtn = within(recovery).getByRole("button", { name: "继续删除剩余 1 个" });
  expect(retryBtn).toBeEnabled();

  await user.click(within(recovery).getByRole("button", { name: "同步 备用 iCloud" }));
  await waitFor(() => expect(syncSubmitted).toEqual({ accountId: "icloud_second" }));
});

it("clears selected rows immediately when marking usage removes them from the active filter", async () => {
  const user = userEvent.setup();
  const unusedState: IcloudAccountState = {
    ...structuredClone(initial),
    emails: [
      { ...initial.emails[0]!, usage: "unused" },
      { ...initial.emails[1]!, usage: "used" },
    ],
  };
  useKeeperStore.setState({ icloud: wrap(unusedState) });
  render(<IcloudPage />);

  await user.click(screen.getByRole("button", { name: /未使用 \(1\)/ }));
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  expect(screen.getByRole("button", { name: "复制选中" })).toBeEnabled();

  await user.click(screen.getByRole("button", { name: "标记已使用" }));
  await waitFor(() =>
    expect(screen.queryByRole("checkbox", { name: "选择 mail0@example.com" })).not.toBeInTheDocument()
  );
  // 不可见条目不得残留在已选集合中
  expect(screen.getByRole("button", { name: "复制选中" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "清空选择" })).toBeDisabled();
});

it("keeps per-account runNow disabled across remount while operation is still running in store", async () => {
  const user = userEvent.setup();
  useKeeperStore.setState({
    icloud: wrap(structuredClone(initial), makeSecondAccount()),
    operations: [
      makeOperation({
        id: "op-run-second",
        kind: "icloud-runNow",
        resourceId: "icloud_second",
        state: "running",
        message: "正在立即执行一轮 iCloud 自动申请（备用 iCloud）",
      }),
    ],
  });

  render(<IcloudPage />);
  // 总览视图下：备用 iCloud 的立即执行被禁用，而默认 iCloud 仍可执行
  const primaryCard = screen.getByRole("region", { name: "默认 iCloud" });
  const secondCard = screen.getByRole("region", { name: "备用 iCloud" });
  expect(within(primaryCard).getByRole("button", { name: "立即执行" })).toBeEnabled();
  expect(within(secondCard).getByRole("button", { name: "立即执行" })).toBeDisabled();

  // 切入备用 iCloud 单账号视图同样保持运行状态提示与防重入保护
  await openAccountTab(user, "备用 iCloud");
  expect(screen.getByRole("button", { name: "立即执行一轮" })).toBeDisabled();
  expect(screen.getByText("正在立即执行本轮申请任务…")).toBeInTheDocument();
});

it("buildLocalDeletePlan normalizes uppercase/whitespace and deduplicates input emails", () => {
  const plan = buildLocalDeletePlan([structuredClone(initial)], [
    "  MAIL0@Example.COM ",
    "mail0@example.com",
    " GHOST@ICLOUD.COM ",
  ]);
  expect(plan).toEqual({
    total: 2,
    groups: [
      { accountId: "icloud_primary", displayName: "默认 iCloud", emails: ["mail0@example.com"] },
    ],
    unmatched: ["ghost@icloud.com"],
  });
});

it("supports ArrowRight and ArrowLeft keyboard navigation with focus management on account tabs", async () => {
  const user = userEvent.setup();
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), makeSecondAccount()) });
  render(<IcloudPage />);

  const allTab = screen.getByRole("tab", { name: /全部账号 \(2\)/ });
  const primaryTab = screen.getByRole("tab", { name: /默认 iCloud/ });
  const secondTab = screen.getByRole("tab", { name: /备用 iCloud/ });

  allTab.focus();
  await user.keyboard("{ArrowRight}");
  expect(primaryTab).toHaveAttribute("aria-selected", "true");
  expect(primaryTab).toHaveFocus();

  await user.keyboard("{ArrowRight}");
  expect(secondTab).toHaveAttribute("aria-selected", "true");
  expect(secondTab).toHaveFocus();

  await user.keyboard("{Home}");
  expect(allTab).toHaveAttribute("aria-selected", "true");
  expect(allTab).toHaveFocus();
});

it("supports adding an international icloud.com account while defaulting to icloud.com.cn", async () => {
  const user = userEvent.setup();
  const addCalls: unknown[] = [];
  const primary = structuredClone(initial);
  useKeeperStore.setState({ icloud: wrap(primary) });
  tauri.onMethod("icloud.addAccount", params => {
    addCalls.push(params);
    const p = params as { displayName: string; site?: "cn" | "global" };
    const created: IcloudAccountState = {
      ...structuredClone(initial),
      accountId: "icloud_us_01",
      displayName: p.displayName,
      sortOrder: 1,
      profileRel: "icloud/icloud_us_01",
      bound: false,
      status: "not_logged_in",
      config: { ...structuredClone(initial.config), site: p.site ?? "cn" },
      emails: [],
      history: [],
    };
    return created;
  });

  render(<IcloudPage />);

  // 默认国区账号在总览卡片中展示 icloud.com.cn
  const primaryCard = screen.getByRole("region", { name: "默认 iCloud" });
  expect(within(primaryCard).getByText(/icloud\.com\.cn/)).toBeInTheDocument();
  expect(within(primaryCard).queryByText("icloud.com")).not.toBeInTheDocument();

  // 打开添加账号弹窗，默认选中 cn，切换为 global 后提交
  await user.click(screen.getByRole("button", { name: "添加账号" }));
  const addDialog = screen.getByRole("dialog");
  const siteSelect = within(addDialog).getByLabelText("访问站点") as HTMLSelectElement;
  expect(siteSelect.value).toBe("cn");

  await user.type(within(addDialog).getByLabelText("账号名称 *"), "美区主力");
  await user.selectOptions(siteSelect, "global");
  await user.click(within(addDialog).getByRole("button", { name: "确认添加" }));

  await waitFor(() =>
    expect(addCalls).toEqual([{ displayName: "美区主力", site: "global" }])
  );
  // 添加完成后自动切到新账号视图，显示 icloud.com 徽标与域名
  expect(screen.getByRole("tab", { name: /美区主力/ })).toHaveAttribute("aria-selected", "true");
  expect(screen.getByText("icloud.com")).toBeInTheDocument();

  // 切回总览视图，国际号卡片带 icloud.com 徽标，国区号保持 icloud.com.cn
  await user.click(screen.getByRole("tab", { name: /全部账号 \(2\)/ }));
  const usCard = screen.getByRole("region", { name: "美区主力" });
  expect(within(usCard).getByText("icloud.com")).toBeInTheDocument();
  expect(within(usCard).getByText(/直连 · icloud\.com/)).toBeInTheDocument();
});

it("binds a searchable node on creation, shows the account route and explicitly clears it", async () => {
  const user = userEvent.setup();
  const node = {
    id: "custom_hk", name: "香港 01", enabled: true, missing: false, type: "http",
    server: "hk.example.org", port: 8080, localPort: null, latencyMs: null,
    latencyOk: null, latencyMessage: null, latencyTestedAt: null,
  };
  useKeeperStore.setState(state => ({
    proxies: { ...state.proxies, nodes: [node, { ...node, id: "off", name: "停用", enabled: false }] },
  }));
  const added = vi.fn(params => makeSecondAccount({
    displayName: params.displayName,
    config: { ...initial.config, proxyId: params.proxyId },
  }));
  tauri.onMethod("icloud.addAccount", added);
  const saved = vi.fn(params => wrap(initial, makeSecondAccount({ config: params.config })));
  tauri.onMethod("icloud.saveConfig", saved);
  render(<IcloudPage />);
  await user.click(screen.getByRole("button", { name: "添加账号" }));
  await user.type(screen.getByLabelText("账号名称 *"), "香港账号");
  expect(screen.getByText("直连跟随系统网络配置。")).toBeVisible();
  await user.click(screen.getByLabelText("出口节点"));
  expect(screen.queryByRole("option", { name: /停用/ })).not.toBeInTheDocument();
  await user.type(screen.getByLabelText("搜索选择出口节点"), "hk.example");
  await user.click(screen.getByRole("option", { name: /香港 01/ }));
  const proxies = useKeeperStore.getState().proxies;
  act(() => useKeeperStore.setState({ proxies: { ...proxies, nodes: [] } }));
  expect(screen.getByRole("button", { name: "确认添加" })).toBeDisabled();
  act(() => useKeeperStore.setState({ proxies }));
  await user.click(screen.getByRole("button", { name: "确认添加" }));
  await waitFor(() => expect(added.mock.calls[0]?.[0]).toEqual({
    displayName: "香港账号", proxyId: node.id,
  }));
  expect(screen.getByText(/自定义 · 香港 01/)).toBeInTheDocument();

  await user.click(screen.getByRole("button", { name: "申请设置" }));
  expect(screen.getByLabelText("出口节点")).toHaveTextContent("自定义 · 香港 01");
  await user.click(screen.getByLabelText("出口节点"));
  await user.click(screen.getByRole("option", { name: "直连(不走代理)" }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() => expect(saved.mock.calls[0]?.[0]).toMatchObject({
    accountId: "icloud_second", config: { proxyId: null, networkMode: "direct" },
  }));
  await user.click(screen.getByRole("button", { name: "申请设置" }));
  await user.click(screen.getByLabelText("出口节点"));
  await user.click(screen.getByRole("option", { name: /香港 01/ }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));
  await waitFor(() => expect(saved.mock.calls[1]?.[0]).toMatchObject({
    accountId: "icloud_second", config: { proxyId: node.id },
  }));
  expect(primary().config.proxyId).toBeUndefined();
});

it("keeps a missing binding visible until a new route is selected", async () => {
  const user = userEvent.setup();
  useKeeperStore.setState({ icloud: wrap({
    ...initial, config: { ...initial.config, proxyId: "missing" },
  }) });
  render(<IcloudPage />);
  expect(screen.getByText(/原节点已丢失/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "设置" }));
  expect(screen.getByLabelText("出口节点")).toHaveTextContent("原节点已丢失");
  expect(screen.getByText(/不会自动改为直连/)).toBeInTheDocument();
  await user.click(screen.getByLabelText("出口节点"));
  await user.click(screen.getByRole("option", { name: "跟随网络配置" }));
  expect(screen.queryByText(/不会自动改为直连/)).not.toBeInTheDocument();
});

it("allows switching account site in settings and disables site selector when browser is open", async () => {
  const user = userEvent.setup();
  const savedCalls: unknown[] = [];
  const accClosed = structuredClone(initial);
  const accOpen = { ...makeSecondAccount(), browserOpen: true };
  useKeeperStore.setState({ icloud: wrap(accClosed, accOpen) });

  tauri.onMethod("icloud.saveConfig", params => {
    savedCalls.push(params);
    const p = params as { accountId: string; config: IcloudAccountState["config"] };
    const nextAccounts = (useKeeperStore.getState().icloud?.accounts ?? []).map(a =>
      a.accountId === p.accountId ? { ...a, config: p.config } : a
    );
    return { accounts: nextAccounts };
  });

  render(<IcloudPage />);

  // 浏览器关闭的账号可切换访问站点为 global 并保存
  const primaryCard = screen.getByRole("region", { name: "默认 iCloud" });
  await user.click(within(primaryCard).getByRole("button", { name: "设置" }));
  const cfgDialog = screen.getByRole("dialog");
  const siteSelect = within(cfgDialog).getByLabelText("访问站点") as HTMLSelectElement;
  expect(siteSelect).toBeEnabled();
  expect(siteSelect.value).toBe("cn");

  await user.selectOptions(siteSelect, "global");
  await user.click(within(cfgDialog).getByRole("button", { name: "保存设置" }));

  await waitFor(() =>
    expect(savedCalls).toEqual([
      {
        accountId: "icloud_primary",
        config: {
          enabled: false,
          intervalMinutes: 15,
          label: "G",
          note: "",
          networkMode: "direct",
          site: "global",
        },
      },
    ])
  );

  // 浏览器打开的账号在设置弹窗中禁用访问站点与出口节点切换并给出可见提示
  const secondCard = screen.getByRole("region", { name: "备用 iCloud" });
  await user.click(within(secondCard).getByRole("button", { name: "设置" }));
  const openDialog = screen.getByRole("dialog");
  expect(within(openDialog).getByLabelText("访问站点")).toBeDisabled();
  expect(within(openDialog).getByLabelText("出口节点")).toBeDisabled();
  expect(within(openDialog).getByLabelText("出口节点")).toHaveTextContent("系统代理");
  expect(
    within(openDialog).getByText(/专用浏览器当前已打开，如需修改「出口节点」或「访问站点」/)
  ).toBeInTheDocument();
});

it("omits the unchanged proxy and auto-detected site when editing a label with the browser open", async () => {
  const user = userEvent.setup();
  const savedCalls: unknown[] = [];
  const acc: IcloudAccountState = {
    ...structuredClone(initial),
    browserOpen: true,
    config: { ...structuredClone(initial.config), site: "cn", proxyId: "node-a" },
  };
  useKeeperStore.setState({ icloud: wrap(acc) });

  tauri.onMethod("icloud.saveConfig", params => {
    savedCalls.push(params);
    const p = params as { accountId: string; config: IcloudAccountState["config"] };
    const current = useKeeperStore.getState().icloud?.accounts ?? [];
    return {
      accounts: current.map(item =>
        item.accountId === p.accountId
          ? { ...item, config: { ...item.config, ...p.config } }
          : item
      ),
    };
  });

  render(<IcloudPage />);

  await user.click(screen.getByRole("button", { name: "设置" }));
  const dialog = screen.getByRole("dialog");
  const labelInput = within(dialog).getByLabelText("固定标签 *") as HTMLInputElement;
  const siteSelect = within(dialog).getByLabelText("访问站点") as HTMLSelectElement;
  expect(siteSelect.value).toBe("cn");

  // 用户在浏览器开启状态下仅修改固定标签
  await user.clear(labelInput);
  await user.type(labelInput, "美区标签");

  // 期间后台登录/同步自动将站点识别校准为 global
  act(() => {
    useKeeperStore.setState({
      icloud: wrap({
        ...acc,
        config: { ...acc.config, site: "global" },
      }),
    });
  });

  // 站点下拉实时同步为 global，同时保留用户未保存的固定标签输入
  expect(siteSelect.value).toBe("global");
  expect(labelInput.value).toBe("美区标签");

  // 仅修改标签时不提交 site 或 proxyId，避免覆盖自动识别的站点或触发代理刷新。
  await user.click(within(dialog).getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(savedCalls).toEqual([
      {
        accountId: "icloud_primary",
        config: {
          enabled: false,
          intervalMinutes: 15,
          label: "美区标签",
          note: "",
          networkMode: "direct",
        },
      },
    ])
  );
  expect(primary().config).toMatchObject({ site: "global", proxyId: "node-a" });
});

it("allows delete confirmation in modal with auto-reconcile notice when target account has pending state", async () => {
  const user = userEvent.setup();
  let deleteSubmitted: unknown;
  tauri.onMethod("icloud.delete", params => {
    deleteSubmitted = params;
    return makeOperation({ kind: "icloud-delete", state: "running" });
  });

  const secondPending = makeSecondAccount({
    status: "uncertain",
    pendingEmail: "pending-check@icloud.com",
  });
  useKeeperStore.setState({ icloud: wrap(structuredClone(initial), secondPending) });

  render(<IcloudPage />);

  // 在总览同时勾选空闲账号 A 与待核对账号 B 的邮箱
  await user.click(screen.getByRole("checkbox", { name: "选择 mail0@example.com" }));
  await user.click(screen.getByRole("checkbox", { name: "选择 second0@icloud.com" }));
  await user.click(screen.getByRole("button", { name: "批量删除" }));

  const dialog = screen.getByRole("dialog");
  expect(
    within(dialog).getByText(/账号「备用 iCloud」有待核对记录，开始删除时将自动先同步列表核对，无需手动同步。/)
  ).toBeInTheDocument();
  const confirmBtn = within(dialog).getByRole("button", { name: "永久删除 2 个邮箱" });
  expect(confirmBtn).toBeEnabled();

  await user.click(confirmBtn);
  await waitFor(() =>
    expect(deleteSubmitted).toEqual({
      emails: ["second0@icloud.com", "mail0@example.com"],
    })
  );
});

it("supports up to 5000 emails in parseDeleteInput and renders parallel multi-account progress", () => {
  const emails5000 = Array.from({ length: 5000 }, (_, i) => `u${i}@icloud.com`).join("\n");
  const parsed5000 = parseDeleteInput(emails5000);
  expect(parsed5000.error).toBe("");
  expect(parsed5000.emails).toHaveLength(5000);

  const emails5001 = `${emails5000}\nextra@icloud.com`;
  const parsed5001 = parseDeleteInput(emails5001);
  expect(parsed5001.error).toBe("单次最多删除 5000 个邮箱");

  const second = makeSecondAccount();
  useKeeperStore.setState({
    icloud: wrap(structuredClone(initial), second),
    operations: [
      makeOperation({
        id: "op-parallel-del",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "running",
        stage: "deleting",
        progress: 0.4,
        message: "并行处理 2 个账号",
        result: {
          total: 10,
          processed: 3,
          count: 3,
          skipped: 0,
          failed: 1,
          remainingCount: 7,
          activeAccounts: [
            {
              accountId: "icloud_primary",
              displayName: "默认 iCloud",
              stage: "deleting",
              total: 5,
              processed: 2,
              count: 2,
              skipped: 0,
              failed: 0,
              currentEmail: "mail0@example.com",
            },
            {
              accountId: "icloud_second",
              displayName: "备用 iCloud",
              stage: "deleting",
              total: 5,
              processed: 1,
              count: 1,
              skipped: 0,
              failed: 1,
              currentEmail: "second0@icloud.com",
            },
          ],
        },
      }),
    ],
  });

  render(<IcloudPage />);
  expect(screen.getByText("并行 2 个账号")).toBeInTheDocument();
  expect(screen.getByText("默认 iCloud、备用 iCloud")).toBeInTheDocument();
  expect(screen.getByText("删除进度 4 / 10（40%）")).toBeInTheDocument();
  expect(screen.getByText("已删 3 · 跳过 0 · 失败 1")).toBeInTheDocument();
  expect(screen.getByRole("tab", { name: /默认 iCloud/ })).toHaveTextContent("删除中");
  expect(screen.getByRole("tab", { name: /备用 iCloud/ })).toHaveTextContent("删除中");
});

it("recovery banner preserves operation error message alongside auto-reconcile notice", () => {
  const secondUncertain = makeSecondAccount({
    status: "uncertain",
    pendingEmail: "check-me@icloud.com",
  });
  useKeeperStore.setState({
    icloud: wrap(structuredClone(initial), secondUncertain),
    operations: [
      makeOperation({
        id: "op-del-failed-with-error",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "failed",
        stage: "failed",
        progress: 0.5,
        message: "备用 iCloud 登录已失效",
        error: { code: "INTERNAL", message: "备用 iCloud 登录已失效", retryable: true },
        result: {
          total: 2,
          processed: 1,
          count: 1,
          skipped: 0,
          failed: 1,
          remainingEmails: ["second0@icloud.com"],
        },
      }),
    ],
  });

  render(<IcloudPage />);
  const recovery = screen.getByRole("region", { name: "未完成的批量删除" });
  expect(recovery).toHaveTextContent("备用 iCloud 登录已失效");
  expect(recovery).toHaveTextContent("自动先同步核对");
  expect(within(recovery).getByRole("button", { name: "继续删除剩余 1 个" })).toBeEnabled();
});

it("does not block recovery delete when an unrelated account is pending", async () => {
  const user = userEvent.setup();
  const secondPending = makeSecondAccount({
    status: "uncertain",
    pendingEmail: "unrelated-pending@icloud.com",
  });
  useKeeperStore.setState({
    icloud: wrap(structuredClone(initial), secondPending),
    operations: [
      makeOperation({
        id: "op-del-cancelled-a-only",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "cancelled",
        stage: "cancelled",
        progress: 0.5,
        message: "已停止批量删除",
        result: {
          total: 2,
          processed: 1,
          count: 1,
          skipped: 0,
          currentAccountId: "icloud_primary",
          remainingEmails: ["mail0@example.com"],
        },
      }),
    ],
  });

  render(<IcloudPage />);
  const recovery = screen.getByRole("region", { name: "未完成的批量删除" });
  // 剩余邮箱仅属于空闲的默认 iCloud，无关的备用 iCloud 待核对不应阻断恢复
  expect(within(recovery).queryByText(/备用 iCloud/)).not.toBeInTheDocument();
  const retryBtn = within(recovery).getByRole("button", { name: "继续删除剩余 1 个" });
  expect(retryBtn).toBeEnabled();

  await user.click(retryBtn);
  const dialog = screen.getByRole("dialog");
  expect(within(dialog).getByRole("button", { name: "永久删除 1 个邮箱" })).toBeEnabled();
});

it("renders cooldown auto-resume banner and tab badges when batch delete enters cooldown", async () => {
  const user = userEvent.setup();
  let cancelCalled = 0;
  tauri.onMethod("icloud.cancelDelete", () => {
    cancelCalled += 1;
    return useKeeperStore.getState().icloud;
  });

  const retryIso = "2026-12-15T18:30:00.000Z";
  const primaryCooling: IcloudAccountState = {
    ...structuredClone(initial),
    status: "cooldown",
    busy: true,
    cooldownUntil: retryIso,
  };
  const secondCooling = makeSecondAccount({
    status: "cooldown",
    busy: true,
    cooldownUntil: retryIso,
  });

  useKeeperStore.setState({
    icloud: wrap(primaryCooling, secondCooling),
    operations: [
      makeOperation({
        id: "op-del-cooldown-all",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "running",
        stage: "cooldown",
        progress: 0.9,
        message: "2 个账号均触发限流，已进入冷却等待，冷却结束后将自动继续删除剩余 113 个邮箱",
        result: {
          total: 1313,
          processed: 1200,
          count: 1200,
          skipped: 0,
          failed: 0,
          remainingCount: 113,
          retryAt: retryIso,
          activeAccounts: [
            {
              accountId: "icloud_primary",
              displayName: "默认 iCloud",
              stage: "cooldown",
              total: 650,
              processed: 600,
              count: 600,
              skipped: 0,
              failed: 0,
              currentEmail: null,
              retryAt: retryIso,
            },
            {
              accountId: "icloud_second",
              displayName: "备用 iCloud",
              stage: "cooldown",
              total: 663,
              processed: 600,
              count: 600,
              skipped: 0,
              failed: 0,
              currentEmail: null,
              retryAt: retryIso,
            },
          ],
        },
      }),
    ],
  });

  render(<IcloudPage />);
  expect(screen.getByText("冷却等待续删")).toBeInTheDocument();
  expect(
    screen.getByText("已触发 Apple 频率限流，冷却结束后将自动继续删除剩余邮箱…")
  ).toBeInTheDocument();
  expect(screen.getByText(/预计 .* 自动继续/)).toBeInTheDocument();
  expect(screen.getByText("冷却等待 2 个账号")).toBeInTheDocument();

  // 即使 worker 持有 busy 锁，处于冷却等待的账号标签仍应展示「冷却中」而非「删除中/运行中」
  expect(screen.getByRole("tab", { name: /默认 iCloud/ })).toHaveTextContent("冷却中");
  expect(screen.getByRole("tab", { name: /备用 iCloud/ })).toHaveTextContent("冷却中");

  const stopBtn = screen.getByRole("button", { name: "停止批量删除" });
  expect(stopBtn).toBeEnabled();
  await user.click(stopBtn);
  await waitFor(() => expect(cancelCalled).toBe(1));
});

it("renders mixed deleting and cooldown counts while some accounts keep deleting", () => {
  const retryIso = "2026-12-15T18:45:00.000Z";
  const primaryCooling: IcloudAccountState = {
    ...structuredClone(initial),
    status: "cooldown",
    busy: true,
    cooldownUntil: retryIso,
  };
  const secondDeleting = makeSecondAccount({
    status: "deleting",
    busy: true,
  });

  useKeeperStore.setState({
    icloud: wrap(primaryCooling, secondDeleting),
    operations: [
      makeOperation({
        id: "op-del-mixed",
        kind: "icloud-delete",
        resourceId: "icloud_batch_delete",
        state: "running",
        stage: "deleting",
        progress: 0.5,
        message: "账号「默认 iCloud」已进入冷却等待（1 个账号仍在删除，1 个冷却中）",
        result: {
          total: 20,
          processed: 10,
          count: 10,
          skipped: 0,
          failed: 0,
          remainingCount: 10,
          retryAt: retryIso,
          activeAccounts: [
            {
              accountId: "icloud_primary",
              displayName: "默认 iCloud",
              stage: "cooldown",
              total: 10,
              processed: 5,
              count: 5,
              skipped: 0,
              failed: 0,
              currentEmail: null,
              retryAt: retryIso,
            },
            {
              accountId: "icloud_second",
              displayName: "备用 iCloud",
              stage: "deleting",
              total: 10,
              processed: 5,
              count: 5,
              skipped: 0,
              failed: 0,
              currentEmail: "second0@icloud.com",
              retryAt: null,
            },
          ],
        },
      }),
    ],
  });

  render(<IcloudPage />);
  expect(screen.getByText("正在后台删除")).toBeInTheDocument();
  expect(screen.getByText("删除中 1 个")).toBeInTheDocument();
  expect(screen.getByText("冷却等待 1 个")).toBeInTheDocument();
  expect(screen.getByRole("tab", { name: /默认 iCloud/ })).toHaveTextContent("冷却中");
  expect(screen.getByRole("tab", { name: /备用 iCloud/ })).toHaveTextContent("删除中");
});

// -----------------------------------------------------------------------------
// 全局配置、单账号邮箱上限与布局按钮归位测试
// -----------------------------------------------------------------------------

it("keeps global actions in page header and consolidates single-account actions inside account panel", async () => {
  const user = userEvent.setup();
  useKeeperStore.setState({
    icloud: {
      accounts: [structuredClone(initial), makeSecondAccount()],
      globalConfig: {
        mode: "batch",
        batchSize: 5,
        intervalMinutes: 60,
        maxEmailCount: 750,
      },
    },
  });

  render(<IcloudPage />);

  // 全局顶栏固定提供刷新状态、全局配置、添加账号；账号切换栏不再混放添加账号
  const header = screen.getByRole("heading", { name: "iCloud 隐私邮箱" }).parentElement!.parentElement!;
  expect(within(header).getByRole("button", { name: "刷新状态" })).toBeInTheDocument();
  expect(within(header).getByRole("button", { name: "全局配置" })).toBeInTheDocument();
  expect(within(header).getByRole("button", { name: "添加账号" })).toBeInTheDocument();

  const tablist = screen.getByRole("tablist", { name: "iCloud 账号切换栏" });
  expect(within(tablist.parentElement!).queryByRole("button", { name: "添加账号" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "查看或修改全局申请配置" })).toHaveTextContent(
    "全局默认：每轮 5 个 · 间隔 60 分钟 · 上限 750 个"
  );

  // 切入单账号视图：全局顶栏仍只放全局按钮，单账号操作统一收拢在单账号面板工具栏内
  await openAccountTab(user, "默认 iCloud");
  expect(within(header).getByRole("button", { name: "全局配置" })).toBeInTheDocument();
  expect(within(header).getByRole("button", { name: "添加账号" })).toBeInTheDocument();
  expect(within(header).queryByRole("button", { name: "申请 1 个" })).not.toBeInTheDocument();
  expect(within(header).queryByRole("button", { name: "同步列表" })).not.toBeInTheDocument();

  const accountPanel = screen.getByRole("region", { name: "账号详情：默认 iCloud" });
  const toolbar = within(accountPanel).getByRole("toolbar", { name: "单账号操作栏" });
  expect(within(toolbar).getByRole("button", { name: "打开 iCloud / 登录" })).toBeInTheDocument();
  expect(within(toolbar).getByRole("button", { name: "关闭浏览器" })).toBeInTheDocument();
  expect(within(toolbar).getByRole("button", { name: "同步列表" })).toBeInTheDocument();
  expect(within(toolbar).getByRole("button", { name: "申请设置" })).toBeInTheDocument();
  expect(within(toolbar).getByRole("button", { name: "申请 1 个" })).toBeInTheDocument();
  expect(within(toolbar).getByRole("button", { name: "立即执行一轮" })).toBeInTheDocument();
});

it("saves global config and supports applying global defaults to all accounts with confirmation", async () => {
  const user = userEvent.setup();
  const calls: Record<string, unknown>[] = [];
  useKeeperStore.setState({
    icloud: {
      accounts: [
        {
          ...structuredClone(initial),
          config: {
            ...structuredClone(initial.config),
            mode: "single",
            batchSize: 5,
            intervalMinutes: 15,
            maxEmailCount: null,
            overrides: { mode: "single", intervalMinutes: 15 },
          },
        },
      ],
      globalConfig: {
        mode: "until_limit",
        batchSize: 5,
        intervalMinutes: 61,
        maxEmailCount: null,
      },
    },
  });

  tauri.onMethod("icloud.saveGlobalConfig", params => {
    calls.push(params);
    const overview = useKeeperStore.getState().icloud!;
    const nextGlobal = params.config as NonNullable<IcloudOverviewState["globalConfig"]>;
    return {
      accounts: overview.accounts.map(acc =>
        params.applyToAllAccounts
          ? {
              ...acc,
              config: {
                ...acc.config,
                mode: nextGlobal.mode,
                batchSize: nextGlobal.batchSize,
                intervalMinutes: nextGlobal.intervalMinutes,
                maxEmailCount: nextGlobal.maxEmailCount,
                overrides: {},
              },
            }
          : acc
      ),
      globalConfig: nextGlobal,
    };
  });

  render(<IcloudPage />);

  // 1. 打开全局配置并保存
  await user.click(screen.getByRole("button", { name: "全局配置" }));
  const dialog = screen.getByRole("dialog");
  await user.selectOptions(within(dialog).getByLabelText("默认申请模式"), "batch");
  const batchInput = within(dialog).getByLabelText("默认每轮申请数量");
  await user.clear(batchInput);
  await user.type(batchInput, "4");
  const intervalInput = within(dialog).getByLabelText("默认轮次间隔（分钟）");
  await user.clear(intervalInput);
  await user.type(intervalInput, "45");
  const capInput = within(dialog).getByLabelText("默认单账号邮箱上限");
  await user.type(capInput, "750");
  await user.click(within(dialog).getByRole("button", { name: "保存全局配置" }));

  await waitFor(() =>
    expect(calls[0]).toEqual({
      config: {
        mode: "batch",
        batchSize: 4,
        intervalMinutes: 45,
        maxEmailCount: 750,
      },
      applyToAllAccounts: false,
    })
  );

  // 2. 再次打开并选择「保存并应用到全部账号」，需经过二次确认
  await user.click(screen.getByRole("button", { name: "全局配置" }));
  await user.click(screen.getByRole("button", { name: "保存并应用到全部账号" }));
  const confirm = screen.getByRole("alertdialog");
  expect(confirm).toHaveTextContent("将全部 1 个账号");
  await user.click(within(confirm).getByRole("button", { name: "确认应用到全部账号" }));

  await waitFor(() =>
    expect(calls[1]).toEqual({
      config: {
        mode: "batch",
        batchSize: 4,
        intervalMinutes: 45,
        maxEmailCount: 750,
      },
      applyToAllAccounts: true,
    })
  );
  expect(primary().config.overrides).toEqual({});
  expect(primary().config.maxEmailCount).toBe(750);
});

it("supports field-level global inheritance, custom cap override, unlimited override (0) and resetting to global", async () => {
  const user = userEvent.setup();
  const savedCalls: Record<string, unknown>[] = [];
  const inheritingAccount: IcloudAccountState = {
    ...structuredClone(initial),
    config: {
      enabled: true,
      mode: "batch",
      batchSize: 5,
      intervalMinutes: 60,
      maxEmailCount: 750,
      overrides: {},
      label: "G",
      note: "",
      networkMode: "direct",
      site: "cn",
    },
  };
  useKeeperStore.setState({
    icloud: {
      accounts: [inheritingAccount],
      globalConfig: {
        mode: "batch",
        batchSize: 5,
        intervalMinutes: 60,
        maxEmailCount: 750,
      },
    },
  });

  tauri.onMethod("icloud.saveConfig", params => {
    savedCalls.push(params);
    const p = params as { accountId: string; config: Record<string, unknown> };
    const overview = useKeeperStore.getState().icloud!;
    const global = overview.globalConfig!;
    return {
      ...overview,
      accounts: overview.accounts.map(acc => {
        if (acc.accountId !== p.accountId) return acc;
        const prevOv = acc.config.overrides ?? {};
        const nextOv = { ...prevOv };
        if ("maxEmailCount" in p.config) {
          if (p.config.maxEmailCount === null) delete nextOv.maxEmailCount;
          else nextOv.maxEmailCount = p.config.maxEmailCount as number;
        }
        const effectiveMax =
          nextOv.maxEmailCount === undefined
            ? global.maxEmailCount
            : nextOv.maxEmailCount === 0
            ? null
            : nextOv.maxEmailCount;
        return {
          ...acc,
          config: {
            ...acc.config,
            maxEmailCount: effectiveMax,
            overrides: nextOv,
          },
        };
      }),
    };
  });

  render(<IcloudPage />);
  expect(screen.getByText("沿用全局")).toBeInTheDocument();

  // 1. 仅单独覆盖单账号邮箱上限为 500，其余字段保持沿用全局（不发送 mode/batchSize/intervalMinutes）
  await user.click(screen.getByRole("button", { name: "设置" }));
  const dialog = screen.getByRole("dialog");
  expect(within(dialog).getByLabelText("申请模式")).toHaveValue("__global__");
  await user.type(within(dialog).getByLabelText("单账号邮箱上限"), "500");
  await user.click(within(dialog).getByRole("button", { name: "保存设置" }));

  await waitFor(() =>
    expect(savedCalls[0]).toEqual({
      accountId: "icloud_primary",
      config: {
        enabled: true,
        maxEmailCount: 500,
        label: "G",
        note: "",
        networkMode: "direct",
      },
    })
  );
  expect(screen.getByText("单独策略")).toBeInTheDocument();

  // 2. 全部恢复沿用全局：发送 maxEmailCount: null 清除覆盖
  await user.click(screen.getByRole("button", { name: "设置" }));
  await user.click(screen.getByRole("button", { name: "全部恢复沿用全局" }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));

  await waitFor(() =>
    expect(savedCalls[1]).toEqual({
      accountId: "icloud_primary",
      config: {
        enabled: true,
        maxEmailCount: null,
        label: "G",
        note: "",
        networkMode: "direct",
      },
    })
  );
  expect(screen.getByText("沿用全局")).toBeInTheDocument();

  // 3. 在全局设有 750 上限时，点击「设为不限制」提交 maxEmailCount: 0
  await user.click(screen.getByRole("button", { name: "设置" }));
  await user.click(screen.getByRole("button", { name: "设为不限制" }));
  await user.click(screen.getByRole("button", { name: "保存设置" }));

  await waitFor(() =>
    expect(savedCalls[2]).toEqual({
      accountId: "icloud_primary",
      config: {
        enabled: true,
        maxEmailCount: 0,
        label: "G",
        note: "",
        networkMode: "direct",
      },
    })
  );
});

it("displays cap_reached badge, cloud quota progress and disables create/runNow when cap is reached", async () => {
  const user = userEvent.setup();
  const cappedAccount: IcloudAccountState = {
    ...structuredClone(initial),
    status: "cap_reached",
    nextRunAt: null,
    config: {
      enabled: true,
      mode: "batch",
      batchSize: 5,
      intervalMinutes: 60,
      maxEmailCount: 2,
      overrides: {},
      label: "G",
      note: "",
      networkMode: "direct",
      site: "cn",
    },
    emails: [
      ...structuredClone(initial.emails),
      {
        id: "missing-1",
        email: "missing@example.com",
        label: "G",
        cloudNote: "",
        localNote: "",
        usage: "used",
        remoteState: "missing",
        createdAt: "2026-10-21T09:00:00Z",
      },
    ],
  };
  useKeeperStore.setState({
    icloud: {
      accounts: [cappedAccount],
      globalConfig: {
        mode: "batch",
        batchSize: 5,
        intervalMinutes: 60,
        maxEmailCount: 2,
      },
    },
  });

  render(<IcloudPage />);

  // 总览标签与卡片均展示已达上限与云端现存 2 / 2（missing 不计入）
  expect(screen.getByRole("tab", { name: /默认 iCloud/ })).toHaveTextContent("已达上限");
  const card = screen.getByRole("region", { name: "默认 iCloud" });
  expect(within(card).getByText("云端 2 / 2")).toBeInTheDocument();
  expect(within(card).getByText("下次自动申请：已达上限（暂不排期）")).toBeInTheDocument();
  expect(within(card).getByRole("button", { name: "立即执行" })).toBeDisabled();
  expect(within(card).getByRole("button", { name: "同步" })).toBeEnabled();

  // 切入单账号视图：禁用申请 1 个与立即执行一轮，显示上限提示横幅，同步与批量删除仍可用
  await openAccountTab(user, "默认 iCloud");
  expect(screen.getByRole("button", { name: "申请 1 个" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "立即执行一轮" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "同步列表" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "批量删除" })).toBeEnabled();
  expect(screen.getByRole("progressbar", { name: "单账号邮箱上限进度" })).toHaveAttribute(
    "aria-valuenow",
    "100"
  );
  expect(
    screen.getByText(/当前云端已有 2 个邮箱，已达到单账号邮箱上限（2 个），自动申请已暂停/)
  ).toBeInTheDocument();
});

it("clears hidden batchSize validation errors when switching mode away from batch in both dialogs", async () => {
  const user = userEvent.setup();
  const globalCalls: Record<string, unknown>[] = [];
  const accountCalls: Record<string, unknown>[] = [];

  const inheritingAcc: IcloudAccountState = {
    ...structuredClone(initial),
    config: {
      enabled: true,
      mode: "until_limit",
      batchSize: 5,
      intervalMinutes: 61,
      maxEmailCount: null,
      overrides: {},
      label: "G",
      note: "",
      networkMode: "direct",
      site: "cn",
    },
  };
  useKeeperStore.setState({
    icloud: {
      accounts: [inheritingAcc],
      globalConfig: {
        mode: "until_limit",
        batchSize: 5,
        intervalMinutes: 61,
        maxEmailCount: null,
      },
    },
  });

  tauri.onMethod("icloud.saveGlobalConfig", params => {
    globalCalls.push(params);
    const overview = useKeeperStore.getState().icloud!;
    return {
      ...overview,
      globalConfig: params.config as NonNullable<IcloudOverviewState["globalConfig"]>,
    };
  });
  tauri.onMethod("icloud.saveConfig", params => {
    accountCalls.push(params);
    return useKeeperStore.getState().icloud!;
  });

  render(<IcloudPage />);

  // 1. 全局配置弹窗：切到 batch 输入非法 9 后再切回 until_limit，应自动清除隐藏字段报错并允许保存
  await user.click(screen.getByRole("button", { name: "全局配置" }));
  const globalDialog = screen.getByRole("dialog");
  await user.selectOptions(within(globalDialog).getByLabelText("默认申请模式"), "batch");
  const gBatch = within(globalDialog).getByLabelText("默认每轮申请数量");
  await user.clear(gBatch);
  await user.type(gBatch, "9");
  expect(within(globalDialog).getByRole("alert")).toHaveTextContent("每轮申请数量需为 1 到 5");
  expect(within(globalDialog).getByRole("button", { name: "保存全局配置" })).toBeDisabled();

  await user.selectOptions(within(globalDialog).getByLabelText("默认申请模式"), "until_limit");
  expect(within(globalDialog).queryByRole("alert")).not.toBeInTheDocument();
  await user.click(within(globalDialog).getByRole("button", { name: "保存全局配置" }));
  await waitFor(() =>
    expect(globalCalls[0]).toEqual({
      config: {
        mode: "until_limit",
        batchSize: 5,
        intervalMinutes: 61,
        maxEmailCount: null,
      },
      applyToAllAccounts: false,
    })
  );

  // 2. 单账号配置弹窗：切到 batch 输入非法 9 后切回 single，不应死锁保存按钮
  await user.click(screen.getByRole("button", { name: "设置" }));
  const accDialog = screen.getByRole("dialog");
  await user.selectOptions(within(accDialog).getByLabelText("申请模式"), "batch");
  const aBatch = within(accDialog).getByLabelText("每轮申请数量");
  await user.type(aBatch, "9");
  expect(within(accDialog).getByRole("alert")).toHaveTextContent("每轮申请数量需为 1 到 5");
  expect(within(accDialog).getByRole("button", { name: "保存设置" })).toBeDisabled();

  await user.selectOptions(within(accDialog).getByLabelText("申请模式"), "single");
  expect(within(accDialog).queryByRole("alert")).not.toBeInTheDocument();
  await user.click(within(accDialog).getByRole("button", { name: "保存设置" }));
  await waitFor(() =>
    expect(accountCalls[0]).toEqual({
      accountId: "icloud_primary",
      config: {
        enabled: true,
        mode: "single",
        label: "G",
        note: "",
        networkMode: "direct",
      },
    })
  );
});

it("prioritizes needs_login over cached cap and adapts cap copy when auto-apply is disabled", async () => {
  const user = userEvent.setup();
  const needsLoginAtCap: IcloudAccountState = {
    ...structuredClone(initial),
    status: "needs_login",
    nextRunAt: null,
    config: {
      enabled: true,
      mode: "batch",
      batchSize: 5,
      intervalMinutes: 60,
      maxEmailCount: 2,
      overrides: {},
      label: "G",
      note: "",
      networkMode: "direct",
      site: "cn",
    },
  };
  const disabledAtCap = makeSecondAccount({
    status: "cap_reached",
    nextRunAt: null,
    config: {
      enabled: false,
      mode: "batch",
      batchSize: 5,
      intervalMinutes: 60,
      maxEmailCount: 2,
      overrides: {},
      label: "Backup",
      note: "",
      networkMode: "direct",
      site: "cn",
    },
  });
  useKeeperStore.setState({
    icloud: {
      accounts: [needsLoginAtCap, disabledAtCap],
      globalConfig: {
        mode: "batch",
        batchSize: 5,
        intervalMinutes: 60,
        maxEmailCount: 2,
      },
    },
  });

  render(<IcloudPage />);

  // 1. needs_login 账号即使本地缓存已达上限 2，仍优先展示等待登录与需登录角标
  expect(screen.getByRole("tab", { name: /默认 iCloud/ })).toHaveTextContent("需登录");
  const loginCard = screen.getByRole("region", { name: "默认 iCloud" });
  expect(within(loginCard).getByText("下次自动申请：等待登录")).toBeInTheDocument();
  await openAccountTab(user, "默认 iCloud");
  expect(screen.getByRole("alert")).toHaveTextContent("iCloud 尚未登录或登录已失效");
  expect(screen.queryByText(/自动申请已暂停/)).not.toBeInTheDocument();

  // 2. enabled=false 的已达上限账号展示“未开启（已达上限）”与非自动恢复文案
  await openAccountTab(user, "备用 iCloud");
  expect(screen.getByText("下次自动申请：未开启（已达上限）")).toBeInTheDocument();
  expect(
    screen.getByText(/已达到单账号邮箱上限（2 个），已停止继续申请。删除部分邮箱使其低于上限或调高上限后可继续申请。/)
  ).toBeInTheDocument();
});
