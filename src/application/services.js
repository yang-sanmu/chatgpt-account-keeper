import fs from "node:fs";
import path from "node:path";
import { timingSafeEqual } from "node:crypto";
import { fileURLToPath } from "node:url";
import * as storeModule from "../store.js";
import {
  checkSelectors as defaultCheckSelectors,
  runOnce as defaultRunOnce,
  scheduler as defaultScheduler,
} from "../scheduler.js";
import {
  startLogin as defaultStartLogin,
  getLoginTask as defaultGetLoginTask,
  closeAllLoginTasks as defaultCloseAllLoginTasks,
} from "../loginProvider.js";
import {
  openPageForAccount as defaultOpenPageForAccount,
  closePageForAccount as defaultClosePageForAccount,
  closeAllOpenPages as defaultCloseAllOpenPages,
  getOpenPages as defaultGetOpenPages,
  subscribeOpenPageStatus as defaultSubscribeOpenPageStatus,
} from "../openPage.js";
import * as proxyModule from "../proxyManager.js";
import {
  clearRegionCache as defaultClearRegionCache,
  localeForTimezone,
  previewGroupRegion,
  resolveRegionForAccount as defaultResolveRegionForAccount,
} from "../geo.js";
import {
  getAllCachedStatus as defaultGetAllCachedStatus,
  getCachedStatus as defaultGetCachedStatus,
  deleteCachedStatus as defaultDeleteCachedStatus,
  setCachedPromo as defaultSetCachedPromo,
  refreshAccount as defaultRefreshAccount,
  restartStatusMonitor as defaultRestartStatusMonitor,
  stopStatusMonitor as defaultStopStatusMonitor,
} from "../statusMonitor.js";
import {
  recordConversation as defaultRecordConversation,
  readHistory as defaultReadHistory,
  listHistoryAccounts as defaultListHistoryAccounts,
  subscribeHistory as defaultSubscribeHistory,
} from "../logger.js";
import { subscribeOpenPages as defaultSubscribeOpenPages } from "../openPage.js";
import { profileManager as defaultProfileManager } from "../profileManager.js";
import {
  isBusy as defaultIsBusy,
  isHeld as defaultIsHeld,
  listQuarantined as defaultListQuarantined,
} from "../locks.js";
import { validateSettingsPatch as defaultValidateSettingsPatch } from "../statusSettings.js";
import { ApplicationEventBus } from "./events.js";
import {
  ApplicationError,
  ERROR_CODES,
  assertInput,
  fail,
  normalizeApplicationError,
} from "./errors.js";
import { OperationRegistry, statusRefreshFailure } from "./operations.js";
import { InMemoryReceiptStore, ReceiptCoordinator } from "./receipts.js";
import { testImapConnection as defaultTestImapConnection } from "../mail/sharedInbox.js";
import { environmentSnapshot, environmentPending, validateFixedEnvironment } from "../environmentConfig.js";
import { getBrowserEnvironmentSnapshots } from "../browser.js";
import { getStrictNetworkCapabilities } from "../network/strictConfig.js";
import { createPlanClient } from "../accountPlan.js";
import { cancellableSleep, raceSignal, throwIfCancelled } from "../cancellation.js";

// Minor 18 adds temporary window recycle bin (trash/restore/purge/empty), custom homepage presets, empty homepage support, and non-fatal initial navigation.
export const PROTOCOL_VERSION = Object.freeze({ major: 1, minor: 18 });

export const MUTATING_METHODS = new Set([
  "icloud.saveConfig", "icloud.open", "icloud.close", "icloud.sync", "icloud.create", "icloud.runNow", "icloud.delete", "icloud.cancelDelete", "icloud.stop", "icloud.updateLocal", "icloud.acknowledge",
  "temporaryWindows.save", "temporaryWindows.remove", "temporaryWindows.open",
  "temporaryWindows.close", "temporaryWindows.detectRegion", "temporaryWindows.clearData",
  "temporaryWindows.scanChromeProfiles", "temporaryWindows.importChromeProfiles",
  "temporaryWindows.restore", "temporaryWindows.purgeTrash", "temporaryWindows.emptyTrash",
  "temporaryWindows.addHomepagePreset", "temporaryWindows.removeHomepagePreset",
  "network.updateConfig",
  "environments.update",
  "environments.reset",
  "system.prepareUpdate",
  "system.shutdown",
  "accounts.create",
  "accounts.update",
  "accounts.remove",
  "accounts.refreshStatus",
  "accounts.inspect",
  "accounts.relogin",
  "accounts.setCredentials",
  "accounts.checkPlans",
  "accounts.checkPromos",
  "accounts.runNow",
  "accounts.checkSelectors",
  "browser.startLogin",
  "browser.openPage",
  "browser.closePage",
  "groups.create",
  "groups.update",
  "groups.remove",
  "proxies.importSubscription",
  "proxies.addSubscriptions",
  "proxies.updateSubscription",
  "proxies.refreshSubscriptions",
  "proxies.removeSubscription",
  "proxies.importCustom",
  "proxies.saveCustomConfig",
  "proxies.renameCustom",
  "proxies.renameNode",
  "proxies.saveCustom",
  "proxies.removeCustom",
  "proxies.refreshSubscription",
  "proxies.setRuntimeDirectory",
  "proxies.setNodeEnabled",
  "proxies.setNodeDirectOutbound",
  "proxies.testNode",
  "proxies.testAll",
  "profiles.scan",
  "profiles.cleanCache",
  "profiles.archiveOrphan",
  "profiles.purgeOrphan",
  "profiles.restoreArchive",
  "profiles.purgeArchive",
  "conversations.upsert",
  "conversations.remove",
  "scheduler.start",
  "scheduler.stop",
  "settings.update",
  "mail.updateSettings",
]);

const DRAIN_ALLOWED_MUTATIONS = new Set([
  "icloud.close", "icloud.cancelDelete", "icloud.stop",
  "temporaryWindows.close",
  "system.prepareUpdate",
  "system.shutdown",
  "browser.closePage",
  "scheduler.stop",
]);

const ACCOUNT_PATCH_FIELDS = new Set([
  "note",
  "groupId",
  "enabled",
  "switchRule",
  "minWindows",
  "maxWindows",
]);

const TERMINAL_LOGIN_STATUSES = new Set(["success", "failed", "timeout"]);

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function packageVersion() {
  try {
    const packagePath = fileURLToPath(new URL("../../package.json", import.meta.url));
    return JSON.parse(fs.readFileSync(packagePath, "utf8")).version ?? "0.0.0";
  } catch {
    return "0.0.0";
  }
}

export const APPLICATION_VERSION = packageVersion();

export function createDefaultRuntime(overrides = {}) {
  return {
    store: storeModule,
    getBrowserEnvironmentSnapshots,
    scheduler: defaultScheduler,
    proxies: proxyModule,
    profileManager: defaultProfileManager,
    runOnce: defaultRunOnce,
    checkSelectors: defaultCheckSelectors,
    startLogin: defaultStartLogin,
    getLoginTask: defaultGetLoginTask,
    closeAllLoginTasks: defaultCloseAllLoginTasks,
    openPageForAccount: defaultOpenPageForAccount,
    closePageForAccount: defaultClosePageForAccount,
    closeAllOpenPages: defaultCloseAllOpenPages,
    getOpenPages: defaultGetOpenPages,
    clearRegionCache: defaultClearRegionCache,
    resolveRegionForAccount: defaultResolveRegionForAccount,
    getAllCachedStatus: defaultGetAllCachedStatus,
    getCachedStatus: defaultGetCachedStatus,
    deleteCachedStatus: defaultDeleteCachedStatus,
    setCachedPromo: defaultSetCachedPromo,
    accountPlans: null,
    mailCredentials: null,
    sharedInboxRegistry: null,
    testImapConnection: defaultTestImapConnection,
    createPlanClient,
    refreshAccount: defaultRefreshAccount,
    restartStatusMonitor: defaultRestartStatusMonitor,
    stopStatusMonitor: defaultStopStatusMonitor,
    recordConversation: defaultRecordConversation,
    readHistory: defaultReadHistory,
    listHistoryAccounts: defaultListHistoryAccounts,
    subscribeHistory: defaultSubscribeHistory,
    subscribeOpenPages: defaultSubscribeOpenPages,
    subscribeOpenPageStatus: defaultSubscribeOpenPageStatus,
    isBusy: defaultIsBusy,
    isHeld: defaultIsHeld,
    // 由组合根注入；没有后台队列的入口（旧 CLI / 测试替身）保持 null。
    queueSnapshot: null,
    browserRuns: null,
    enqueue: null,
    // 登录与打开网页据此占 Chrome 槽并登记 BrowserRun；null 时退回直接 launch。
    acquireInteractiveChrome: null,
    // 配置变更后触发排队条目的逐条语义复验（计划 §7.1：计数器只是触发器）。
    bumpConfigEpoch: null,
    // 账号启用/停用/删除时同步排期表，否则新账号永远等不到 onDue。
    scheduleAccount: null,
    unscheduleAccount: null,
    listQuarantined: defaultListQuarantined,
    validateSettingsPatch: defaultValidateSettingsPatch,
    sleep,
    loginPollMs: 250,
    agentVersion: APPLICATION_VERSION,
    build: process.env.GPT_ACCOUNT_KEEPER_BUILD ?? APPLICATION_VERSION,
    schemaVersion: 0,
    dataRoot: process.env.GPT_ACCOUNT_KEEPER_DATA_ROOT ?? null,
    ipcAuthToken: null,
    lifecycle: {},
    reportBackgroundError: (error) => console.error(error?.stack || error),
    ...overrides,
  };
}

function requireObject(value, label = "params") {
  assertInput(
    value == null || (typeof value === "object" && !Array.isArray(value)),
    `${label} 必须是对象`
  );
  return value ?? {};
}

function requireId(params, key = "id") {
  const value = String(params?.[key] ?? "").trim();
  assertInput(value, `${key} 不能为空`);
  return value;
}

function requireAccountIds(ids) {
  assertInput(Array.isArray(ids) && ids.length > 0 &&
    ids.every((id) => typeof id === "string" && id.trim()), "请选择要操作的账号");
  return [...new Set(ids)];
}

function accountCheckReporter(ids, update, verb) {
  const successes = new Set();
  const failures = new Map();
  const promoResults = new Map();
  return {
    report(id, detail, eligibility) {
      if (detail) failures.set(id, String(detail).slice(0, 500));
      else {
        successes.add(id);
        if (eligibility) promoResults.set(id, eligibility);
      }
      const done = successes.size + failures.size;
      update({ stage: "processing", progress: done / ids.length,
        message: `已${verb} ${done}/${ids.length} 个账号，成功 ${successes.size} 个，失败 ${failures.size} 个` });
    },
    pending: () => ids.filter((id) => !successes.has(id) && !failures.has(id)),
    result: () => ({
      total: ids.length,
      succeeded: successes.size,
      successIds: ids.filter((id) => successes.has(id)),
      failures: ids.filter((id) => failures.has(id)).map((id) => ({ id, detail: failures.get(id) })),
      ...(promoResults.size ? { promoResults: Object.fromEntries(promoResults) } : {}),
    }),
  };
}

function inspectionFailure(operation) {
  if (operation?.state !== "succeeded") {
    return operation?.error?.message || operation?.message || "巡检未完成";
  }
  const status = operation.result;
  if (status?.skipped) return status.skipReason || status.detail || "账号已跳过";
  const failure = statusRefreshFailure(status);
  if (failure) return failure;
  if ((status?.lastCheckState ?? status?.state) !== "ok") {
    return status?.lastCheckDetail || status?.detail || "未确认账号登录状态";
  }
  return null;
}

