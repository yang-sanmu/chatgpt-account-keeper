import fs from "node:fs/promises";
import path from "node:path";
import * as log from "../logger.js";
import { ApplicationError, ERROR_CODES } from "../application/errors.js";
import { IcloudBrowser, ICLOUD_PROFILE, ICLOUD_RESOURCE } from "./browser.js";
import { HOUR, IcloudError, validateIcloudConfig, validateDeleteEmails, mergeIcloudEmails, nextAllowedCreate } from "./model.js";

const iso = value => value == null ? null : new Date(value).toISOString();
const busyError = () => new ApplicationError(ERROR_CODES.RESOURCE_BUSY, "iCloud 正在处理另一项操作，请稍后重试");

export class IcloudManager {
  constructor({ store, dataRoot, acquireChrome, browserRuns, onChanged = () => {}, onOperationProgress = () => {}, canRun = () => true,
    now = Date.now, setTimer = setTimeout, clearTimer = clearTimeout, browserFactory = options => new IcloudBrowser(options) }) {
    Object.assign(this, { store, dataRoot, acquireChrome, browserRuns, onChanged, onOperationProgress, canRun, now, setTimer, clearTimer, browserFactory });
    this.data = store.load(); this.manual = null; this.worker = null; this.pending = null; this.timer = null; this.stopping = false; this.activeDelete = null;
    // Existing settings retain the original one-address-per-interval behavior.
    this.data.config = validateIcloudConfig({ mode: "single", ...this.data.config });
    this.controller = new AbortController();
    const wasWaitingForLogin = this.needsLogin();
    this.clearExpiredCooldown(now());
    if (this.data.pendingDelete) {
      this.data.status = "uncertain";
      this.data.nextRunAt = null;
      this.data.lastMessage = `上次删除结果待核对：${this.data.pendingDelete.email}，请先同步列表`;
    } else if (this.data.pendingCreate) {
      this.data.status = "uncertain";
      if (this.data.config.enabled && !wasWaitingForLogin) {
        if ((this.data.nextRunAt ?? 0) <= now()) this.data.nextRunAt = this.nextReconcileAt(now());
        this.data.lastMessage = `上次创建结果待核对：${this.data.pendingCreate.email}，将自动同步核对，期间不会重复创建`;
      } else {
        this.data.nextRunAt = null;
        this.data.lastMessage = `上次创建结果待核对：${this.data.pendingCreate.email}，请先同步列表`;
      }
    } else if (["running", "deleting"].includes(this.data.status)) {
      this.data.status = "idle";
    }
    if (!this.canAutoSchedule() && !this.canAutoReconcile()) this.data.nextRunAt = null;
    else if (this.canAutoSchedule() && (this.data.nextRunAt ?? 0) <= now()) {
      this.data.nextRunAt = Math.max(now() + this.data.config.intervalMinutes * 60_000, this.data.cooldownUntil ?? 0);
    }
    this.store.save(this.data);
  }
  state() {
    const d = this.data;
    const now = this.now();
    const cooldownUntil = d.cooldownUntil && d.cooldownUntil > now ? iso(d.cooldownUntil) : null;
    return { config: { ...d.config }, status: d.status, busy: !!this.pending,
      browserOpen: !!this.manual || !!this.browserRuns?.listActive().some(run => run.accountId === ICLOUD_RESOURCE),
      bound: !!d.accountKey, nextRunAt: (this.canAutoSchedule() || this.canAutoReconcile()) ? iso(d.nextRunAt) : null,
      cooldownUntil, lastSyncAt: iso(d.lastSyncAt), lastMessage: d.lastMessage,
      pendingEmail: d.pendingCreate?.email ?? null, emails: d.emails, history: d.history };
  }
  persist() { this.store.save(this.data); this.onChanged(this.state()); }
  record(action, outcome, message) {
    this.data.history = [{ at: iso(this.now()), action, outcome, message }, ...this.data.history].slice(0, 50);
    this.data.lastMessage = message;
  }
  active() { return !!this.pending || !!this.manual || !!this.browserRuns?.listActive().some(run => run.accountId === ICLOUD_RESOURCE); }
  needsLogin() { return !this.data.accountKey || ["needs_login", "not_logged_in"].includes(this.data.status); }
  hasPendingReconcile() { return !!(this.data.pendingCreate || this.data.pendingDelete); }
  clearExpiredCooldown(now = this.now()) {
    if (this.data.cooldownUntil && this.data.cooldownUntil <= now) {
      this.data.cooldownUntil = null;
      if (this.data.status === "cooldown") this.data.status = "idle";
    }
  }
  canAutoReconcile() {
    return this.data.config.enabled && !this.needsLogin() && !this.data.pendingDelete && !!this.data.pendingCreate && this.data.nextRunAt != null;
  }
  canAutoSchedule() {
    return this.data.config.enabled && !this.needsLogin() && !this.hasPendingReconcile() && this.data.status !== "paused";
  }
  nextReconcileAt(now = this.now()) {
    const retryMinutes = Math.min(this.data.config.intervalMinutes, 5 * 2 ** Math.min(Math.max(this.data.failures, 1) - 1, 3));
    return Math.max(this.data.cooldownUntil ?? 0, now + retryMinutes * 60_000);
  }
  nextScheduleAt(now = this.now()) {
    return Math.max(now + this.data.config.intervalMinutes * 60_000, nextAllowedCreate(this.data, now));
  }
  schedule() {
    if (this.timer) this.clearTimer(this.timer);
    this.timer = null;
    if (this.stopping || (!this.canAutoSchedule() && !this.canAutoReconcile())) return;
    const delay = Math.max(1000, (this.data.nextRunAt ?? this.now() + 60_000) - this.now());
    this.timer = this.setTimer(() => { this.timer = null; void this.tick().catch(() => {}); }, Math.min(delay, 2_147_483_647));
    this.timer?.unref?.();
  }
  async tick() {
    if (this.stopping || (!this.canAutoSchedule() && !this.canAutoReconcile())) return;
    this.clearExpiredCooldown();
    if (this.active() || !this.canRun()) {
      this.data.nextRunAt = Math.max(this.data.cooldownUntil ?? 0, this.now() + 60_000);
      this.persist(); this.schedule(); return;
    }
    if (this.data.pendingCreate) {
      if (this.data.nextRunAt > this.now()) {
        this.schedule(); return;
      }
      try { await this.sync(); } catch { /* outcome is persisted by exclusive */ }
      this.schedule(); return;
    }
    try { await this.create({ automatic: true }); } catch { /* outcome is persisted by exclusive */ }
    this.schedule();
  }
  saveConfig(input) {
    if (this.stopping) throw busyError();
    const config = validateIcloudConfig(input);
    // Older clients omit the optional strategy fields when saving other settings.
    if (!Object.hasOwn(input, "mode")) config.mode = this.data.config.mode;
    if (!Object.hasOwn(input, "batchSize")) config.batchSize = this.data.config.batchSize;
    if (this.pending) throw busyError();
    if (config.networkMode !== this.data.config.networkMode && this.active()) throw new IcloudError("validation", "请先关闭 iCloud 浏览器，再修改网络模式");
    const wasEnabled = this.data.config.enabled;
    if (config.enabled && !wasEnabled && this.hasPendingReconcile()) {
      throw new IcloudError("validation", "请先同步列表，完成待核对结果后再启用自动申请");
    }
    this.clearExpiredCooldown();
    this.data.config = config;
    if (config.enabled && !this.needsLogin() && !this.hasPendingReconcile()) {
      this.data.status = this.data.cooldownUntil > this.now() ? "cooldown" : "idle";
      this.data.failures = 0;
    }
    this.data.nextRunAt = this.canAutoSchedule()
      ? this.nextScheduleAt()
      : (this.canAutoReconcile() ? this.data.nextRunAt : null);
    if (wasEnabled !== config.enabled) this.record("settings", "ok", config.enabled ? "已开启持续申请" : "已停止自动申请");
    this.persist(); this.schedule(); return this.state();
  }
  setOperationProgress(fn) {
    this.onOperationProgress = typeof fn === "function" ? fn : () => {};
  }
  cancelDelete() {
    if (!this.activeDelete) return this.state();
    if (!this.activeDelete.cancelRequested) {
      this.activeDelete.cancelRequested = true;
      const msg = `正在停止批量删除（已处理 ${this.activeDelete.processed} / ${this.activeDelete.total}），等待当前邮箱完成…`;
      this.data.lastMessage = msg;
      if (this.activeDelete.operationId) {
        this.onOperationProgress?.(this.activeDelete.operationId, { stage: "cancelling", message: msg });
      }
      this.persist();
    }
    return this.state();
  }
  stop() {
    this.data.config.enabled = false; this.data.nextRunAt = null;
    this.record("settings", "ok", this.pending ? "已停止后续自动申请，当前操作正在收尾" : "已停止自动申请");
    this.persist(); this.schedule(); return this.state();
  }
  updateLocal({ ids, usage, localNote }) {
    if (!Array.isArray(ids) || !ids.length || ids.length > 10000 || new Set(ids).size !== ids.length ||
      (usage !== undefined && !["unknown", "unused", "used"].includes(usage)) ||
      (localNote !== undefined && (typeof localNote !== "string" || localNote.length > 2000)) || (usage === undefined && localNote === undefined)) {
      throw new IcloudError("validation", "无效的邮箱属性更新");
    }
    const selected = new Set(ids);
    if (this.data.emails.filter(row => selected.has(row.id)).length !== selected.size) throw new IcloudError("validation", "所选邮箱已变化，请刷新列表");
    this.data.emails = this.data.emails.map(row => selected.has(row.id) ? { ...row,
      ...(usage === undefined ? {} : { usage }), ...(localNote === undefined ? {} : { localNote }) } : row);
    this.persist(); return this.state();
  }
  acknowledge() {
    if (this.pending) throw busyError();
    if (this.data.pendingDelete) throw new IcloudError("validation", "删除结果待核对，请同步列表确认");
    this.clearExpiredCooldown();
    this.data.pendingCreate = null;
    this.data.status = !this.data.accountKey ? "not_logged_in" : (this.data.cooldownUntil > this.now() ? "cooldown" : "idle");
    this.data.nextRunAt = this.canAutoSchedule() ? this.nextScheduleAt() : null;
    this.record("reconcile", "ok", this.data.config.enabled
      ? "已手动确认待核对结果，自动申请将在设定间隔后继续"
      : "已手动确认待核对结果，自动申请保持关闭");
    this.persist(); this.schedule(); return this.state();
  }
  acceptList({ accountKey, emails }) {
    if (this.stopping) return;
    if (this.data.accountKey && this.data.accountKey !== accountKey) throw new IcloudError("account", "此 Profile 登录了不同的 Apple 账号，请登录原账号后再同步");
    const wasWaitingForLogin = this.needsLogin();
    const wasBlocked = wasWaitingForLogin || ["uncertain", "paused"].includes(this.data.status);
    const pending = this.data.pendingCreate;
    const created = pending && emails.some(row => row.email.toLowerCase() === pending.email.toLowerCase());
    const merged = mergeIcloudEmails(this.data.emails, emails, created ? pending.email : null);
    this.data.accountKey = accountKey; this.data.emails = merged; this.data.lastSyncAt = this.now();
    const deletion = this.data.pendingDelete;
    if (deletion && !emails.some(row => row.id === deletion.id || row.email.toLowerCase() === deletion.email.toLowerCase())) {
      this.data.emails = merged.filter(row => row.id !== deletion.id);
      this.data.pendingDelete = null;
      this.record("delete", "ok", `已删除：${deletion.email}`);
    }
    if (created) {
      this.data.pendingCreate = null;
      this.record("create", "ok", `创建成功：${pending.email}`);
    }
    this.clearExpiredCooldown();
    if (!this.hasPendingReconcile() && wasBlocked) {
      this.data.status = !wasWaitingForLogin && this.data.cooldownUntil > this.now() ? "cooldown" : "idle";
    }
    if (this.canAutoSchedule() && (wasBlocked || (!this.pending && this.data.nextRunAt == null))) {
      this.data.nextRunAt = this.nextScheduleAt();
      if (!this.pending) this.schedule();
    } else if (!this.pending && this.data.pendingCreate && !this.data.pendingDelete && this.data.config.enabled && this.data.nextRunAt == null) {
      this.data.nextRunAt = this.nextReconcileAt();
      this.schedule();
    }
    this.persist();
  }
  async ensureProfile() {
    const root = path.resolve(this.dataRoot);
    const parent = path.resolve(root, "icloud-profiles"); const target = path.resolve(root, ICLOUD_PROFILE);
    if (path.dirname(target) !== parent) throw new IcloudError("validation", "无效的 iCloud Profile 目录");
    for (const item of [parent, target]) {
      try { const stat = await fs.lstat(item); if (!stat.isDirectory() || stat.isSymbolicLink()) throw new IcloudError("validation", "iCloud Profile 目录不能是链接或文件"); }
      catch (error) { if (error.code !== "ENOENT") throw error; }
    }
  }
  async newBrowser(config, options) {
    await this.ensureProfile();
    if (this.browserRuns?.listActive().some(run => run.accountId === ICLOUD_RESOURCE)) throw new IcloudError("close", "iCloud 浏览器仍在运行或等待回收，请先关闭");
    const browser = this.browserFactory({ acquireChrome: this.acquireChrome, signal: this.controller.signal,
      onList: list => {
        try { this.acceptList(list); }
        catch (error) { if (!this.pending && !this.stopping) { this.failed("sync", error); this.persist(); this.schedule(); } throw error; }
      }, onClosed: () => {
        if (this.manual === browser && !this.stopping) setImmediate(() => {
          void (async () => {
            // A user may close Chrome while sync/create is finishing. Release the
            // manual owner afterwards so automatic work does not wait forever.
            while (this.pending && !this.stopping) await this.pending.catch(() => {});
            if (this.manual === browser && !this.stopping) await this.close();
          })().catch(() => {});
        });
      } });
    this.worker = browser;
    try { await browser.launch(config, options); }
    catch (error) { await this.closeBrowser(browser); throw error; }
    return browser;
  }
  async exclusive(action, work, onSettled) {
    if (this.stopping || !this.canRun() && action !== "close") throw new ApplicationError(ERROR_CODES.AGENT_DRAINING, "Agent 正在退出或准备更新");
    if (this.pending) throw busyError();
    const task = Promise.resolve().then(work);
    this.pending = task; this.persist();
    try { return await task; }
    catch (error) {
      if (!this.stopping) this.failed(action, error);
      if (error instanceof IcloudError || error instanceof ApplicationError || error.code === "CHROME_NOT_FOUND") throw error;
      throw new ApplicationError(ERROR_CODES.INTERNAL, "iCloud 操作失败，请检查网络或打开官方页面确认");
    }
    finally {
      this.pending = null;
      onSettled?.();
      if (!this.stopping) {
        this.persist(); this.schedule();
      } else if (onSettled) this.store.save(this.data);
    }
  }
  rememberCooldown(error) {
    if (["rate_limit", "limit"].includes(error.kind)) {
      this.data.cooldownUntil = Math.max(this.data.cooldownUntil ?? 0, error.retryAt ?? this.now() + HOUR);
    }
  }
  failed(action, error) {
    const d = this.data; const now = this.now();
    const wasWaitingForLogin = this.needsLogin();
    const wasPaused = d.status === "paused";
    const kind = error.kind ?? "service";
    if (error.creationRejected === true && !d.pendingCreate?.confirmed) d.pendingCreate = null;
    // Reconciliation must not discard a server cooldown received after submit.
    this.rememberCooldown(error);
    const detail = error instanceof IcloudError ? error.message : "iCloud 操作失败，请检查网络或打开官方页面确认";
    if (d.pendingDelete) {
      d.status = "uncertain"; d.nextRunAt = null;
      if (kind === "account") d.config.enabled = false;
      const message = action === "sync"
        ? `删除结果待核对（${d.pendingDelete.email}），同步失败：${detail}`
        : `删除结果待核对：${d.pendingDelete.email}，已停止批量删除；请同步列表确认`;
      this.record(action === "sync" ? "sync" : "delete", "uncertain", message); return;
    }
    if (d.pendingCreate) {
      d.status = "uncertain";
      if (kind === "account") d.config.enabled = false;
      const autoRetry = d.config.enabled && !wasWaitingForLogin && !["auth", "account", "format"].includes(kind);
      if (autoRetry) {
        d.failures += 1;
        d.nextRunAt = this.nextReconcileAt(now);
      } else {
        d.nextRunAt = null;
      }
      const message = action === "sync"
        ? (autoRetry
          ? `待核对地址 ${d.pendingCreate.email} 同步失败（${detail}），将自动重试核对`
          : `待核对地址 ${d.pendingCreate.email} 仍未确认：${detail}`)
        : ["auth", "account"].includes(kind)
        ? `待核对地址 ${d.pendingCreate.email} 尚未确认（${detail}），请先登录并同步列表`
        : autoRetry
        ? `自动同步后尚未确认 ${d.pendingCreate.email}，将自动重试核对，期间不会重复创建`
        : `自动同步后仍无法确认 ${d.pendingCreate.email} 的创建结果，已暂停自动申请；请同步列表核对`;
      this.record(action, "uncertain", message); return;
    }
    if (["rate_limit", "limit"].includes(kind)) {
      d.status = "cooldown";
      d.failures = 0;
      d.nextRunAt = d.config.enabled ? Math.max(d.cooldownUntil, now + d.config.intervalMinutes * 60_000) : null;
    } else if (kind === "account") {
      d.status = "needs_login"; d.config.enabled = false; d.nextRunAt = null; d.failures = 0;
    } else if (kind === "auth") {
      d.status = "needs_login"; d.nextRunAt = null; d.failures = 0;
    } else if (kind === "format") {
      d.status = "paused"; d.nextRunAt = null; d.failures += 1;
    } else {
      d.status = d.cooldownUntil > now ? "cooldown" : "idle";
      if (action === "create") {
        d.failures += 1;
        const backoffMinutes = Math.max(d.config.intervalMinutes, Math.min(60, 5 * 2 ** Math.min(d.failures - 1, 4)));
        d.nextRunAt = this.canAutoSchedule() ? Math.max(d.cooldownUntil ?? 0, now + backoffMinutes * 60_000) : null;
      } else if (!this.canAutoSchedule()) {
        d.nextRunAt = null;
      } else if (d.nextRunAt == null) {
        d.nextRunAt = this.nextScheduleAt(now);
      }
    }
    if (wasWaitingForLogin) {
      d.status = d.accountKey ? "needs_login" : "not_logged_in"; d.nextRunAt = null;
    } else if (wasPaused && !["auth", "account"].includes(kind)) {
      d.status = "paused"; d.nextRunAt = null;
    }
    // Do not expose Playwright's raw call logs (which may contain URLs/identifiers).
    this.record(action, kind, detail);
  }
  open({ operationId = null } = {}) {
    return this.exclusive("open", async () => {
      if (this.manual) return { ok: true };
      const browser = await this.newBrowser(this.data.config, { headed: true, operationId });
      this.manual = browser; this.worker = null;
      try { await browser.openLogin(); }
      catch (error) { await this.closeBrowser(browser); throw error; }
      this.record("open", "ok", "请在专用浏览器中手动登录并进入隐藏邮件地址；完成后同步列表");
      return { ok: true };
    });
  }
  async closeBrowser(browser) {
    await browser.close();
    if (this.manual === browser) this.manual = null;
    if (this.worker === browser) this.worker = null;
  }
  close() {
    return this.exclusive("close", async () => {
      const browser = this.manual ?? this.worker;
      if (browser) await this.closeBrowser(browser);
      else {
        const run = this.browserRuns?.listActive().find(run => run.accountId === ICLOUD_RESOURCE);
        if (run) {
          const result = await this.browserRuns.close(run.browserRunId, "icloud-close");
          if (result.state !== "closed") throw new IcloudError("close", "iCloud 浏览器尚未完全关闭，请重试");
        }
      }
      return { ok: true };
    });
  }
  async usingBrowser(operationId, work) {
    if (this.manual) return work(this.manual);
    let browser;
    try { browser = await this.newBrowser(this.data.config, { operationId }); return await work(browser); }
    finally { if (browser ?? this.worker) await this.closeBrowser(browser ?? this.worker); }
  }
  sync({ operationId = null } = {}) {
    return this.exclusive("sync", () => this.usingBrowser(operationId, async browser => {
      const list = await browser.sync(); this.acceptList(list);
      let resolvedNote = null;
      if (this.data.pendingDelete) {
        const remaining = this.data.pendingDelete;
        this.data.pendingDelete = null;
        resolvedNote = `邮箱仍在云端：${remaining.email}，可重新发起删除`;
        this.record("delete", "remaining", resolvedNote);
      }
      if (this.data.pendingCreate) {
        const absent = this.data.pendingCreate;
        this.data.pendingCreate = null;
        resolvedNote = `已同步 ${list.emails.length} 个 iCloud 邮箱；云端未找到待核对地址 ${absent.email}，已清除待核对标记`;
        this.record("reconcile", "ok", resolvedNote);
      }
      if (resolvedNote) {
        this.data.status = this.data.cooldownUntil > this.now() ? "cooldown" : "idle";
        if (this.canAutoSchedule()) this.data.nextRunAt = this.nextScheduleAt();
      }
      this.data.failures = 0;
      if (!resolvedNote) this.record("sync", "ok", `已同步 ${list.emails.length} 个 iCloud 邮箱`);
      return { ok: true };
    }));
  }
  async delete({ emails, operationId = null } = {}) {
    const addresses = validateDeleteEmails(emails);
    const reportProgress = patch => {
      if (operationId) this.onOperationProgress?.(operationId, patch);
    };
    return this.exclusive("delete", () => {
      if (this.data.pendingCreate || this.data.pendingDelete) {
        throw new IcloudError("validation", "请先同步列表核对上次操作结果，再删除邮箱");
      }
      const session = {
        operationId,
        cancelRequested: false,
        total: addresses.length,
        processed: 0,
        count: 0,
        skipped: 0,
        currentEmail: null,
      };
      this.activeDelete = session;
      const syncResultSnapshot = (processed, count, skipped, currentEmail = null) => ({
        total: addresses.length,
        processed,
        count,
        skipped,
        currentEmail,
        remainingEmails: addresses.slice(processed),
      });
      reportProgress({
        stage: "syncing",
        progress: 0,
        message: `正在同步列表，准备删除 ${addresses.length} 个邮箱`,
        result: syncResultSnapshot(0, 0, 0),
      });
      return this.usingBrowser(operationId, async browser => {
        let list = await browser.sync(); this.acceptList(list);
        let count = 0; let skipped = 0; let processed = 0;
        const emitProgress = (index, currentEmail = null, extra = {}) => {
          session.processed = index;
          session.count = count;
          session.skipped = skipped;
          session.currentEmail = currentEmail;
          reportProgress({
            stage: session.cancelRequested ? "cancelling" : "deleting",
            progress: addresses.length ? index / addresses.length : 0,
            message: extra.message ?? (currentEmail
              ? `正在删除 ${index + 1} / ${addresses.length}：${currentEmail}（已删 ${count}，跳过 ${skipped}）`
              : `已处理 ${index} / ${addresses.length}（已删 ${count}，跳过 ${skipped}）`),
            result: syncResultSnapshot(index, count, skipped, currentEmail),
          });
        };
        if (session.cancelRequested) {
          const remainingEmails = addresses;
          const cancelMessage = `已停止批量删除：已删除 0 个，跳过 0 个，剩余 ${remainingEmails.length} 个未处理`;
          this.data.status = this.data.cooldownUntil > this.now() ? "cooldown" : "idle";
          this.data.failures = 0;
          this.record("delete", "cancelled", cancelMessage);
          this.persist();
          reportProgress({
            state: "cancelled",
            stage: "cancelled",
            progress: 0,
            message: cancelMessage,
            result: { ok: false, cancelled: true, count: 0, skipped: 0, total: addresses.length, processed: 0, remainingEmails },
            blocksUpdate: false,
          });
          return { ok: false, cancelled: true, count: 0, skipped: 0, total: addresses.length, processed: 0, remainingEmails };
        }
        this.data.status = "deleting";
        this.record("delete", "started", `开始删除 ${addresses.length} 个邮箱`); this.persist();
        emitProgress(0, null, { message: `开始删除 ${addresses.length} 个邮箱` });
        for (const [index, email] of addresses.entries()) {
          if (this.stopping) throw new IcloudError("cancelled", "批量删除已停止");
          if (session.cancelRequested) break;
          const row = list.emails.find(item => item.email.toLowerCase() === email);
          if (!row) {
            const remaining = this.data.emails.filter(item => item.email.toLowerCase() !== email);
            if (remaining.length !== this.data.emails.length) {
              this.data.emails = remaining;
              count++;
              this.record("delete", "ok", `已移除本地记录（云端未找到）：${email}（${index + 1} / ${addresses.length}）`);
            } else {
              skipped++;
              this.record("delete", "skipped", `跳过（本地和云端均未找到）：${email}（${index + 1} / ${addresses.length}）`);
            }
            processed = index + 1;
            this.persist();
            emitProgress(processed);
            continue;
          }
          emitProgress(index, email);
          this.data.lastMessage = `正在删除 ${index + 1} / ${addresses.length}：${email}`; this.persist();
          let deletionError;
          try {
            await browser.delete(row, () => {
              if (this.stopping) throw new IcloudError("cancelled", "批量删除已停止");
              this.data.pendingDelete = { id: row.id, email: row.email }; this.persist();
            });
          } catch (error) { deletionError = error; }
          // Always read a fresh list after either success or an interrupted click.
          // Only absence in this same account proves permanent deletion.
          try { list = await browser.sync(); this.acceptList(list); }
          catch (error) { throw deletionError ?? error; }
          const remaining = list.emails.some(item => item.id === row.id || item.email.toLowerCase() === email);
          if (remaining) {
            // The first list can lag behind a submitted deletion. Keep its intent
            // so a later sync can remove the local row once absence is confirmed.
            throw deletionError ?? new IcloudError("service", `未确认删除：${email}，已停止批量删除，请查看云端状态后重试`);
          }
          if (deletionError && this.data.emails.some(item => item.id === row.id)) throw deletionError;
          count++;
          processed = index + 1;
          this.record("delete", "ok", `已删除 ${count} 个（${index + 1} / ${addresses.length}）：${email}`); this.persist();
          emitProgress(processed);
        }
        this.data.status = this.data.cooldownUntil > this.now() ? "cooldown" : "idle"; this.data.failures = 0;
        if (session.cancelRequested && processed < addresses.length) {
          const remainingEmails = addresses.slice(processed);
          const cancelMessage = `已停止批量删除：已删除 ${count} 个，跳过 ${skipped} 个，剩余 ${remainingEmails.length} 个未处理`;
          this.record("delete", "cancelled", cancelMessage);
          this.persist();
          reportProgress({
            state: "cancelled",
            stage: "cancelled",
            progress: addresses.length ? processed / addresses.length : 0,
            message: cancelMessage,
            result: { ok: false, cancelled: true, count, skipped, total: addresses.length, processed, remainingEmails },
            blocksUpdate: false,
          });
          return { ok: false, cancelled: true, count, skipped, total: addresses.length, processed, remainingEmails };
        }
        const doneMessage = `删除完成：已删除 ${count} 个，跳过 ${skipped} 个（本地和云端均未找到）`;
        this.record("delete", "ok", doneMessage);
        this.persist();
        reportProgress({
          stage: "complete",
          progress: 1,
          message: doneMessage,
          result: { ok: true, count, skipped, total: addresses.length, processed: addresses.length, remainingEmails: [] },
        });
        return { ok: true, count, skipped };
      });
    }, () => {
      if (this.data.status === "deleting") {
        this.data.status = (this.data.pendingCreate || this.data.pendingDelete)
          ? "uncertain"
          : (this.data.cooldownUntil > this.now() ? "cooldown" : "idle");
      }
      this.activeDelete = null;
    });
  }
  async reconcileCreated(browser, creationError) {
    const maxAttempts = ["auth", "account", "rate_limit", "limit", "cancelled"].includes(creationError?.kind) ? 1 : 3;
    for (let attempt = 1; ; attempt++) {
      try {
        const list = await browser.sync(); this.acceptList(list);
        if (!this.data.pendingCreate || attempt === maxAttempts || this.stopping) return list;
      } catch (error) {
        if (!this.data.pendingCreate || attempt === maxAttempts || this.stopping ||
          !["format", "service", "timeout"].includes(error.kind)) throw error;
      }
      this.record("sync", "retry", `尚未确认刚提交的地址，正在自动重试同步（${attempt} / ${maxAttempts - 1}），不会重复创建`);
      this.persist();
      await new Promise(resolve => setTimeout(resolve, 1000));
      if (this.stopping) throw new IcloudError("cancelled", "iCloud 操作已停止");
    }
  }
  async runNow({ operationId = null } = {}) {
    if (this.pending) throw busyError();
    if (!this.data.config.enabled) throw new IcloudError("validation", "请先保存设置并开启自动申请");
    if (this.needsLogin()) throw new IcloudError("validation", "自动申请已开启，正在等待登录；请打开 iCloud 登录并同步列表");
    if (this.hasPendingReconcile()) throw new IcloudError("validation", "请先同步列表核对上次操作结果，再执行自动申请");
    if (this.manual) throw new IcloudError("validation", "请先关闭手动 iCloud 浏览器，再立即执行自动申请");
    return this.create({ operationId, automatic: true, immediate: true });
  }
  create({ operationId = null, automatic = false, immediate = false } = {}) {
    const previous = { nextRunAt: this.data.nextRunAt, cooldownUntil: this.data.cooldownUntil, attempts: this.data.attempts };
    let count = 0;
    let deferred = false;
    return this.exclusive("create", async () => {
      if (this.data.pendingDelete) throw new IcloudError("validation", "删除结果待核对，请先同步列表");
      if (automatic && !this.data.config.enabled) return { ok: true };
      this.clearExpiredCooldown();
      const allowedAt = nextAllowedCreate(this.data, this.now());
      if (!immediate && allowedAt > this.now()) {
        if (automatic) {
          deferred = true;
          this.data.nextRunAt = Math.max(this.data.nextRunAt ?? 0, allowedAt);
          if (this.data.cooldownUntil > this.now()) this.data.status = "cooldown";
          return { ok: true, count: 0, deferred: true };
        }
        throw new IcloudError("rate_limit", "申请仍在冷却中，等待后再试", allowedAt);
      }
      if (automatic) {
        if (this.timer) this.clearTimer(this.timer);
        this.timer = null;
        this.data.nextRunAt = null;
        this.record("round", "started", immediate ? "开始立即执行一轮，成功申请后重新计时；未成功则保留原等待时间" : "开始执行自动申请，本轮结束后重新计算下次申请时间");
        this.persist();
      }
      return this.usingBrowser(operationId, async browser => {
        const config = { ...this.data.config };
        const target = !automatic || config.mode === "single" ? 1 : config.mode === "batch" ? config.batchSize : Infinity;
        const previousPending = this.data.pendingCreate;
        let list = await browser.sync(); this.acceptList(list);
        if (this.data.pendingCreate) throw new IcloudError("uncertain", "自动同步后仍无法确认上次创建结果");
        if (previousPending) return { ok: true, email: previousPending.email, count: 0, reconciled: true };
        let email;
        try {
          while (count < target) {
            if (this.stopping || automatic && (!this.data.config.enabled || !this.canRun())) break;
            // A manually triggered round lets iCloud decide whether creation is
            // available now; cached cooldowns/estimates only gate scheduled work.
            if (!immediate) {
              const allowedAt = nextAllowedCreate(this.data, this.now());
              if (allowedAt > this.now()) throw new IcloudError("rate_limit", "已达到本地滚动一小时申请限制，等待冷却", allowedAt);
              // Until-limit mode relies on Apple's response, including creations elsewhere.
              const recent = list.emails.map(row => Date.parse(row.createdAt)).filter(at => at > this.now() - HOUR).sort((a, b) => a - b);
              if (config.mode !== "until_limit" && recent.length >= 5) throw new IcloudError("rate_limit", "iCloud 列表显示最近一小时已创建至少 5 个地址，等待冷却", recent[recent.length - 5] + HOUR + 1000);
            }
            this.data.attempts = [...this.data.attempts.filter(at => at > this.now() - HOUR), this.now()];
            this.data.status = "running"; this.persist();
            let creationError;
            email = undefined;
            try {
              email = await browser.create(config, candidate => {
                if (this.stopping || automatic && !this.data.config.enabled) throw new IcloudError("cancelled", "自动申请已停止");
                email = candidate;
                this.data.pendingCreate = { email: candidate, at: this.now(), confirmed: false }; this.persist();
              });
              if (this.data.pendingCreate) this.data.pendingCreate.confirmed = true;
            } catch (error) {
              creationError = error;
              this.rememberCooldown(error);
              if (error.creationRejected === true && !this.data.pendingCreate?.confirmed) {
                this.data.pendingCreate = null;
              }
              this.record("sync", "started", "本次申请未正常完成，正在自动同步列表确认结果");
            }
            this.persist();
            try { list = await this.reconcileCreated(browser, creationError); }
            catch (error) {
              this.rememberCooldown(error);
              // Keep a verified creation limit even if the follow-up list is unavailable.
              // A new limit must end the round even if its first error was a timeout;
              // authentication/account failures still take precedence.
              if (!creationError || ["auth", "account"].includes(error.kind) ||
                ["rate_limit", "limit"].includes(error.kind) && !["auth", "account"].includes(creationError.kind)) creationError = error;
            }
            const found = email && !this.data.pendingCreate && this.data.emails.some(row => row.email.toLowerCase() === email.toLowerCase());
            if (found) count++;
            if (creationError) {
              if (!found || ["rate_limit", "limit", "auth", "account", "cancelled"].includes(creationError.kind)) throw creationError;
              this.record("reconcile", "ok", "已自动同步确认地址创建成功，继续本轮申请");
            }
            if (!found) {
              log.warn(`[iCloud] 创建后核对未找到地址: confirmed=${Boolean(this.data.pendingCreate?.confirmed)} listCount=${list?.emails?.length ?? 0}`);
              throw new IcloudError("uncertain", "创建后尚未在列表中确认，请稍后同步核对");
            }
            this.data.failures = 0; this.data.cooldownUntil = null;
            if (automatic && config.mode !== "single") this.record("round", "ok", `本轮已申请 ${count}${Number.isFinite(target) ? ` / ${target}` : ""} 个邮箱`);
            this.persist();
          }
        } catch (error) {
          if (!automatic || !["rate_limit", "limit"].includes(error.kind) || this.data.pendingCreate) throw error;
          this.failed("create", error);
          this.record("round", "cooldown", `本轮已申请 ${count} 个邮箱，已达到申请限额${this.data.config.enabled ? "，冷却后自动继续" : "，自动申请已停止"}`);
          return { ok: true, count, limited: true };
        }
        this.data.status = "idle"; this.data.failures = 0; this.data.cooldownUntil = null;
        this.data.nextRunAt = this.data.config.enabled ? this.now() + config.intervalMinutes * 60_000 : null;
        if (automatic && config.mode !== "single") this.record("round", "ok", `本轮结束，已申请 ${count} 个邮箱${this.data.config.enabled ? "" : "，自动申请已停止"}`);
        return { ok: true, email, count };
      });
    }, () => {
      // Finalize after reconciliation, browser cleanup and failure handling.
      if (deferred || this.data.pendingCreate) return;
      if (immediate && count === 0) {
        this.data.cooldownUntil = previous.cooldownUntil;
        this.data.attempts = previous.attempts;
        this.data.nextRunAt = this.canAutoSchedule() ? previous.nextRunAt : null;
        if (this.data.status === "cooldown" && !(this.data.cooldownUntil > this.now())) this.data.status = "idle";
        if (this.canAutoSchedule()) this.record("round", "unchanged", "本轮未成功申请邮箱，保留原冷却和下次自动申请时间");
      } else if (this.canAutoSchedule()) {
        this.data.nextRunAt = Math.max(this.data.nextRunAt ?? 0, this.data.cooldownUntil ?? 0,
          this.now() + this.data.config.intervalMinutes * 60_000);
      } else {
        this.data.nextRunAt = null;
      }
    });
  }
  async shutdown() {
    this.stopping = true; this.controller.abort();
    if (this.timer) this.clearTimer(this.timer);
    await Promise.allSettled([this.manual, this.worker].filter(Boolean).map(browser => this.closeBrowser(browser)));
    if (this.pending) await this.pending.catch(() => {});
    await Promise.allSettled([this.manual, this.worker].filter(Boolean).map(browser => this.closeBrowser(browser)));
  }
}
