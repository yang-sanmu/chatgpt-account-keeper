// 测试用的 Tauri 桩与事件泵。
//
// 这套测试的价值全在于「用 Agent 的真实 payload 驱动真实 store」，所以这里不桩 store，
// 只桩最外层的两个 Tauri 入口（invoke / listen）。事件从这里泵进去，断言看 store 的状态
// 或渲染结果 —— 中间的窄化、合并、筛选逻辑全部真实执行。

import { vi } from "vitest";
import type { Account, Operation } from "@/ipc/types";

export interface InvokeCall {
  command: string;
  args: Record<string, unknown> | undefined;
}

type InvokeHandler = (
  command: string,
  args: Record<string, unknown> | undefined
) => unknown;

interface TauriHarness {
  /// 所有 invoke 调用的时间顺序记录。批量操作的串行性靠它判定。
  calls: InvokeCall[];
  /// 覆盖某个 command 的返回值。返回 Promise 会被 await。
  onInvoke: (command: string, handler: (args: Record<string, unknown> | undefined) => unknown) => void;
  /// 让某个 command 拒绝。
  failInvoke: (command: string, error: unknown) => void;
  /// 按 agent_call 的 method 覆盖返回值。
  onMethod: (method: string, handler: (params: Record<string, unknown>) => unknown) => void;
  failMethod: (method: string, error: unknown) => void;
  emitBootstrap: (payload: unknown) => void;
  emitAgentEvent: (name: string, payload: unknown) => void;
  emitConnection: (payload: unknown) => void;
  emitUpdate: (payload: unknown) => void;
  emitTrayAction: (action: string) => void;
  emitCloseRequested: () => void;
  emitExitProgress: (payload: unknown) => void;
  reset: () => void;
  /// 只保留 method 名的调用序列，便于断言顺序。
  methodSequence: () => string[];
}

const listeners = new Map<string, ((event: { payload: unknown }) => void)[]>();
const commandHandlers = new Map<string, InvokeHandler>();
const methodHandlers = new Map<
  string,
  (params: Record<string, unknown>) => unknown
>();
const calls: InvokeCall[] = [];

function emit(event: string, payload: unknown): void {
  for (const handler of listeners.get(event) ?? []) {
    handler({ payload });
  }
}

const CORE_COMMAND_TO_METHOD: Record<
  string,
  {
    method: string;
    toParams: (args: Record<string, unknown> | undefined) => Record<string, unknown>;
  }