function safeLimit(value, fallback = 50) {
  if (value === undefined || value === null || value === "") return fallback;
  const parsed = Number(value);
  assertInput(Number.isInteger(parsed) && parsed >= 1 && parsed <= 500, "limit 必须是 1 到 500 的整数");
  return parsed;
}

/**
 * 账号视图需要调度状态、分组和节点表。列表映射时这三样只应该算一次；
 * 早先每个账号各自去读一遍，26 个账号就是 26 次订阅文件全文解析。
 */
function accountViewContext(runtime) {
  const schedulerStatus = runtime.scheduler.status?.() ?? {};
  return {
    openPages: runtime.getOpenPages(),
    schedules: schedulerStatus.accounts ?? {},
    lastResults: schedulerStatus.lastResults ?? {},
    groups: new Map((runtime.store.getGroups() ?? []).map((group) => [group.id, group])),
    nodes: new Map((runtime.proxies.getNodes() ?? []).map((node) => [node.id, node])),
    credStatuses: runtime.mailCredentials?.listCredentialStatusMap?.() ?? new Map(),
  };
}

function publicPromo(status) {
  return {
    promoEligibility: status.promoEligibility ?? null,
    promoCheckedAt: status.promoCheckedAt ?? null,
    promoStale: !!status.promoStale,
    promoCheckDetail: status.promoCheckDetail ?? null,
  };
}

/** 导出给组合根：队列 handler 要发布与服务层完全相同的 account.changed payload。 */
export function publicAccount(account, runtime, context = accountViewContext(runtime)) {
  const status = runtime.getCachedStatus(account.id);
  const openPages = context.openPages;
  const schedule = context.schedules[account.id] ?? null;
  const lastResult = context.lastResults[account.id] ?? null;
  const rotation = account.rotation ?? {};
  const group = account.groupId ? context.groups.get(account.groupId) ?? null : null;
  const proxyId = group?.proxyId ?? null;
  const node = proxyId ? context.nodes.get(proxyId) ?? null : null;
  return {
    ...account,
    // 兼容旧版开窗采样只写状态缓存、没有回填账号资料的记录。
    email: account.email?.trim() || (status.state === "ok" ? status.email : null) || null,
    state: status.state ?? null,
    loggedIn: !!status.loggedIn,
    statusDetail: status.detail ?? null,
    checkedAt: status.checkedAt ?? null,
    stale: !!status.stale,
    lastCheckState: status.lastCheckState ?? null,
    lastCheckDetail: status.lastCheckDetail ?? null,
    confirmedState: status.confirmedState ?? null,
    confirmedAt: status.confirmedAt ?? null,
    consecutiveUnknowns: status.consecutiveUnknowns ?? 0,
    unknownSince: status.unknownSince ?? null,
    ...publicPromo(status),
    ...runtime.accountPlans?.getPlan(account.id),
    ...runtime.accountPlans?.getTokenStatus?.(account.id),
    ...(context.credStatuses?.get(account.id) ??
      runtime.mailCredentials?.getCredentialStatus?.(account.id) ??
      {}),
    pageOpen: !!openPages[account.id],
    // 轮换进度：界面上"当前主题 + 已完成/目标窗口"直接来自这三项。
    rotationCurrentSet: rotation.currentSet ?? null,
    rotationWindowsDone: rotation.windowsDone ?? 0,
    rotationWindowsTarget: rotation.windowsTarget ?? 0,
    // 出口：账号自己不持有代理，出口完全由所属分组决定。
    groupName: group?.name ?? null,
    proxyId,
    proxyName: node?.name ?? null,
    proxyMissing: proxyId ? !node || !!node.missing || node.enabled === false : false,
    // 调度：下次/上次运行时间与上次结果，避免客户端为此单独轮询。
    nextRunAt: schedule?.nextAt ?? null,
    lastRunAt: schedule?.lastAt ?? null,
    running: !!schedule?.busy,
    lastRunOk: lastResult?.ok ?? null,
    lastRunReason: lastResult?.reason ?? null,
  };
}

/** 同上：accountStatus.changed 的公开 payload。 */
export function publicStatus(account, status, accountPlans) {
  return {
    id: account.id,
    state: status.state ?? null,
    loggedIn: !!status.loggedIn,
    email: status.email ?? account.email ?? null,
    detail: status.detail ?? null,
    checkedAt: status.checkedAt ?? null,
    stale: !!status.stale,
    lastCheckState: status.lastCheckState ?? status.state ?? null,
    lastCheckDetail: status.lastCheckDetail ?? status.detail ?? null,
    confirmedState: status.confirmedState ?? null,
    confirmedAt: status.confirmedAt ?? null,
    consecutiveUnknowns: status.consecutiveUnknowns ?? 0,
    unknownSince: status.unknownSince ?? null,
    ...publicPromo(status),
    ...accountPlans?.getPlan(account.id),
    ...accountPlans?.getTokenStatus?.(account.id),
    skipped: !!status.skipped,
    skipKind: status.skipKind ?? null,
    skipReason: status.skipReason ?? null,
  };
}

function publicSchedulerStatus(runtime) {
  const status = runtime.scheduler.status?.() ?? {};
  return {
    ...status,
    running: !!status.running,
    enabled: status.enabled == null ? !!status.running : !!status.enabled,
    accounts: status.accounts && typeof status.accounts === "object" ? status.accounts : {},
    lastResults: status.lastResults && typeof status.lastResults === "object" ? status.lastResults : {},
  };
}

/**
 * 历史条目统一成 { time, ok, setName, topic, totalRounds, error, rounds:[{q,a,at}] }。
 * 旧 JSONL 与 SQLite payload 都是自由结构，界面不该自己去猜字段，
 * 更不该在取不到时把原始 JSON 铺给用户看。
 */
function publicHistoryEntry(entry, conversations = {}) {
  const raw = entry && typeof entry === "object" ? entry : {};
  const rounds = Array.isArray(raw.rounds) ? raw.rounds : [];
  const setName = typeof raw.setName === "string" && raw.setName.trim() ? raw.setName : null;
  const configuredTopic = setName ? conversations?.[setName]?.topic : null;
  const topic = [raw.topic, configuredTopic, raw.prompt]
    .find((value) => typeof value === "string" && value.trim()) ?? null;
  const time = [raw.time, raw.finishedAt]
    .find((value) => typeof value === "string" && value.trim()) ?? null;
  const error = [raw.reason, raw.error]
    .find((value) => typeof value === "string" && value.trim()) ?? null;
  return {
    time,
    ok: raw.ok == null ? null : !!raw.ok,
    setName,
    topic,
    totalRounds: Number.isInteger(raw.totalRounds) && raw.totalRounds >= 0
      ? raw.totalRounds
      : rounds.length,
    targetRounds: Number.isInteger(raw.targetRounds) && raw.targetRounds >= 0
      ? raw.targetRounds
      : null,
    // 保留未知值以便旧 Desktop 对未来 Agent 的新结束原因向前兼容；展示层会安全
    // 回落，而不是让服务层提前丢掉信息。
    stopReason: typeof raw.stopReason === "string" && raw.stopReason.trim()
      ? raw.stopReason.trim()
      : null,
    error,
    needReauth: !!raw.needReauth,
    rounds: rounds
      .filter((round) => round && typeof round === "object")
      .map((round) => {
        const question = [round.q, round.question]
          .find((value) => typeof value === "string") ?? null;
        const answer = [round.a, round.answer, round.reply]
          .find((value) => typeof value === "string") ?? null;
        return {
          question,
          answer,
          at: typeof round.at === "string" ? round.at : null,
        };
      }),
  };
}

function validateAccountPatch(input, current = {}) {
  const patch = requireObject(input, "账号更新内容");
  const unknown = Object.keys(patch).find((key) => !ACCOUNT_PATCH_FIELDS.has(key));
  assertInput(!unknown, `不允许更新账号字段：${unknown}`);
  if (Object.hasOwn(patch, "note")) assertInput(typeof patch.note === "string", "note 必须是字符串");
  if (Object.hasOwn(patch, "enabled")) assertInput(typeof patch.enabled === "boolean", "enabled 必须是布尔值");
  if (Object.hasOwn(patch, "switchRule")) {
    assertInput(["random", "sequential"].includes(patch.switchRule), "switchRule 必须是 random 或 sequential");
  }
  for (const key of ["minWindows", "maxWindows"]) {
    if (Object.hasOwn(patch, key)) {
      assertInput(Number.isInteger(patch[key]) && patch[key] >= 1 && patch[key] <= 100, `${key} 必须是 1 到 100 的整数`);
    }
  }
  if (Object.hasOwn(patch, "groupId")) {
    assertInput(patch.groupId === null || typeof patch.groupId === "string", "groupId 必须是字符串或 null");
  }
  const min = patch.minWindows ?? current.minWindows ?? 1;
  const max = patch.maxWindows ?? current.maxWindows ?? 3;
  assertInput(min <= max, "minWindows 不能大于 maxWindows");
  return patch;
}

function loginFailure(task) {
  const code = task?.code === "LOGIN_FORCE_CONFLICT"
    ? ERROR_CODES.LOGIN_FORCE_CONFLICT
    : task?.code === "LOGIN_ACCOUNT_HELD" || task?.code === "LOGIN_ACCOUNT_BUSY"
      ? ERROR_CODES.RESOURCE_BUSY
      : ERROR_CODES.INTERNAL;
  if (code === ERROR_CODES.INTERNAL) {
    const normalized = normalizeApplicationError(
      Object.assign(new Error(task?.message || "登录任务失败"), {
        code: task?.code,
      })
    );
    if (normalized.code !== ERROR_CODES.INTERNAL) return normalized;
  }
  return new ApplicationError(code, task?.message || "登录任务失败", {
    retryable: code === ERROR_CODES.RESOURCE_BUSY,
    details: task?.conflictTaskId ? { conflictTaskId: task.conflictTaskId } : undefined,
  });
}

export class ApplicationServices {
  constructor(options = {}) {
    this.runtime = createDefaultRuntime(options.runtime);
    this.events = options.events ?? new ApplicationEventBus(options.eventOptions);
    this.operations = options.operations ?? new OperationRegistry({
      events: this.events,
      store: options.operationStore ?? null,
    });
    // 恢复上次运行留下的任务历史；未完成的会被标记为已取消，
    // 不会在"活动任务"里伪装成仍在运行。
    this.operations.restore?.();
    this.receipts = options.receipts ?? new ReceiptCoordinator(
      options.receiptStore ?? new InMemoryReceiptStore()
    );
    this.protocol = options.protocol ?? PROTOCOL_VERSION;
    this.draining = false;
    this._methods = this._buildMethods();
    this._subscriptions = this._subscribeRuntime();
  }

  /**
   * 把运行时的真实变化转成事件。少了这一层，管理端只能对每个事件做一次
   * 全量 bootstrap，或者干脆退回定时轮询。
   */
  _subscribeRuntime() {
    const subscriptions = [];
    const openPages = this.runtime.subscribeOpenPages?.((change) => {
      this.events.publish("openPage.changed", {
        accountId: change.accountId,
        open: !!change.open,
        url: change.url ?? null,
        openedAt: change.openedAt ?? null,
      });
    });
    if (typeof openPages === "function") subscriptions.push(openPages);

    const openPageStatus = this.runtime.subscribeOpenPageStatus?.(({ accountId }) => {
      const account = this.runtime.store.getAccount(accountId);
      if (account) this.events.publish("account.changed", publicAccount(account, this.runtime));
    });
    if (typeof openPageStatus === "function") subscriptions.push(openPageStatus);

    const history = this.runtime.subscribeHistory?.((change) => {
      this.events.publish("history.appended", {
        accountId: change.accountId,
        entry: publicHistoryEntry(change.entry, this.runtime.store.getConversations()),
      });
    });
    if (typeof history === "function") subscriptions.push(history);

    const detectedRegion = this.runtime.store.subscribeDetectedRegion?.((group) => {
      this.events.publish("group.changed", group);
    });
    if (typeof detectedRegion === "function") subscriptions.push(detectedRegion);

    const schedule = this.runtime.scheduler.subscribe?.((change) => {
      if (change.kind === "scheduler") {
        this.events.publish("scheduler.changed", publicSchedulerStatus(this.runtime));
        return;
      }
      this.events.publish("scheduler.accountChanged", {
        accountId: change.accountId,
        nextAt: change.nextAt ?? null,
        lastAt: change.lastAt ?? null,
        busy: !!change.busy,
        lastResultState: change.lastResultState ?? null,
        lastResult: change.lastResult ?? null,
      });
    });
    if (typeof schedule === "function") subscriptions.push(schedule);
    return subscriptions;
  }

  /** 停止转发运行时事件。测试与 Agent 关闭时调用，避免观察者泄漏。 */
  dispose() {
    this.cancelAccountQuery();
    for (const unsubscribe of this._subscriptions.splice(0)) {
      try {
        unsubscribe();
      } catch {
        // 取消订阅失败不应阻塞关闭流程
      }
    }
  }

  async execute(request) {
    const method = String(request?.method ?? "");
    assertInput(method, "method 不能为空");
    const mutating = MUTATING_METHODS.has(method);
    if (mutating) {
      const commandId = String(request?.commandId ?? "").trim();
      if (!commandId) {
        fail(ERROR_CODES.VALIDATION_FAILED, "修改命令必须提供 commandId");
      }
      assertInput(
        /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(commandId),
        "commandId 必须是 UUID"
      );
      if (this.draining && !DRAIN_ALLOWED_MUTATIONS.has(method)) {
        fail(ERROR_CODES.AGENT_DRAINING, "Agent 正在为更新或退出做准备", { retryable: true });
      }
      try {
        const receipt = await this.receipts.execute(
          commandId,
          () => this.invoke(method, request?.params),
          method
        );
        return receipt.value;
      } catch (error) {
        throw normalizeApplicationError(error);
      }
    }
    return this.invoke(method, request?.params);
  }

  async invoke(method, params = {}) {
    const handler = this._methods.get(method);
    if (!handler) fail(ERROR_CODES.VALIDATION_FAILED, `未知方法：${method}`);
    try {
      return await handler(requireObject(params));
    } catch (error) {
      throw normalizeApplicationError(error);
    }
  }

  _buildMethods() {
    const methods = new Map();
    const add = (name, fn) => methods.set(name, fn.bind(this));
    const icloud = () => {
      if (!this.runtime.icloud) fail(ERROR_CODES.INTERNAL, "iCloud 服务尚未就绪");
      return this.runtime.icloud;
    };
    add("icloud.getState", () => icloud().state());
    for (const name of ["saveConfig", "cancelDelete", "stop", "updateLocal", "acknowledge"]) {
      add(`icloud.${name}`, params => icloud()[name](params));
    }
    for (const name of ["open", "close", "sync", "create", "runNow"]) {
      add(`icloud.${name}`, () => this.operations.create(`icloud-${name}`,
        ({ operationId }) => icloud()[name]({ operationId }), { resourceId: "icloud_primary", blocksUpdate: true }));
    }
    add("icloud.delete", params => {
      const total = Array.isArray(params?.emails) ? params.emails.length : 0;
      return this.operations.create("icloud-delete",
        async ({ operationId, update }) => {
          const manager = icloud();
          manager.setOperationProgress?.((id, patch) => {
            if (id === operationId) update(patch);
          });
          const result = await manager.delete({ ...params, operationId });
          if (!result?.cancelled && this.operations.get(operationId)?.stage !== "complete") {
            update({
              stage: "complete",
              message: `删除完成：已删除 ${result?.count ?? 0} 个，跳过 ${result?.skipped ?? 0} 个`,
            });
          }
          return result;
        },
        {
          resourceId: "icloud_primary",
          blocksUpdate: true,
          stage: "queued",
          message: `等待删除 ${total} 个邮箱`,
          progress: 0,
        });
    });
    const windows = () => {
      if (!this.runtime.temporaryWindows) fail(ERROR_CODES.INTERNAL, "临时窗口服务尚未就绪");
      return this.runtime.temporaryWindows;
    };
    add("temporaryWindows.list", () => windows().list());
    add("temporaryWindows.save", (params) => windows().save(params));
    add("temporaryWindows.listTrash", () => windows().listTrash());
    add("temporaryWindows.restore", (params) => {
      const id = requireId(params);
      windows().requireTrash(id);
      return this.operations.create(
        "temporary-window-restore",
        () => windows().restore(id, { proxyId: params?.proxyId ?? null }),
        { resourceId: id, blocksUpdate: true }
      );
    });
    add("temporaryWindows.purgeTrash", (params) => {
      const id = requireId(params);
      windows().requireTrash(id);
      return this.operations.create(
        "temporary-window-purgeTrash",
        () => windows().purgeTrash(id),
        { resourceId: id, blocksUpdate: true }
      );
    });
    add("temporaryWindows.emptyTrash", () =>
      this.operations.create(
        "temporary-window-emptyTrash",
        () => windows().emptyTrash(),
        { resourceId: null, blocksUpdate: true }
      )
    );
    add("temporaryWindows.listHomepagePresets", () => windows().listHomepagePresets());
    add("temporaryWindows.addHomepagePreset", (params) => windows().addHomepagePreset(params));
    add("temporaryWindows.removeHomepagePreset", (params) => windows().removeHomepagePreset(requireId(params)));
    add("temporaryWindows.scanChromeProfiles", (params) =>
      this.operations.create(
        "temporary-window-scanChromeProfiles",
        () => windows().scanChromeProfiles(params),
        {
          resourceId: null,
          blocksUpdate: false,
          stage: "scanning",
          message: "正在扫描 Chrome Profile",
          progress: 0,
        }
      )
    );
    add("temporaryWindows.importChromeProfiles", (params) => {
      const count = Array.isArray(params?.items) ? params.items.length : 0;
      return this.operations.create(
        "temporary-window-importChromeProfiles",
        ({ operationId, update }) => windows().importChromeProfiles(params, { operationId, update }),
        {
          resourceId: null,
          blocksUpdate: true,
          stage: "preflight",
          message: count > 0 ? `准备导入 ${count} 个 Chrome Profile` : "准备导入 Chrome Profile",
          progress: 0,
        }
      );
    });
    for (const [method, action] of [["open", "open"], ["close", "close"], ["remove", "remove"], ["clearData", "clearData"], ["detectRegion", "detect"]]) {
      add(`temporaryWindows.${method}`, (params) => {
        const id = requireId(params);
        windows().require(id);
        return this.operations.create(
          `temporary-window-${method}`,
          ({ operationId }) => windows()[action](id, method === "clearData"
            ? { operationId, clearLinkedAccounts: params?.clearLinkedAccounts === true }
            : { operationId }),
          { resourceId: id, blocksUpdate: true }
        );
      });
    }

    add("system.hello", this._hello);
    add("environments.get", this._environmentsGet);
    add("environments.update", this._environmentsUpdate);
    add("environments.reset", this._environmentsReset);
    add("network.getCapabilities", getStrictNetworkCapabilities);
    add("network.getConfig", () => (
      typeof this.runtime.proxies.getNetworkConfigFresh === "function"
        ? this.runtime.proxies.getNetworkConfigFresh({ force: true })
        : this.runtime.proxies.getNetworkConfig()
    ));
    add("network.updateConfig", this._networkUpdateConfig);
    add("system.bootstrap", this._bootstrap);
    add("system.getActivity", this._getActivity);
    add("system.prepareUpdate", this._prepareUpdate);
    add("system.shutdown", this._shutdown);
    add("accounts.list", this._accountsList);
    add("accounts.create", this._accountsCreate);
    add("accounts.update", this._accountsUpdate);
    add("accounts.remove", this._accountsRemove);
    add("accounts.getStatus", this._accountsGetStatus);
    add("accounts.refreshStatus", this._accountsRefreshStatus);
    add("accounts.inspect", this._accountsInspect);
    add("accounts.relogin", this._accountsRelogin);
    add("accounts.setCredentials", this._accountsSetCredentials);
    add("accounts.checkPlans", this._accountsCheckPlans);
    add("accounts.checkPromos", (params) => this._accountsQuery(params, true));
    add("accounts.readAccessTokens", this._accountsReadAccessTokens);
    add("accounts.runNow", this._accountsRunNow);
    add("accounts.checkSelectors", this._accountsCheckSelectors);
    add("accounts.history", this._historyQuery);
    add("history.query", this._historyQuery);
    add("history.listAccounts", this._historyListAccounts);
    add("browser.startLogin", this._browserStartLogin);
    add("browser.getTask", this._browserGetTask);
    add("browser.openPage", this._browserOpenPage);
    add("browser.closePage", this._browserClosePage);
    add("browser.listOpenPages", this._browserListOpenPages);
    add("groups.list", this._groupsList);
    add("groups.create", this._groupsCreate);
    add("groups.update", this._groupsUpdate);
    add("groups.remove", this._groupsRemove);
    add("proxies.getState", this._proxiesGetState);
    add("proxies.importSubscription", this._proxiesImport);
    add("proxies.addSubscriptions", (params) => this._subscriptionOperation("proxy-import", null,
      (options) => this.runtime.proxies.addSubscriptions(params.urls, { ...options, names: params.names })));
    add("proxies.updateSubscription", (params) => this._subscriptionOperation("proxy-subscription-edit", requireId(params),
      (options) => this.runtime.proxies.updateSubscription(params, options)));
    add("proxies.refreshSubscriptions", (params) => this._subscriptionOperation("proxy-refresh", params.ids?.[0] ?? null,
      (options) => this.runtime.proxies.refreshSubscriptions(params.ids, options)));
    add("proxies.removeSubscription", (params) => this._subscriptionOperation("proxy-subscription-remove", requireId(params),
      (options) => this.runtime.proxies.removeSubscription(params.id, options)));
    add("proxies.importCustom", this._proxiesImportCustom);
    add("proxies.previewCustomConfig", (params) => this.runtime.proxies.previewCustomConfig(params.input));
    add("proxies.getCustom", (params) => this.runtime.proxies.getCustom(requireId(params)));
    add("proxies.getCustomConfig", (params) => this.runtime.proxies.getCustomConfig(requireId(params)));
    add("proxies.saveCustom", (params) => this._proxyOperation("proxy-custom-save", params.id ?? null, async () => {
      const result = await this.runtime.proxies.saveCustom(params);
      this.runtime.clearRegionCache();
      this.runtime.bumpConfigEpoch?.();
      if (params.id) this._publishProxyReferenceUpdates([params.id]);
      return result;
    }));
    add("proxies.saveCustomConfig", (params) => this._proxyOperation("proxy-custom-save", params.id ?? null, async () => {
      const result = await this.runtime.proxies.saveCustomConfig(params);
      this.runtime.clearRegionCache();
      this.runtime.bumpConfigEpoch?.();
      this._publishProxyReferenceUpdates(params.id ? [params.id] : result?.ids);
      return result;
    }));
    add("proxies.renameCustom", (params) => this._proxyOperation("proxy-custom-rename", requireId(params), async () => {
      const result = await this.runtime.proxies.renameCustom(params.id, params.name);
      this._publishProxyReferenceUpdates([params.id]);
      return result;
    }));
    add("proxies.renameNode", (params) => this._proxyOperation("proxy-node-rename", requireId(params), async () => {
      const result = await this.runtime.proxies.renameNode(params.id, params.name);
      this._publishProxyReferenceUpdates([params.id]);
      return result;
    }));
    add("proxies.removeCustom", (params) => this._proxyOperation("proxy-custom-remove", requireId(params), async () => {
      const result = await this.runtime.proxies.removeCustom(params.id);
      this.runtime.clearRegionCache();
      this.runtime.bumpConfigEpoch?.();
      return result;
    }));
    add("proxies.refreshSubscription", this._proxiesRefresh);
    add("proxies.setRuntimeDirectory", this._proxiesSetDirectory);
    add("proxies.setNodeEnabled", this._proxiesSetNodeEnabled);
    add("proxies.setNodeDirectOutbound", this._proxiesSetNodeDirectOutbound);
    add("proxies.testNode", this._proxiesTestNode);
    add("proxies.testAll", this._proxiesTestAll);
    add("profiles.scan", this._profilesScan);
    add("profiles.cleanCache", this._profilesCleanCache);
    add("profiles.archiveOrphan", this._profilesArchiveOrphan);
    add("profiles.purgeOrphan", this._profilesPurgeOrphan);
    add("profiles.restoreArchive", this._profilesRestoreArchive);
    add("profiles.purgeArchive", this._profilesPurgeArchive);
    add("conversations.list", this._conversationsList);
    add("conversations.upsert", this._conversationsUpsert);
    add("conversations.remove", this._conversationsRemove);
    add("scheduler.getState", this._schedulerGetState);
    add("scheduler.start", this._schedulerStart);
    add("scheduler.stop", this._schedulerStop);
    add("settings.get", this._settingsGet);
    add("settings.update", this._settingsUpdate);
    add("mail.getSettings", this._mailGetSettings);
    add("mail.updateSettings", this._mailUpdateSettings);
    add("mail.testConnection", this._mailTestConnection);
    add("operations.get", this._operationsGet);
    add("operations.listActive", this._operationsListActive);
    add("operations.list", this._operationsList);
    add("queue.getSnapshot", this._queueGetSnapshot);
    add("browserRuns.list", this._browserRunsList);
    add("browserRuns.close", this._browserRunsClose);
    return methods;
  }