> = {
  core_list_accounts: { method: "accounts.list", toParams: () => ({}) },
  core_create_account: {
    method: "accounts.create",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_update_account: {
    method: "accounts.update",
    toParams: (args) => ({ id: args?.id, patch: args?.patch }),
  },
  core_remove_account: {
    method: "accounts.remove",
    toParams: (args) => (args?.input ?? { id: args?.id }) as Record<string, unknown>,
  },
  core_list_groups: { method: "groups.list", toParams: () => ({}) },
  core_create_group: {
    method: "groups.create",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_update_group: {
    method: "groups.update",
    toParams: (args) => ({ id: args?.id, patch: args?.patch }),
  },
  core_remove_group: {
    method: "groups.remove",
    toParams: (args) => ({ id: args?.id }),
  },
  core_get_settings: { method: "settings.get", toParams: () => ({}) },
  core_update_settings: {
    method: "settings.update",
    toParams: (args) => ({ patch: args?.patch }),
  },
  core_accounts_set_credentials: {
    method: "accounts.setCredentials",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_accounts_read_access_tokens: {
    method: "accounts.readAccessTokens",
    toParams: (args) => ({ ids: args?.ids }),
  },
  core_accounts_check_plans: {
    method: "accounts.checkPlans",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_accounts_check_promos: {
    method: "accounts.checkPromos",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_network_get_capabilities: { method: "network.getCapabilities", toParams: () => ({}) },
  core_network_get_config: { method: "network.getConfig", toParams: () => ({}) },
  core_network_update_config: {
    method: "network.updateConfig",
    toParams: (args) => (args?.config ?? {}) as Record<string, unknown>,
  },
  core_proxies_get_state: { method: "proxies.getState", toParams: () => ({}) },
  core_proxies_import_subscription: {
    method: "proxies.importSubscription",
    toParams: (args) => ({ url: args?.url }),
  },
  core_proxies_add_subscriptions: {
    method: "proxies.addSubscriptions",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_proxies_update_subscription: {
    method: "proxies.updateSubscription",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_proxies_refresh_subscriptions: {
    method: "proxies.refreshSubscriptions",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_proxies_remove_subscription: {
    method: "proxies.removeSubscription",
    toParams: (args) => ({ id: args?.id }),
  },
  core_proxies_refresh_subscription: { method: "proxies.refreshSubscription", toParams: () => ({}) },
  core_proxies_import_custom: {
    method: "proxies.importCustom",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_proxies_preview_custom_config: {
    method: "proxies.previewCustomConfig",
    toParams: (args) => ({ input: args?.input }),
  },
  core_proxies_get_custom: {
    method: "proxies.getCustom",
    toParams: (args) => ({ id: args?.id }),
  },
  core_proxies_get_custom_config: {
    method: "proxies.getCustomConfig",
    toParams: (args) => ({ id: args?.id }),
  },
  core_proxies_save_custom: {
    method: "proxies.saveCustom",
    toParams: (args) => (args?.params ?? {}) as Record<string, unknown>,
  },
  core_proxies_save_custom_config: {
    method: "proxies.saveCustomConfig",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_proxies_rename_custom: {
    method: "proxies.renameCustom",
    toParams: (args) => ({ id: args?.id, name: args?.name }),
  },
  core_proxies_rename_node: {
    method: "proxies.renameNode",
    toParams: (args) => ({ id: args?.id, name: args?.name }),
  },
  core_proxies_remove_custom: {
    method: "proxies.removeCustom",
    toParams: (args) => ({ id: args?.id }),
  },
  core_proxies_set_runtime_directory: {
    method: "proxies.setRuntimeDirectory",
    toParams: (args) => ({ directory: args?.directory }),
  },
  core_proxies_set_node_enabled: {
    method: "proxies.setNodeEnabled",
    toParams: (args) => ({ id: args?.id, enabled: args?.enabled }),
  },
  core_proxies_set_node_direct_outbound: {
    method: "proxies.setNodeDirectOutbound",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_proxies_test_node: {
    method: "proxies.testNode",
    toParams: (args) => ({ id: args?.id }),
  },
  core_proxies_test_all: {
    method: "proxies.testAll",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_mail_get_settings: { method: "mail.getSettings", toParams: () => ({}) },
  core_mail_update_settings: {
    method: "mail.updateSettings",
    toParams: (args) => (args?.patch ?? {}) as Record<string, unknown>,
  },
  core_mail_test_connection: {
    method: "mail.testConnection",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_browser_runs_list: { method: "browserRuns.list", toParams: () => ({}) },
  core_browser_runs_close: {
    method: "browserRuns.close",
    toParams: (args) => ({ browserRunId: args?.browserRunId }),
  },
  core_browser_list_open_pages: { method: "browser.listOpenPages", toParams: () => ({}) },
  core_browser_open_page: {
    method: "browser.openPage",
    toParams: (args) => ({
      accountId: args?.accountId,
      ...(args?.url != null ? { url: args.url } : {}),
    }),
  },
  core_browser_close_page: {
    method: "browser.closePage",
    toParams: (args) => ({ accountId: args?.accountId }),
  },
  core_accounts_get_status: {
    method: "accounts.getStatus",
    toParams: (args) => ({ id: args?.id }),
  },
  core_accounts_refresh_status: {
    method: "accounts.refreshStatus",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_accounts_inspect: {
    method: "accounts.inspect",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_environments_get: {
    method: "environments.get",
    toParams: (args) => ({ accountId: args?.accountId }),
  },
  core_environments_update: {
    method: "environments.update",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_environments_reset: {
    method: "environments.reset",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_list: { method: "temporaryWindows.list", toParams: () => ({}) },
  core_temporary_windows_save: {
    method: "temporaryWindows.save",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_open: {
    method: "temporaryWindows.open",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_close: {
    method: "temporaryWindows.close",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_remove: {
    method: "temporaryWindows.remove",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_detect_region: {
    method: "temporaryWindows.detectRegion",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_clear_data: {
    method: "temporaryWindows.clearData",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_scan_chrome_profiles: {
    method: "temporaryWindows.scanChromeProfiles",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_import_chrome_profiles: {
    method: "temporaryWindows.importChromeProfiles",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_list_trash: { method: "temporaryWindows.listTrash", toParams: () => ({}) },
  core_temporary_windows_restore: {
    method: "temporaryWindows.restore",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_purge_trash: {
    method: "temporaryWindows.purgeTrash",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_empty_trash: { method: "temporaryWindows.emptyTrash", toParams: () => ({}) },
  core_temporary_windows_list_homepage_presets: {
    method: "temporaryWindows.listHomepagePresets",
    toParams: () => ({}),
  },
  core_temporary_windows_add_homepage_preset: {
    method: "temporaryWindows.addHomepagePreset",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_remove_homepage_preset: {
    method: "temporaryWindows.removeHomepagePreset",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_list_groups: {
    method: "temporaryWindows.listGroups",
    toParams: () => ({}),
  },
  core_temporary_windows_create_group: {
    method: "temporaryWindows.createGroup",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_rename_group: {
    method: "temporaryWindows.renameGroup",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_temporary_windows_remove_group: {
    method: "temporaryWindows.removeGroup",
    toParams: (args) => ({ id: args?.id }),
  },
  core_temporary_windows_move_to_group: {
    method: "temporaryWindows.moveToGroup",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_browser_start_login: {
    method: "browser.startLogin",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_browser_get_task: {
    method: "browser.getTask",
    toParams: (args) => ({ taskId: args?.taskId }),
  },
  core_accounts_run_now: {
    method: "accounts.runNow",
    toParams: (args) => ({ id: args?.id }),
  },
  core_accounts_check_selectors: {
    method: "accounts.checkSelectors",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_accounts_relogin: {
    method: "accounts.relogin",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_conversations_list: { method: "conversations.list", toParams: () => ({}) },
  core_conversations_upsert: {
    method: "conversations.upsert",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_conversations_remove: {
    method: "conversations.remove",
    toParams: (args) => ({ name: args?.name }),
  },
  core_history_query: {
    method: "history.query",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_history_list_accounts: { method: "history.listAccounts", toParams: () => ({}) },
  core_icloud_get_state: { method: "icloud.getState", toParams: () => ({}) },
  core_icloud_get_account_state: {
    method: "icloud.getAccountState",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_add_account: {
    method: "icloud.addAccount",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_rename_account: {
    method: "icloud.renameAccount",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_remove_account: {
    method: "icloud.removeAccount",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_save_config: {
    method: "icloud.saveConfig",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_save_global_config: {
    method: "icloud.saveGlobalConfig",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_open: {
    method: "icloud.open",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_close: {
    method: "icloud.close",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_sync: {
    method: "icloud.sync",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_create: {
    method: "icloud.create",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_run_now: {
    method: "icloud.runNow",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_plan_delete: {
    method: "icloud.planDelete",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_delete: {
    method: "icloud.delete",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_cancel_delete: { method: "icloud.cancelDelete", toParams: () => ({}) },
  core_icloud_stop: {
    method: "icloud.stop",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_update_local: {
    method: "icloud.updateLocal",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_icloud_acknowledge: {
    method: "icloud.acknowledge",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_profiles_scan: { method: "profiles.scan", toParams: () => ({}) },
  core_profiles_clean_cache: {
    method: "profiles.cleanCache",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_profiles_archive_orphan: {
    method: "profiles.archiveOrphan",
    toParams: (args) => ({ name: args?.name }),
  },
  core_profiles_purge_orphan: {
    method: "profiles.purgeOrphan",
    toParams: (args) => ({ name: args?.name }),
  },
  core_profiles_purge_owned_orphan: {
    method: "profiles.purgeOwnedOrphan",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_profiles_restore_archive: {
    method: "profiles.restoreArchive",
    toParams: (args) => ({ name: args?.name }),
  },
  core_profiles_purge_archive: {
    method: "profiles.purgeArchive",
    toParams: (args) => ({ name: args?.name }),
  },
  core_scheduler_get_state: { method: "scheduler.getState", toParams: () => ({}) },
  core_scheduler_start: { method: "scheduler.start", toParams: () => ({}) },
  core_scheduler_stop: { method: "scheduler.stop", toParams: () => ({}) },
  core_operations_get: {
    method: "operations.get",
    toParams: (args) => ({ id: args?.id }),
  },
  core_operations_list_active: { method: "operations.listActive", toParams: () => ({}) },
  core_operations_list: {
    method: "operations.list",
    toParams: (args) => (args?.input ?? {}) as Record<string, unknown>,
  },
  core_queue_get_snapshot: { method: "queue.getSnapshot", toParams: () => ({}) },
  core_system_get_activity: { method: "system.getActivity", toParams: () => ({}) },
  core_bootstrap: { method: "system.bootstrap", toParams: () => ({}) },
};

export const DEFAULT_STARTUP_INFO = {
  version: "0.2.0",
  dataDirectory: "C:\\test\\data",
  cacheDirectory: "C:\\test\\cache",
  stateDirectory: "C:\\test\\state",
  agentLogFile: "C:\\test\\state\\agent.log",
  ipcKeyFile: "C:\\test\\config\\ipc.key",
  endpoint: "in-process://keeper-core",
  isDevelopment: true,
  dataDirectoryFromEnv: false,
  initialized: true,
  bootstrapWarning: null,
  coreError: null,
  settings: {
    theme: "dark" as const,
    closeBehavior: "ask" as const,
    startAtLogin: false,
    autoStartScheduler: false,
    updatePolicy: "notifyOnly" as const,
    ignoredUpdateVersion: null,
    pendingLegacyImportRoot: null,
  },
};

async function invokeInHarness(command: string, args?: Record<string, unknown>): Promise<unknown> {
  calls.push({ command, args });

  const handler = commandHandlers.get(command);
  if (handler) return handler(command, args);

  const mapped = CORE_COMMAND_TO_METHOD[command];
  if (mapped) {
    const methodHandler = methodHandlers.get(mapped.method);
    if (methodHandler) return methodHandler(mapped.toParams(args));
    return null;
  }

  if (command === "get_startup_info") return DEFAULT_STARTUP_INFO;
  if (command === "new_command_id") return "00000000-0000-4000-8000-000000000000";
  if (command === "connect_agent") {
    return { connected: true, status: "已连接", detail: "Agent 就绪" };
  }
  if (command === "check_update") return { state: "up-to-date", message: "已是最新" };
  return null;
}

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((command: string, args?: Record<string, unknown>) => invokeInHarness(command, args)),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    const existing = listeners.get(name) ?? [];
    existing.push(handler);
    listeners.set(name, existing);
    return () => {
      listeners.set(name, (listeners.get(name) ?? []).filter((item) => item !== handler));
    };
  }),
}));

export const tauri: TauriHarness = {
  calls,

  onInvoke(command, handler) {
    commandHandlers.set(command, (_command, args) => handler(args));
  },

  failInvoke(command, error) {
    commandHandlers.set(command, () => Promise.reject(error));
  },

  onMethod(method, handler) {
    methodHandlers.set(method, handler);
  },

  failMethod(method, error) {
    methodHandlers.set(method, () => Promise.reject(error));
  },

  emitBootstrap: (payload) => emit("keeper://bootstrap", payload),

  emitAgentEvent: (name, payload) =>
    emit("keeper://agent-event", {
      name,
      seq: 1,
      instanceId: "instance-1",
      occurredAt: new Date().toISOString(),
      payload,
    }),

  emitConnection: (payload) => emit("keeper://connection", payload),
  emitUpdate: (payload) => emit("keeper://update", payload),
  emitTrayAction: (action) => emit("keeper://tray-action", action),
  emitCloseRequested: () => emit("keeper://close-requested", undefined),
  emitExitProgress: (payload) => emit("keeper://exit", payload),

  reset() {
    // 仅补上 WebView 原生注入的窗口标识。Window 的 show/unminimize/setFocus
    // 仍走真实 API，最终的 native invoke 才由上面的边界桩接管。
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      value: {
        invoke: invokeInHarness,
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main", windowLabel: "main" } },
      },
    });
    listeners.clear();
    commandHandlers.clear();
    methodHandlers.clear();
    calls.length = 0;
  },

  methodSequence() {
    return calls.flatMap((call) => {
      const mapped = CORE_COMMAND_TO_METHOD[call.command];
      return mapped ? [mapped.method] : [];
    });
  },
};

// -------------------------------------------------------------------- 造数据

export function makeAccount(overrides: Partial<Account> = {}): Account {
  return {
    id: "acc-1",
    email: "user@example.com",
    note: "",
    enabled: true,
    groupId: null,
    groupName: null,
    switchRule: "random",
    minWindows: 1,
    maxWindows: 3,
    status: "ok",
    statusCheckedAt: null,
    stale: false,
    promoEligibility: null,
    promoCheckedAt: null,
    promoStale: false,
    promoCheckDetail: null,
    exitNode: null,
    exitNodeMissing: false,
    rotationTopic: null,
    rotationDone: 0,
    rotationTarget: 0,
    nextRunAt: null,
    lastRunAt: null,
    lastRunOk: null,
    pageOpen: false,
    running: false,
    ...overrides,
  };
}

export function makeOperation(overrides: Partial<Operation> = {}): Operation {
  return {
    id: "op-1",
    kind: "generic",
    resourceId: null,
    state: "queued",
    stage: null,
    message: null,
    progress: null,
    startedAt: new Date().toISOString(),
    updatedAt: new Date().toISOString(),
    finishedAt: null,
    result: null,
    error: null,
    blocksUpdate: false,
    ...overrides,
  };
}

export function makeBootstrap(
  overrides: Record<string, unknown> = {}
): Record<string, unknown> {
  return {
    instanceId: "instance-1",
    revision: 1,
    protocol: "1.3",
    agentVersion: "0.2.0",
    accounts: [],
    groups: [],
    proxies: {
      nodes: [],
      status: {
        running: false,
        basePort: 7890,
        basePortShifted: false,
        nodeCount: 0,
        routedNodeCount: 0,
        subscription: null,
        clashVergeDir: null,
        mihomo: { path: null, found: false },
      },
      subscription: null,
      runtime: null,
    },
    conversations: {},
    settings: {
      intervalMinutes: 60,
      jitterMinutes: 10,
      headless: true,
      statusCheckMinutes: 15,
      statusCheckOnStartup: false,
      statusCheckEnabled: false,
      promoCheckEnabled: false,
      scheduledPromoCheckEnabled: true,
      openPageTimeoutMinutes: 0,
      profileAutoCleanEnabled: false,
    },
    scheduler: { running: false, enabled: false, accounts: {}, lastResults: {} },
    historyAccounts: [],
    operations: [],
    profiles: null,
    draining: false,
    ...overrides,
  };
}

/// 一份结构完整的 profiles.scan 结果。
export function makeProfileScan(
  overrides: {
    profiles?: Record<string, unknown>[];
    orphans?: Record<string, unknown>[];
    totals?: Record<string, number>;
  } = {}
): Record<string, unknown> {
  return {
    profiles: overrides.profiles ?? [],
    orphans: overrides.orphans ?? [],
    totals: {
      profiles: 0,
      linked: 0,
      orphans: 0,
      bytes: 0,
      cacheBytes: 0,
      orphanBytes: 0,
      archiveCount: 0,
      archiveBytes: 0,
      trashCount: 0,
      trashBytes: 0,
      ...overrides.totals,
    },
  };
}

export function makeProfileInfo(
  overrides: Record<string, unknown> = {}
): Record<string, unknown> {
  return {
    kind: "chatgpt",
    name: "profile-1",
    linked: true,
    accountIds: [],
    accountLabels: [],
    nonStandardReference: false,
    busy: false,
    bytes: 1024,
    files: 10,
    cacheBytes: 512,
    cacheFiles: 5,
    ...overrides,
  };
}