  _hello(params) {
    if (this.runtime.ipcAuthToken) {
      const expected = Buffer.from(this.runtime.ipcAuthToken);
      const actual = Buffer.from(String(params.authToken ?? ""));
      if (expected.length !== actual.length || !timingSafeEqual(expected, actual)) {
        fail(ERROR_CODES.PROTOCOL_MISMATCH, "IPC 客户端身份验证失败");
      }
    }
    const requested = params.protocol ?? params.protocolVersion ?? {};
    assertInput(
      typeof params.clientVersion === "string" && params.clientVersion.trim(),
      "clientVersion 不能为空"
    );
    assertInput(Array.isArray(params.capabilities), "capabilities 必须是数组");
    assertInput(
      params.capabilities.every((item) => typeof item === "string"),
      "capabilities 只能包含字符串"
    );
    const major = Number(requested.major);
    const minor = Number(requested.minor);
    if (major !== this.protocol.major) {
      fail(
        ERROR_CODES.PROTOCOL_MISMATCH,
        `协议主版本不兼容：客户端 ${Number.isFinite(major) ? major : "未知"}，Agent ${this.protocol.major}`,
        { details: { requested, supported: this.protocol } }
      );
    }
    if (!Number.isInteger(minor) || minor < 0 || minor > this.protocol.minor) {
      fail(
        ERROR_CODES.PROTOCOL_MISMATCH,
        `协议次版本不兼容：客户端 ${Number.isFinite(minor) ? minor : "未知"}，Agent 支持 0-${this.protocol.minor}`,
        { details: { requested, supported: this.protocol } }
      );
    }
    if (params.dataRoot !== undefined) {
      assertInput(typeof params.dataRoot === "string" && params.dataRoot.trim(), "dataRoot 不能为空");
      if (this.runtime.dataRoot) {
        const normalize = (value) => {
          const resolved = path.resolve(value);
          return process.platform === "win32" ? resolved.toUpperCase() : resolved;
        };
        if (normalize(params.dataRoot) !== normalize(this.runtime.dataRoot)) {
          fail(ERROR_CODES.PROTOCOL_MISMATCH, "Desktop 与 Agent 数据目录不一致", {
            details: { requestedDataRoot: params.dataRoot, agentDataRoot: this.runtime.dataRoot },
          });
        }
      }
    }
    return {
      protocol: {
        major: this.protocol.major,
        minMinor: 0,
        maxMinor: this.protocol.minor,
      },
      agentVersion: this.runtime.agentVersion,
      buildId: this.runtime.build,
      dataSchemaVersion: this.runtime.schemaVersion,
      instanceId: this.events.instanceId,
      dataRoot: this.runtime.dataRoot,
      capabilities: [
        "operations",
        "events",
        "command-receipts",
        "real-chrome",
        process.platform === "win32" ? "named-pipe" : "unix-socket",
      ],
    };
  }

  _bootstrap() {
    const context = accountViewContext(this.runtime);
    const activeOperations = this.operations.listActive();
    const operations = new Map(this.operations.list({ limit: 100, includeTerminal: true })
      .map((operation) => [operation.id, operation]));
    // 启动阶段失败不一定产生对话历史，不能被后续大量巡检挤出重连快照。
    for (const operation of [
      ...(this.operations.listLatestAccountRuns?.() ?? []),
      ...(this.operations.listLatestAccountChecks?.() ?? []),
      ...activeOperations.filter(({ kind }) =>
        [
          "icloud-delete",
          "account-inspection",
          "account-relogin",
          "account-plan-check",
          "account-plan-check-single",
          "account-promo-check",
        ].includes(kind)),
    ]) {
      operations.set(operation.id, operation);
    }
    return {
      instanceId: this.events.instanceId,
      revision: this.events.revision,
      accounts: this.runtime.store.getAccounts()
        .map((account) => publicAccount(account, this.runtime, context)),
      statuses: this.runtime.getAllCachedStatus(),
      openPages: this.runtime.getOpenPages(),
      temporaryWindows: this.runtime.temporaryWindows?.list() ?? [],
      temporaryWindowsTrash: this.runtime.temporaryWindows?.listTrash?.() ?? [],
      temporaryWindowHomepagePresets: this.runtime.temporaryWindows?.listHomepagePresets?.() ?? [],
      ...(this.runtime.icloud ? { icloud: this.runtime.icloud.state() } : {}),
      groups: this._groupsList(),
      proxies: this._proxiesGetState(),
      conversations: this.runtime.store.getConversations(),
      scheduler: publicSchedulerStatus(this.runtime),
      settings: this.runtime.store.getSettings(),
      // 带上最近的已结束任务：重连或重启后错误详情不该消失。
      operations: [...operations.values()]
        .sort((a, b) => String(b.startedAt).localeCompare(String(a.startedAt))),
      activeOperations,
      historyAccounts: this.runtime.listHistoryAccounts?.() ?? [],
      draining: this.draining,
    };
  }

  _getActivity() {
    const openPages = this.runtime.getOpenPages();
    const operations = this.operations.listActive();
    const quarantined = this.runtime.listQuarantined?.() ?? [];
    const quarantinedIds = new Set(quarantined.map((entry) => entry.accountId));
    const resourceLocks = this.runtime.store.getAccounts()
      .filter((account) => this.runtime.isBusy(account.id) || this.runtime.isHeld(account.id))
      .filter((account) => !openPages[account.id])
      // quarantine 单独作为 chrome-reclaim-failed 上报，不再重复计一个 account-busy。
      .filter((account) => !quarantinedIds.has(account.id))
      .map((account) => ({
        kind: "account-busy",
        resourceId: account.id,
        detail: { note: account.note ?? null },
      }));
    return {
      draining: this.draining,
      scheduler: publicSchedulerStatus(this.runtime),
      openPages,
      operations,
      blockers: [
        ...(this.runtime.icloud?.active() ? [{ kind: "icloud", resourceId: "icloud_primary", detail: { name: "iCloud 隐私邮箱" } }] : []),
        ...(this.runtime.temporaryWindows?.list() ?? []).filter(window => window.state !== "closed")
          .map(window => ({ kind: "temporary-window", resourceId: window.id, detail: { name: window.name, state: window.state } })),
        ...Object.entries(openPages).map(([accountId, page]) => ({
          kind: "open-page",
          resourceId: accountId,
          detail: page,
        })),
        ...operations
          // 排队条目不持有任何资源，不能成为更新阻塞项：否则 50–100 个排队条目会让
          // prepareUpdate 永久 ready:false，Desktop 的安全空闲安装永不触发。
          .filter((operation) => operation.blocksUpdate && operation.state !== "queued")
          .map((operation) => ({ kind: "operation", resourceId: operation.id, detail: operation })),
        ...resourceLocks,
        // 未回收的 Chrome 仍占容量与账号锁，必须持续可见并阻止更新。
        ...quarantined.map((entry) => ({
          kind: "chrome-reclaim-failed",
          resourceId: entry.accountId,
          detail: { reason: entry.reason },
        })),
      ],
    };
  }

  async _prepareUpdate(params) {
    const activity = this._getActivity();
    if (activity.blockers.length) return { ready: false, ...activity };
    if (params.commit !== true) return { ready: true, committed: false, ...activity };
    const schedulerWasRunning = publicSchedulerStatus(this.runtime).running === true;
    let schedulerDrained = !schedulerWasRunning;
    this.draining = true;
    this.events.publish("agent.draining", { reason: params.reason ?? "update" });
    let monitorStopped = false;
    try {
      this.runtime.stopStatusMonitor?.();
      monitorStopped = true;
      if (typeof this.runtime.scheduler.drain === "function") {
        const drained = await this.runtime.scheduler.drain({ timeoutMs: 60_000, preserveEnabled: true });
        schedulerDrained = drained?.drained === true;
        if (!drained?.drained) {
          fail(ERROR_CODES.RESOURCE_BUSY, "调度任务未能在限定时间内安全结束", { retryable: true });
        }
      } else {
        await this.runtime.scheduler.stop();
        schedulerDrained = true;
      }
      await this.runtime.lifecycle?.checkpoint?.();
      this.events.publish("agent.readyForUpdate", {});
      return { ready: true, committed: true, ...this._getActivity() };
    } catch (error) {
      // 准备更新是事务式状态切换：备份、checkpoint 或 drain 任一步失败，都不能
      // 把 Agent 留在“拒绝写入但又不会安装”的半停机状态。
      const recoveryErrors = [];
      if (monitorStopped) {
        try {
          this.runtime.restartStatusMonitor?.();
        } catch (recoveryError) {
          recoveryErrors.push(recoveryError);
        }
      }
      if (schedulerWasRunning && schedulerDrained) {
        try {
          await this.runtime.scheduler.start();
        } catch (recoveryError) {
          recoveryErrors.push(recoveryError);
        }
      }
      this.draining = false;
      if (recoveryErrors.length && error && typeof error === "object") {
        error.recoveryError = new AggregateError(recoveryErrors, "恢复更新前运行状态失败");
      }
      throw error;
    }
  }

  _shutdown(params) {
    const activity = this._getActivity();
    if (activity.blockers.length && params.force !== true) {
      fail(ERROR_CODES.RESOURCE_BUSY, "仍有 Chrome 窗口或关键任务正在运行，不能退出全部", {
        retryable: true,
        details: { blockers: activity.blockers },
      });
    }
    this.draining = true;
    this.events.publish("agent.draining", { reason: params.reason ?? "shutdown" });
    setTimeout(() => {
      Promise.resolve(this.runtime.lifecycle?.shutdown?.({ reason: params.reason ?? "shutdown" }))
        .catch((error) => this.runtime.reportBackgroundError?.(error));
    }, 25).unref?.();
    return { accepted: true };
  }

  _accountsList() {
    const context = accountViewContext(this.runtime);
    return this.runtime.store.getAccounts()
      .map((account) => publicAccount(account, this.runtime, context));
  }

  _environmentsGet(params) {
    const accountId = requireId(params, "accountId");
    const account = this.runtime.store.getAccount(accountId);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    const configuration = this.runtime.store.getAccountEnvironment(accountId);
    const group = account.groupId ? this.runtime.store.getGroup(account.groupId) : null;
    // Queries do not run public probes or mutate automatically detected settings.
    const { region, needsProbe } = previewGroupRegion(group);
    const next = environmentSnapshot({ account, environment: configuration, group, region });
    const running = this.runtime.getBrowserEnvironmentSnapshots(accountId);
    return { configuration, next, running, probePending: configuration.mode === "inherit" && needsProbe,
      pending: running.some(current => environmentPending(current, next)) };
  }

  _environmentsUpdate(params) {
    const accountId = requireId(params, "accountId");
    const next = validateFixedEnvironment(params);
    this.runtime.store.updateAccountEnvironment(accountId, next, params.expectedVersion);
    return this._environmentsGet({ accountId });
  }

  _environmentsReset(params) {
    const accountId = requireId(params, "accountId");
    this.runtime.store.updateAccountEnvironment(accountId, { mode: "inherit" }, params.expectedVersion);
    return this._environmentsGet({ accountId });
  }

  async _validatedGroup(groupId) {
    if (!groupId) return null;
    const group = this.runtime.store.getGroup(groupId);
    if (!group) fail(ERROR_CODES.VALIDATION_FAILED, "分组不存在，请重新选择");
    if (!group.proxyId) return group;
    const node = this.runtime.proxies.getNodes().find((item) => item.id === group.proxyId);
    if (!node || node.missing || !node.enabled) {
      fail(ERROR_CODES.PROXY_UNAVAILABLE, "分组绑定的代理节点不存在、失效或已停用");
    }
    return group;
  }

  async _accountsCreate(params) {
    const patch = validateAccountPatch(params, {});
    const groupId = patch.groupId || null;
    const selected = await this._validatedGroup(groupId);
    const selectedProxyId = selected?.proxyId ?? null;
    if (selectedProxyId) {
      let ready;
      try {
        ready = await this.runtime.proxies.ensureRunning();
      } catch (error) {
        throw new ApplicationError(ERROR_CODES.PROXY_UNAVAILABLE, `分组代理无法启动：${error.message || error}`, {
          cause: error,
        });
      }
      if (!ready?.running) fail(ERROR_CODES.PROXY_UNAVAILABLE, "分组代理未能启动");
      const latest = await this._validatedGroup(groupId);
      if (latest.proxyId !== selectedProxyId) {
        fail(ERROR_CODES.PROXY_UNAVAILABLE, "分组代理在创建过程中发生变化，请重试");
      }
    }
    const account = await this.runtime.store.addAccount({ ...patch, groupId });
    // 新账号必须立刻进排期表：调度的计时只有 ScheduleClock 一套，没人给它排
    // nextAt 就永远不会被 onDue 触发。
    if (account.enabled !== false) this.runtime.scheduleAccount?.(account.id);
    this.runtime.bumpConfigEpoch?.();
    const result = publicAccount(account, this.runtime);
    this.events.publish("account.changed", result);
    return result;
  }

  async _accountsUpdate(params) {
    const id = requireId(params);
    const current = this.runtime.store.getAccount(id);
    if (!current) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    const patch = validateAccountPatch(params.patch ?? params, current);
    delete patch.id;
    if (Object.hasOwn(patch, "groupId")) await this._validatedGroup(patch.groupId);
    const updated = this.runtime.store.updateAccount(id, patch);
    if (Object.hasOwn(patch, "enabled")) {
      // 启用即排期，停用即撤期，并复验已排队的条目（停用的账号不该继续等着跑）。
      if (updated.enabled) this.runtime.scheduleAccount?.(id);
      else this.runtime.unscheduleAccount?.(id);
    }
    this.runtime.bumpConfigEpoch?.();
    const result = publicAccount(updated, this.runtime);
    this.events.publish("account.changed", result);
    return result;
  }

  _accountsRemove(params) {
    const id = requireId(params);
    const account = this.runtime.store.getAccount(id);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    if (this.runtime.isBusy(id) || this.runtime.isHeld(id)) {
      fail(ERROR_CODES.RESOURCE_BUSY, "账号正在使用中，请先关闭窗口或等待任务结束", { retryable: true });
    }
    const profileAction = String(params.profileAction ?? params.profile ?? "detach");
    assertInput(["detach", "archive", "purge"].includes(profileAction), "profileAction 必须是 detach、archive 或 purge");
    const profile = this.runtime.profileManager.removeAccountWithProfile(
      account,
      profileAction,
      () => {
        const removed = this.runtime.store.removeAccount(id);
        if (removed) this.runtime.deleteCachedStatus(id);
        return removed;
      },
      this.runtime.store.getAccounts()
    );
    this.runtime.unscheduleAccount?.(id);
    this.runtime.bumpConfigEpoch?.();
    this.events.publish("account.removed", { id, profile });
    return { ok: true, profile };
  }

  _accountsGetStatus(params) {
    const id = requireId(params);
    const account = this.runtime.store.getAccount(id);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    return publicStatus(account, this.runtime.getCachedStatus(id), this.runtime.accountPlans);
  }

  _accountsRefreshStatus(params) {
    const id = requireId(params);
    const account = this.runtime.store.getAccount(id);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    const proxyId = Object.hasOwn(params, "proxyId") ? requireId(params, "proxyId") : null;
    if (proxyId) {
      this._requireCheckProxy(proxyId);
      if (!this.runtime.enqueue) fail(ERROR_CODES.INTERNAL, "指定节点巡检需要后台队列");
    }
    if (this.runtime.enqueue) {
      return this._enqueueInspection(id, proxyId);
    }
    // 没有后台队列的入口（旧 CLI / 测试替身）保留直连路径。
    return this.operations.create(
      "account-status-refresh",
      async ({ update }) => {
        const result = await this.runtime.refreshAccount(account, { accountPlans: this.runtime.accountPlans });
        const value = publicStatus(this.runtime.store.getAccount(id) ?? account, result, this.runtime.accountPlans);
        this.events.publish("accountStatus.changed", value);
        const failure = statusRefreshFailure(result);
        if (failure) {
          update({ state: "failed", message: failure, result: value, blocksUpdate: false });
        }
        return value;
      },
      { resourceId: id }
    );
  }

  _requireCheckProxy(proxyId) {
    const node = this.runtime.proxies.getNodes().find(({ id }) => id === proxyId);
    if (!node || node.enabled === false || node.missing) fail(ERROR_CODES.PROXY_UNAVAILABLE, "所选节点不可用");
  }

  _enqueueInspection(id, proxyId, autoRelogin = false) {
    return this.runtime.enqueue({
      accountId: id,
      workKind: "status-check",
      kind: "account-status-refresh",
      dedupeParams: {
        ...(this.runtime.accountPlans ? { captureAccessToken: true } : {}),
        ...(proxyId ? { proxyId } : {}),
        ...(autoRelogin ? { autoRelogin: true } : {}),
      },
      message: "等待状态检查",
    });
  }

  _enqueueRelogin(id, proxyId, { force = false, headless = null } = {}) {
    return this.runtime.enqueue({
      accountId: id,
      workKind: "account-relogin",
      kind: "account-relogin-item",
      dedupeParams: {
        ...(this.runtime.accountPlans ? { captureAccessToken: true } : {}),
        ...(proxyId ? { proxyId } : {}),
        ...(force ? { force: true } : {}),
        ...(typeof headless === "boolean" ? { headless } : {}),
      },
      message: "等待自动重登",
    });
  }

  _runQueuedAccountBatch({ ids, proxyId, kind, verb, queueMissingMessage, enqueueOne, failureText }) {
    if (proxyId) this._requireCheckProxy(proxyId);
    if (!this.runtime.enqueue) fail(ERROR_CODES.INTERNAL, queueMissingMessage);
    if (
      this.operations
        .listActive()
        .some(({ kind: activeKind }) => activeKind === "account-inspection" || activeKind === "account-relogin")
    ) {
      fail(ERROR_CODES.RESOURCE_BUSY, "已有巡检任务或自动重登任务在执行，请等待完成");
    }

    return this.operations.create(
      kind,
      async ({ update }) => {
        const batch = accountCheckReporter(ids, update, verb);
        await Promise.all(
          ids.map(async (id) => {
            let detail;
            try {
              if (!this.runtime.store.getAccount(id)) {
                detail = "账号已删除";
              } else {
                const operation = enqueueOne(id);
                const settled = await this.operations.waitForTerminal(operation.id);
                detail = failureText(settled ?? operation);
              }
            } catch (error) {
              detail = normalizeApplicationError(error).message;
            }
            batch.report(id, detail);
          })
        );
        if (this.draining) {
          update({ state: "cancelled", stage: null, message: `Agent 正在退出，${verb}已中断`, blocksUpdate: false });
          return;
        }
        return batch.result();
      },
      { stage: "queued", message: `等待${verb} ${ids.length} 个账号`, progress: 0 }
    );
  }

  _accountsInspect(params) {
    const ids = requireAccountIds(params.ids);
    const proxyId = Object.hasOwn(params, "proxyId") ? requireId(params, "proxyId") : null;
    const autoRelogin = params.autoRelogin === true;
    return this._runQueuedAccountBatch({
      ids,
      proxyId,
      kind: "account-inspection",
      verb: "巡检",
      queueMissingMessage: "批量巡检需要后台队列",
      enqueueOne: (id) => this._enqueueInspection(id, proxyId, autoRelogin),
      failureText: inspectionFailure,
    });
  }

  _accountsRelogin(params) {
    const ids = requireAccountIds(params.ids);
    const proxyId = Object.hasOwn(params, "proxyId") ? requireId(params, "proxyId") : null;
    const force = params.force === true;
    const headless =
      typeof params.headless === "boolean"
        ? params.headless
        : this.runtime.mailCredentials?.getSettings?.().reloginHeadless ?? null;
    return this._runQueuedAccountBatch({
      ids,
      proxyId,
      kind: "account-relogin",
      verb: "自动重登",
      queueMissingMessage: "批量自动重登需要后台队列",
      enqueueOne: (id) => this._enqueueRelogin(id, proxyId, { force, headless }),
      failureText: (operation) => {
        if (operation?.state !== "succeeded") {
          return operation?.error?.message || operation?.message || "自动重登失败";
        }
        return statusRefreshFailure(operation.result);
      },
    });
  }

  _requireMailCredentials() {
    if (!this.runtime.ipcAuthToken || !this.runtime.mailCredentials) {
      fail(ERROR_CODES.INTERNAL, "请通过桌面应用连接到已认证的 Agent");
    }
    return this.runtime.mailCredentials;
  }

  _accountsSetCredentials(params) {
    const id = requireId(params, "id");
    const existing = this.runtime.store.getAccount(id);
    if (!existing) fail(ERROR_CODES.NOT_FOUND, "账号不存在");

    let nextEmail;
    if (Object.hasOwn(params, "email")) {
      if (params.email === null || params.email === "") {
        nextEmail = null;
      } else {
        assertInput(typeof params.email === "string", "email 必须是字符串或 null");
        const trimmed = params.email.trim();
        assertInput(!trimmed || /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(trimmed), "邮箱格式无效");
        nextEmail = trimmed || null;
      }
    }

    const creds = this._requireMailCredentials();
    if (Object.hasOwn(params, "password") || Object.hasOwn(params, "totpSecret")) {
      creds.setAccountCredentials(id, {
        ...(Object.hasOwn(params, "password") ? { password: params.password } : {}),
        ...(Object.hasOwn(params, "totpSecret") ? { totpSecret: params.totpSecret } : {}),
      });
    }

    const updated =
      nextEmail !== undefined
        ? this.runtime.store.updateAccount(id, { email: nextEmail })
        : this.runtime.store.getAccount(id);
    const result = publicAccount(updated, this.runtime);
    this.events.publish("account.changed", result);
    return result;
  }

  cancelAccountQuery() {
    this.accountQueryAbort?.abort("Agent 正在退出");
  }

  _requireAccountPlans() {
    if (!this.runtime.ipcAuthToken || !this.runtime.accountPlans) {
      fail(ERROR_CODES.INTERNAL, "请通过桌面应用连接到已认证的 Agent");
    }
    return this.runtime.accountPlans;
  }

  _accountsReadAccessTokens(params) {
    const plans = this._requireAccountPlans();
    const ids = requireAccountIds(params.ids);
    assertInput(ids.length <= 100, "单次读取最多支持 100 个账号");
    // 只在显式请求时读取。此方法不经过持久化命令回执，也不发布事件。
    return { tokens: ids.map((id) => plans.getToken(id)?.token).filter(Boolean) };
  }

  _accountsCheckPlans(params) {
    return this._accountsQuery(params, false);
  }

  _accountsQuery(params, promoOnly) {
    const plans = this._requireAccountPlans();
    const ids = requireAccountIds(params.ids);
    const proxyId = requireId(params, "proxyId");
    this._requireCheckProxy(proxyId);
    const single = !promoOnly && params.single === true;
    if (single) assertInput(ids.length === 1, "单账号查询只能选择一个账号");
    if (this.accountQueryAbort) fail(ERROR_CODES.RESOURCE_BUSY, "已有账号查询在执行，请等待完成");

    const subject = promoOnly ? "优惠" : "套餐";
    const kind = promoOnly ? "account-promo-check" : single ? "account-plan-check-single" : "account-plan-check";
    const controller = new AbortController();
    this.accountQueryAbort = controller;
    return this.operations.create(kind, async ({ update }) => {
      const signal = controller.signal;
      const batch = accountCheckReporter(ids, update, "查询");
      try {
        throwIfCancelled(signal);
        const candidates = ids.filter((id) => {
          if (!this.runtime.store.getAccount(id)) batch.report(id, "账号已删除");
          else if (!plans.getToken(id)) batch.report(id, "缺少 accessToken，请先巡检");
          else return true;
          return false;
        });
        if (candidates.length) {
          const query = this.runtime.proxies.withPlanProxy(proxyId, signal, async (proxyUrl) => {
            const client = this.runtime.createPlanClient(proxyUrl, signal);
            let cursor = 0;
            const worker = async () => {
              while (cursor < candidates.length) {
                throwIfCancelled(signal);
                const id = candidates[cursor++];
                let detail;
                let eligibility;
                try {
                  const credential = plans.getToken(id);
                  if (!credential) {
                    detail = "账号或 accessToken 已变更，请重新巡检";
                  } else {
                    const result = await client.check(credential.token, { promoOnly });
                    throwIfCancelled(signal);
                    if (promoOnly) {
                      if (plans.getToken(id)?.sealed !== credential.sealed) {
                        detail = "账号或 accessToken 已变更，请重新查询";
                      } else {
                        const promo = result.promo ?? { ok: false, detail: result.detail };
                        this.events.publish("accountStatus.changed", {
                          id, ...publicPromo(this.runtime.setCachedPromo(id, promo)),
                        });
                        if (promo.ok) eligibility = promo.eligibility;
                        else detail = promo.detail || "未能确认优惠资格";
                      }
                    } else if (!plans.savePlan(id, credential.sealed, result)) {
                      detail = "账号或 accessToken 已变更，请重新查询";
                    } else {
                      const promo = result.promo ? this.runtime.setCachedPromo(id, result.promo) : null;
                      this.events.publish("accountStatus.changed", {
                        id,
                        ...plans.getPlan(id),
                        ...(promo ? publicPromo(promo) : {}),
                      });
                      detail = result.detail;
                    }
                  }
                } catch {
                  throwIfCancelled(signal);
                  detail = `${subject}查询或保存结果失败`;
                }
                batch.report(id, detail, eligibility);
                if (cursor < candidates.length) await cancellableSleep(400, signal);
              }
            };
            try {
              const workers = await Promise.allSettled(Array.from({ length: Math.min(2, candidates.length) }, worker));
              const failure = workers.find(({ status }) => status === "rejected");
              if (failure) throw failure.reason;
            } finally {
              client.close();
            }
          });
          await raceSignal(query, signal);
        }
        return batch.result();
      } catch (error) {
        if (signal.aborted) {
          update({ state: "cancelled", stage: null, message: signal.reason, blocksUpdate: false });
          return;
        }
        const pending = batch.pending();
        if (pending.length === 0) throw error;
        const detail = normalizeApplicationError(error).message;
        for (const id of pending) batch.report(id, detail);
        return batch.result();
      } finally {
        this.accountQueryAbort = null;
      }
    }, { resourceId: ids.length === 1 ? ids[0] : null, stage: "queued", message: `等待查询 ${ids.length} 个账号的${subject}`, progress: 0 });
  }

  _accountsRunNow(params) {
    const id = requireId(params);
    const account = this.runtime.store.getAccount(id);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    if (this.runtime.enqueue) {
      // 不再前置 RESOURCE_BUSY：队列的去重与意图提升负责这件事。连点同一个账号会
      // 命中现有条目并把它提升为用户触发，而不是报"正在执行其他操作"。
      return this.runtime.enqueue({
        accountId: id,
        workKind: "account-run",
        kind: "account-run",
        message: "等待立即运行",
      });
    }
    if (this.runtime.isBusy(id) || this.runtime.isHeld(id)) {
      fail(ERROR_CODES.RESOURCE_BUSY, "账号正在执行其他浏览器操作", { retryable: true });
    }
    return this.operations.create(
      "account-run",
      async ({ update }) => {
        update({ stage: "browser", message: "正在启动 Chrome 并检查会话" });
        const result = await this.runtime.runOnce(account, {
          headless: this.runtime.store.getSettings().headless,
        });
        update({ stage: "record", message: "正在写入运行记录" });
        this.runtime.recordConversation(id, result);
        this.events.publish("account.changed", publicAccount(
          this.runtime.store.getAccount(id) ?? account,
          this.runtime
        ));
        if (!result?.ok) {
          const normalized = normalizeApplicationError(
            Object.assign(new Error(result?.reason || "自动对话执行失败"), {
              code: result?.code,
            })
          );
          normalized.details = { ...(normalized.details ?? {}), result };
          throw normalized;
        }
        return result;
      },
      { resourceId: id }
    );
  }

  /**
   * 选择器自检。ChatGPT 改版后自动对话会以"找不到输入框"失败，界面上和账号被限
   * 制、代理故障长得一样。这个方法给出明确结论：哪一组选择器失效、影响什么。
   *
   * 默认只读探测，不在账号里留下对话；deep 为 true 时会真发一条短消息，才能
   * 验证停止按钮和回复正文两组。
   */
  _accountsCheckSelectors(params) {
    const id = requireId(params);
    const account = this.runtime.store.getAccount(id);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    if (Object.hasOwn(params ?? {}, "deep")) {
      assertInput(typeof params.deep === "boolean", "deep 必须是布尔值");
    }
    const deep = params?.deep === true;
    if (this.runtime.enqueue) {
      // depth 进 dedupeParams：page 与 conversation 是两件不同的事，不能互相合并。
      return this.runtime.enqueue({
        accountId: id,
        workKind: "selector-check",
        kind: "account-selector-check",
        dedupeParams: { depth: deep ? "conversation" : "page" },
        message: "等待选择器自检",
      });
    }
    if (this.runtime.isBusy(id) || this.runtime.isHeld(id)) {
      fail(ERROR_CODES.RESOURCE_BUSY, "账号正在执行其他浏览器操作", { retryable: true });
    }
    return this.operations.create(
      "account-selector-check",
      async ({ update }) => {
        update({ stage: "browser", message: "正在启动 Chrome 并检查会话" });
        const result = await this.runtime.checkSelectors(account, {
          headless: this.runtime.store.getSettings().headless,
          depth: deep ? "conversation" : "page",
        });
        if (!result?.ok) {
          const normalized = normalizeApplicationError(
            Object.assign(new Error(result?.summary || result?.reason || "选择器自检失败"), {
              code: result?.code,
            })
          );
          normalized.details = { ...(normalized.details ?? {}), result };
          throw normalized;
        }
        // Operation 是 Desktop 查看自检结论的载体；只把摘要塞在 result 里，任务页
        // 会一直停留在“正在检查”，用户看不到 fallback/degraded 等关键信号。
        update({ stage: "complete", message: result.summary || "选择器自检完成" });
        return result;
      },
      { resourceId: id }
    );
  }

  _historyQuery(params) {
    const accountId = requireId(params, "accountId");
    const entries = this.runtime.readHistory(accountId, safeLimit(params.limit));
    const conversations = this.runtime.store.getConversations();
    return (Array.isArray(entries) ? entries : [])
      .map((entry) => publicHistoryEntry(entry, conversations));
  }

  _historyListAccounts() {
    return this.runtime.listHistoryAccounts?.() ?? [];
  }

  _browserStartLogin(params) {
    const accountId = requireId(params, "accountId");
    const account = this.runtime.store.getAccount(accountId);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    assertInput(params.force === undefined || typeof params.force === "boolean", "force 必须是布尔值");
    assertInput(params.closeOnSuccess === undefined || typeof params.closeOnSuccess === "boolean", "closeOnSuccess 必须是布尔值");
    assertInput(params.checkPromoOnSuccess === undefined || typeof params.checkPromoOnSuccess === "boolean", "checkPromoOnSuccess 必须是布尔值");
    return this.operations.create(
      "account-login",
      async ({ update }) => {
        const started = await this.runtime.startLogin(
          account,
          {
            force: params.force === true,
            closeOnSuccess: params.closeOnSuccess !== false,
            checkPromoOnSuccess: params.checkPromoOnSuccess === true,
          },
          {
            acquireInteractiveChrome: this.runtime.acquireInteractiveChrome,
            accountPlans: this.runtime.accountPlans,
            getAccount: (id) => this.runtime.store.getAccount(id),
            updateAccount: (id, patch) => this.runtime.store.updateAccount(id, patch),
            ...(this.runtime.setCachedStatus ? { setCachedStatus: this.runtime.setCachedStatus } : {}),
          }
        );
        if (started.status === "failed") throw loginFailure(started);
        let task = this.runtime.getLoginTask(started.taskId) ?? started;
        while (task && !TERMINAL_LOGIN_STATUSES.has(task.status)) {
          update({
            state: task.status === "waiting" ? "waiting_user" : "running",
            stage: task.status,
            message: task.message ?? null,
          });
          await this.runtime.sleep(this.runtime.loginPollMs);
          task = this.runtime.getLoginTask(started.taskId);
        }
        if (!task) fail(ERROR_CODES.NOT_FOUND, "登录任务不存在");
        // 必须发完整的账号视图：直接发 store 里的原始记录会让管理端收到一个
        // 没有状态、出口和轮换字段的账号，界面上刚登录成功的账号反而变空；
        // 失败/超时且此前执行过清理或探测时，也要把最新的状态与 Token 变更推给界面。
        const latest = this.runtime.store.getAccount(accountId);
        if (latest) this.events.publish("account.changed", publicAccount(latest, this.runtime));
        if (task.status === "success") {
          update({ stage: "complete", message: task.message ?? "登录成功" });
          return task;
        }
        if (task.status === "timeout") {
          update({ state: "timed_out", message: task.message ?? "登录超时", result: task });
          return task;
        }
        throw loginFailure(task);
      },
      { resourceId: accountId }
    );
  }

  _browserGetTask(params) {
    const taskId = requireId(params, "taskId");
    const task = this.runtime.getLoginTask(taskId);
    if (!task) fail(ERROR_CODES.NOT_FOUND, "登录任务不存在");
    return task;
  }

  _browserOpenPage(params) {
    const accountId = requireId(params, "accountId");
    const account = this.runtime.store.getAccount(accountId);
    if (!account) fail(ERROR_CODES.NOT_FOUND, "账号不存在");
    return this.operations.create(
      "open-page-start",
      async ({ update }) => {
        update({
          stage: "browser",
          message: "正在结束该账号的后台任务并打开可见 Chrome",
        });
        const result = await this.runtime.openPageForAccount(account, params.url, {
          acquireInteractiveChrome: this.runtime.acquireInteractiveChrome,
        });
        if (!result?.ok) {
          if (result?.alreadyOpen) {
            throw new ApplicationError(
              ERROR_CODES.ALREADY_OPEN,
              result?.message || "该账号已有打开的窗口"
            );
          }
          throw normalizeApplicationError(
            Object.assign(new Error(result?.message || "网页打开失败"), {
              code: result?.code,
            })
          );
        }
        // 打开与关闭都由 openPage 的观察者发事件（见 _subscribeRuntime），
        // 这里不再自己轮询 getOpenPages 猜测窗口何时被用户关掉。
        update({ stage: "ready", message: result.message ?? "Chrome 窗口已打开" });
        return { accountId, ...result };
      },
      { resourceId: accountId }
    );
  }

  async _browserClosePage(params) {
    const accountId = requireId(params, "accountId");
    const ok = await this.runtime.closePageForAccount(accountId);
    return { ok };
  }

  _browserListOpenPages() {
    return this.runtime.getOpenPages();
  }

  _groupsList() {
    return this.runtime.store.getGroups().map((group) => {
      if (group.tzManual || !group.timezone) return group;
      const expectedLocale = localeForTimezone(group.timezone);
      if (!expectedLocale || expectedLocale === group.locale) return group;
      return this.runtime.store.saveDetectedRegion?.(group.id, { locale: expectedLocale }) ?? {
        ...group,
        locale: expectedLocale,
      };
    });
  }

  _probeGroupRegion(group) {
    if (!group?.proxyId || group.timezone || typeof this.runtime.resolveRegionForAccount !== "function") {
      return;
    }
    // 新建分组还没有成员账号，也应立即探测绑定节点。地区解析只需要 groupId；
    // 使用内部占位 id 不会创建账号或进入调度。
    void this.runtime.resolveRegionForAccount({
      id: `group-probe:${group.id}`,
      groupId: group.id,
    }).catch((error) => this.runtime.reportBackgroundError?.(error));
  }

  async _groupsCreate(params) {
    await this._validatedProxyId(params.proxyId);
    const group = this.runtime.store.addGroup(params.name, params.proxyId, {
      timezone: params.timezone,
      locale: params.locale,
    });
    if (group.proxyId) await this.runtime.proxies.reconcile();
    this.events.publish("group.changed", group);
    this._probeGroupRegion(group);
    return group;
  }

  async _groupsUpdate(params) {
    const id = requireId(params);
    const previous = this.runtime.store.getGroup(id);
    if (!previous) fail(ERROR_CODES.NOT_FOUND, "分组不存在");
    const patch = requireObject(params.patch ?? {});
    const allowed = new Set(["name", "proxyId", "timezone", "locale"]);
    const unknown = Object.keys(patch).find((key) => !allowed.has(key));
    assertInput(!unknown, `不允许更新分组字段：${unknown}`);
    if (Object.hasOwn(patch, "proxyId")) await this._validatedProxyId(patch.proxyId);
    const group = this.runtime.store.updateGroup(id, patch);
    if (Object.hasOwn(patch, "proxyId") && previous.proxyId !== group.proxyId) {
      await this.runtime.proxies.reconcile();
    }
    this.runtime.bumpConfigEpoch?.();
    this.events.publish("group.changed", group);
    if (Object.hasOwn(patch, "proxyId")) this._probeGroupRegion(group);
    return group;
  }

  async _validatedProxyId(proxyId) {
    if (!proxyId) return null;
    const node = this.runtime.proxies.getNodes().find((item) => item.id === proxyId);
    if (!node || node.missing || !node.enabled) {
      fail(ERROR_CODES.PROXY_UNAVAILABLE, "代理节点不存在、失效或已停用");
    }
    return node;
  }

  async _groupsRemove(params) {
    const id = requireId(params);
    const previous = this.runtime.store.getGroup(id);
    if (!previous) fail(ERROR_CODES.NOT_FOUND, "分组不存在");
    this.runtime.store.removeGroup(id);
    if (previous.proxyId) await this.runtime.proxies.reconcile();
    this.events.publish("group.changed", { id, removed: true });
    return { ok: true };
  }

  _proxiesGetState() {
    return {
      nodes: this.runtime.proxies.getNodes(),
      status: this.runtime.proxies.status(),
      subscription: this.runtime.proxies.getSubscriptionInfo?.() ?? null,
      ...(this.runtime.proxies.getSubscriptions ? { subscriptions: this.runtime.proxies.getSubscriptions() } : {}),
      runtime: this.runtime.proxies.getMihomoInfo?.() ?? null,
      ...(this.runtime.proxies.getNetworkConfig ? { network: this.runtime.proxies.getNetworkConfig() } : {}),
    };
  }

  async _networkUpdateConfig(params) {
    const assertIdle = () => {
      assertInput(!this.draining, "Agent 正在退出或更新，请稍后保存");
      if (this._getActivity().blockers.length || this.runtime.browserRuns?.listActive?.().length) {
        fail(ERROR_CODES.RESOURCE_BUSY, "请先关闭账号、临时窗口和 iCloud 浏览器，并等待运行任务结束，再保存网络配置", { retryable: true });
      }
    };
    let result;
    try {
      result = await this.runtime.proxies.setNetworkConfig(params, { assertIdle });
    } catch (error) {
      // The manager has restored its saved setting. Replace any candidate
      // snapshot published by concurrent proxy work, preserving the save error.
      try { this.events.publish("proxyState.changed", this._proxiesGetState()); } catch { /* Keep the original error. */ }
      throw error;
    }
    this.runtime.clearRegionCache();
    this.runtime.bumpConfigEpoch?.();
    this.events.publish("proxyState.changed", this._proxiesGetState());
    return result;
  }

  _proxyOperation(kind, resourceId, action, options = {}) {
    return this.operations.create(
      kind,
      async (controls) => {
        try {
          const result = await action(controls);
          this.events.publish("proxyState.changed", this._proxiesGetState());
          return result;
        } catch (error) {
          // 订阅已落库而应用链路失败时，也要展示新的节点和 missing 状态。
          try { this.events.publish("proxyState.changed", this._proxiesGetState()); } catch { /* 保留原始失败 */ }
          throw error;
        }
      },
      { resourceId, ...options }
    );
  }

  _subscriptionOptions(update) {
    return {
      onApply: () => {
        assertInput(!this.draining, "Agent 正在退出或更新，请稍后重试");
        update({ stage: "reconcile", message: "正在应用订阅节点", progress: 0.8 });
      },
      assertIdle: () => {
        const subscriptionKinds = new Set(["proxy-import", "proxy-refresh", "proxy-subscription-edit", "proxy-subscription-remove"]);
        const busy = this._getActivity().blockers.some((item) =>
          item.kind !== "operation" || !subscriptionKinds.has(item.detail.kind));
        if (busy || this.runtime.browserRuns?.listActive?.().length) {
          fail(ERROR_CODES.RESOURCE_BUSY, "此更新会改变正在使用的代理配置，请关闭浏览器窗口并等待运行任务结束后重试", { retryable: true });
        }
      },
      bindingLabels: (id) => {
        const labels = this.runtime.store.getGroups().filter((group) => group.proxyId === id).map((group) => `分组「${group.name}」`);
        for (const window of this.runtime.temporaryWindows?.list() ?? []) {
          if (window.proxyId === id) labels.push(`临时窗口「${window.name}」`);
        }
        const network = this.runtime.proxies.getNetworkConfig?.().config;
        if (network?.mode === "relay" && network.relayProxyId === id) labels.push("网络中转");
        return labels;
      },
    };
  }

  _subscriptionOperation(kind, resourceId, action) {
    return this._proxyOperation(kind, resourceId, async ({ update }) => {
      update({ stage: "download", message: "正在处理订阅", progress: 0.1 });
      const result = await action(this._subscriptionOptions(update));
      if (result.routesChanged) {
        this.runtime.clearRegionCache();
        this.runtime.bumpConfigEpoch?.();
      }
      return result;
    }, { stage: "queued", message: "等待处理订阅", blocksUpdate: true });
  }

  _proxiesImport(params) {
    assertInput(typeof params.url === "string" && params.url.trim(), "订阅地址不能为空");
    return this._proxyOperation(
      "proxy-import",
      null,
      async ({ update }) => {
        update({ stage: "download", message: "正在下载并解析订阅", progress: 0.1 });
        let result;
        try { result = await this.runtime.proxies.importSubscription(params.url, this._subscriptionOptions(update)); }
        finally { this.runtime.clearRegionCache(); }
        update({ stage: "reconcile", message: "正在应用新的节点列表", progress: 0.8 });
        return result;
      },
      { stage: "queued", message: "等待导入订阅" }
    );
  }

  _proxiesImportCustom(params) {
    assertInput(typeof params.input === "string" && params.input.trim(), "代理内容不能为空");
    return this._proxyOperation("proxy-custom-import", null, async () => {
      const result = await this.runtime.proxies.importCustom(params.input, params.protocol);
      this.runtime.clearRegionCache();
      return result;
    }, { stage: "queued", message: "等待导入自定义代理" });
  }

  _proxiesRefresh() {
    return this._proxyOperation(
      "proxy-refresh",
      null,
      async ({ update }) => {
        update({ stage: "download", message: "正在刷新订阅", progress: 0.1 });
        let result;
        try { result = await this.runtime.proxies.refreshSubscription(this._subscriptionOptions(update)); }
        finally { this.runtime.clearRegionCache(); }
        update({ stage: "reconcile", message: "正在应用新的节点列表", progress: 0.8 });
        return result;
      },
      { stage: "queued", message: "等待刷新订阅" }
    );
  }

  _proxiesSetDirectory(params) {
    return this._proxyOperation("proxy-runtime-directory", null, () =>
      this.runtime.proxies.setClashVergeDirectory(params.directory ?? params.clashVergeDir)
    );
  }

  _proxiesSetNodeEnabled(params) {
    const id = requireId(params);
    assertInput(typeof params.enabled === "boolean", "enabled 必须是布尔值");
    return this._proxyOperation("proxy-node-toggle", id, async () => {
      const node = await this.runtime.proxies.setNodeEnabled(id, params.enabled);
      if (!node) fail(ERROR_CODES.NOT_FOUND, "代理节点不存在");
      this.runtime.bumpConfigEpoch?.();
      return node;
    });
  }

  _proxiesSetNodeDirectOutbound(params) {
    assertInput(typeof params.directOutbound === "boolean", "directOutbound 必须是布尔值");
    const hasIds = Array.isArray(params.ids);
    const hasId = typeof params.id === "string" && params.id.trim().length > 0;
    assertInput(hasId !== hasIds, "请提供单个节点 id 或节点列表 ids");
    const target = hasIds ? params.ids : requireId(params);
    if (hasIds) {
      assertInput(
        target.length > 0 && target.every((item) => typeof item === "string" && item.trim().length > 0),
        "ids 必须是非空节点 ID 数组"
      );
    }
    const assertIdle = () => {
      assertInput(!this.draining, "Agent 正在退出或更新，请稍后重试");
      const busy = this._getActivity().blockers.some(
        (item) => item.kind !== "operation" || item.detail.kind !== "proxy-node-direct-outbound"
      );
      if (busy || this.runtime.browserRuns?.listActive?.().length) {
        fail(
          ERROR_CODES.RESOURCE_BUSY,
          "此节点正被分组或临时窗口使用，切换出站策略会重启代理边车；请先关闭浏览器窗口并等待运行任务结束后重试",
          { retryable: true }
        );
      }
    };
    return this._proxyOperation("proxy-node-direct-outbound", hasId ? target : null, async () => {
      const result = await this.runtime.proxies.setNodeDirectOutbound(target, params.directOutbound, { assertIdle });
      if (!result) fail(ERROR_CODES.NOT_FOUND, "代理节点不存在");
      this.runtime.clearRegionCache?.();
      this.runtime.bumpConfigEpoch?.();
      return result;
    });
  }

  _proxiesTestNode(params) {
    const id = requireId(params);
    return this._proxyOperation(
      "proxy-node-test",
      id,
      async () => {
        const result = await this.runtime.proxies.testNode(id);
        this.events.publish("proxyNode.tested", { id, ...result });
        return result;
      },
      { stage: "measure", message: "正在启动独立内核测速" }
    );
  }

  _publishProxyReferenceUpdates(nodeIds) {
    const ids = new Set((nodeIds ?? []).filter(Boolean));
    if (!ids.size) return;
    const groups = this.runtime.store.getGroups?.() ?? [];
    const groupIds = new Set(groups.filter((group) => ids.has(group.proxyId)).map((group) => group.id));
    if (groupIds.size) {
      const context = accountViewContext(this.runtime);
      for (const account of this.runtime.store.getAccounts?.() ?? []) {
        if (account.groupId && groupIds.has(account.groupId)) {
          this.events.publish("account.changed", publicAccount(account, this.runtime, context));
        }
      }
    }
    const windows = this.runtime.temporaryWindows;
    if (windows && typeof windows.list === "function" && windows.list().some((window) => ids.has(window.proxyId))) {
      windows.changed?.();
    }
    if (windows && typeof windows.listTrash === "function" && windows.listTrash().some((window) => ids.has(window.proxyId))) {
      windows.trashChanged?.();
    }
  }

  _proxiesTestAll(params = {}) {
    return this._proxyOperation(
      "proxy-test-all",
      params.sourceId ?? null,
      ({ update }) => this.runtime.proxies.testAllNodes({
        scope: params.scope,
        sourceId: params.sourceId,
        ids: params.ids,
        onProgress: ({ done, total, node, result }) => {
          update({
            stage: "measure",
            message: `已测 ${done}/${total} 个节点：${node.name}`,
            progress: total > 0 ? done / total : null,
          });
          this.events.publish("proxyNode.tested", { id: node.id, ...result });
        },
      }),
      { stage: "queued", message: "等待启动独立内核测速" }
    );
  }

  _profileOperation(kind, name, action, options = {}) {
    return this.operations.create(
      kind,
      async (controls) => {
        const result = await action(controls);
        this.events.publish("profile.changed", { kind, name: name ?? null, result });
        return result;
      },
      { resourceId: name ?? null, ...options }
    );
  }

  _profilesScan() {
    const active = this.operations.listActive().find((operation) => operation.kind === "profile-scan");
    if (active) return active;
    return this._profileOperation(
      "profile-scan",
      null,
      ({ update }) => {
        update({ stage: "measure", message: "正在统计 Profile 目录大小", progress: 0.2 });
        return this.runtime.profileManager.scanAsync(this.runtime.store.getAccounts());
      },
      { stage: "queued", message: "等待扫描 Profile" }
    );
  }

  _profilesCleanCache(params) {
    const scope = String(params.scope ?? "all");
    assertInput(["all", "linked", "orphan"].includes(scope), "scope 必须是 all、linked 或 orphan");
    return this._profileOperation(
      "profile-cache-clean",
      params.name,
      ({ update }) => {
        update({
          stage: "clean",
          message: params.name ? `正在清理 ${params.name} 的可重建缓存` : "正在清理可重建缓存",
          progress: 0.2,
        });
        const result = this.runtime.profileManager.cleanCaches(this.runtime.store.getAccounts(), {
          scope,
          name: params.name ? String(params.name) : null,
        });
        return { ...result, scope, name: params.name ? String(params.name) : null };
      },
      { stage: "queued", message: "等待清理 Profile 缓存" }
    );
  }

  _profilesArchiveOrphan(params) {
    const name = requireId(params, "name");
    return this._profileOperation("profile-orphan-archive", name, () =>
      this.runtime.profileManager.archiveOrphan(name, this.runtime.store.getAccounts())
    );
  }

  _profilesRestoreArchive(params) {
    const name = requireId(params, "name");
    return this._profileOperation("profile-archive-restore", name, () =>
      this.runtime.profileManager.restoreArchive(name, this.runtime.store.getAccounts())
    );
  }

  _profilesPurgeArchive(params) {
    const name = requireId(params, "name");
    return this._profileOperation("profile-archive-purge", name, () => this.runtime.profileManager.purgeArchive(name));
  }

  _profilesPurgeOrphan(params) {
    const name = requireId(params, "name");
    return this._profileOperation("profile-orphan-purge", name, () =>
      this.runtime.profileManager.purgeOrphan(name, this.runtime.store.getAccounts())
    );
  }

  _conversationsList() {
    return this.runtime.store.getConversations();
  }

  _conversationsUpsert(params) {
    const name = requireId(params, "name");
    const set = requireObject(params.set ?? {});
    const result = this.runtime.store.saveConversationSet(name, set);
    this.events.publish("conversation.changed", { name, set: result });
    return result;
  }

  _conversationsRemove(params) {
    const name = requireId(params, "name");
    if (!this.runtime.store.removeConversationSet(name)) fail(ERROR_CODES.NOT_FOUND, "会话集不存在");
    this.events.publish("conversation.changed", { name, removed: true });
    return { ok: true };
  }

  _schedulerGetState() {
    return publicSchedulerStatus(this.runtime);
  }

  _schedulerStart() {
    const result = this.runtime.scheduler.start();
    const status = publicSchedulerStatus(this.runtime);
    // 支持订阅的调度器已经通过观察者发过 scheduler.changed；只有不支持
    // subscribe 的实现（旧测试替身）才需要在这里补发，否则会重复。
    if (typeof this.runtime.scheduler.subscribe !== "function") {
      this.events.publish("scheduler.changed", status);
    }
    return { ...status, message: result?.message ?? "调度器已启动" };
  }

  async _schedulerStop() {
    const result = await this.runtime.scheduler.stop();
    const status = publicSchedulerStatus(this.runtime);
    if (typeof this.runtime.scheduler.subscribe !== "function") {
      this.events.publish("scheduler.changed", status);
    }
    return { ...status, message: result?.message ?? "调度器已停止" };
  }

  _settingsGet() {
    return this.runtime.store.getSettings();
  }

  _settingsUpdate(params) {
    const patch = params.patch ?? params;
    const validationError = this.runtime.validateSettingsPatch(patch);
    if (validationError) fail(ERROR_CODES.VALIDATION_FAILED, validationError);
    const settings = this.runtime.store.saveSettings(patch);
    this.runtime.restartStatusMonitor();
    // 排队条目按入队时的 configEpoch 快照运行；不 bump 就永远比不出差异，
    // 停用的账号、失效的代理会带着旧配置继续跑。
    this.runtime.bumpConfigEpoch?.();
    this.events.publish("settings.changed", settings);
    return settings;
  }

  _mailGetSettings() {
    if (!this.runtime.mailCredentials) {
      return {
        imapHost: null,
        imapPort: 993,
        imapTls: true,
        imapUser: null,
        imapPasswordConfigured: false,
        autoReloginDefault: false,
        reloginHeadless: null,
      };
    }
    return this.runtime.mailCredentials.getSettings();
  }

  _mailUpdateSettings(params) {
    const creds = this._requireMailCredentials();
    const patch = params.patch ?? params;
    return creds.updateSettings(patch);
  }

  async _mailTestConnection(params = {}) {
    const saved = this.runtime.mailCredentials?.getImapSecretConfig?.() ?? null;
    const host = Object.hasOwn(params, "imapHost") ? String(params.imapHost || "").trim() : saved?.host || "";
    const port = Object.hasOwn(params, "imapPort") ? params.imapPort : saved?.port ?? 993;
    const tls = Object.hasOwn(params, "imapTls") ? params.imapTls : saved?.tls ?? true;
    const user = Object.hasOwn(params, "imapUser") ? String(params.imapUser || "").trim() : saved?.user || "";
    let password = "";
    if (Object.hasOwn(params, "imapPassword") && params.imapPassword) {
      password = String(params.imapPassword);
    } else if (saved?.password && (!user || user.toLowerCase() === String(saved.user || "").toLowerCase())) {
      password = saved.password;
    }
    return await this.runtime.testImapConnection({ host, port, tls, user, password });
  }

  _operationsGet(params) {
    const id = requireId(params);
    const operation = this.operations.get(id);
    if (!operation) fail(ERROR_CODES.NOT_FOUND, "操作不存在");
    return operation;
  }

  _operationsListActive() {
    return this.operations.listActive();
  }

  /** 含已结束任务的列表：错误中心要能回看最近的失败，而不只有正在跑的。 */
  _operationsList(params = {}) {
    return this.operations.list({
      limit: safeLimit(params.limit, 200),
      includeTerminal: params.includeTerminal !== false,
    });
  }

  /** 队列快照：排队/等待阶段、运行、关闭中、槽位用量与来源分组。 */
  _queueGetSnapshot() {
    const snapshot = this.runtime.queueSnapshot?.();
    if (snapshot) return snapshot;
    // 没有后台队列的入口（旧 CLI / 测试替身）返回一个空但合法的快照。
    return {
      queuedTotal: 0,
      waiting: { queued: 0, workSlot: 0, account: 0, chrome: 0 },
      running: 0,
      closing: 0,
      workSlots: { used: 0, limit: 4 },
      chromeSlots: { used: 0, limit: 4 },
      bySource: {},
      byWorkKind: {},
      admissionPaused: false,
      broker: null,
    };
  }

  /**
   * 活动与最近的 BrowserRun。close_failed 留在 active 并继续占 Chrome 容量，
   * 所以两段必须一起返回，UI 才能解释「后台任务 0 但 Chrome 非 0」。
   */
  _browserRunsList() {
    const registry = this.runtime.browserRuns;
    if (!registry) return { active: [], recent: [], chromeOccupancy: 0, quarantined: [] };
    return {
      active: registry.listActive(),
      recent: registry.listRecent(),
      chromeOccupancy: registry.chromeOccupancy,
      quarantined: this.runtime.listQuarantined?.() ?? [],
    };
  }

  /**
   * 对某个 BrowserRun 精确重试关闭 / 复验。语义不是「从列表里删掉」——禁止用户不经
   * 复验手动清除一个未确认回收的记录。
   */
  async _browserRunsClose(params) {
    const browserRunId = requireId(params, "browserRunId");
    const registry = this.runtime.browserRuns;
    if (!registry) fail(ERROR_CODES.NOT_FOUND, "BrowserRun 注册表不可用");
    const existing = registry.get(browserRunId);
    if (!existing) fail(ERROR_CODES.NOT_FOUND, "BrowserRun 不存在或已结束");
    const run = existing.state === "close_failed"
      ? await registry.recheck(browserRunId)
      : await registry.close(browserRunId, "user-requested");
    return { ok: !!run && run.state === "closed", run: run ?? null };
  }
}

export function createApplicationServices(options = {}) {
  return new ApplicationServices(options);
}
