import fs from "node:fs/promises";
import path from "node:path";
import { randomUUID } from "node:crypto";
import { ApplicationError, ERROR_CODES, assertInput } from "./application/errors.js";
import { renamePathSync } from "./atomicFile.js";
import { normalizeLocale, normalizeTimezone } from "./environmentConfig.js";
import { lookupThroughProxy } from "./geo.js";
import * as log from "./logger.js";
import {
  scanChromeUserData,
  importChromeProfilesToTemporaryWindows,
  hasEnabledProxyExtensionsInProfile,
} from "./chromeProfileImport.js";

const error = (code, message) => new ApplicationError(ERROR_CODES[code], message);
const INITIAL_PAGE_NAVIGATION_TIMEOUT_MS = 10_000;
const MAX_CUSTOM_HOMEPAGE_PRESETS = 50;

export const BUILTIN_HOMEPAGE_PRESETS = Object.freeze([
  Object.freeze({ id: "builtin_chatgpt", label: "ChatGPT", url: "https://chatgpt.com/" }),
  Object.freeze({ id: "builtin_google", label: "Google", url: "https://www.google.com/" }),
  Object.freeze({ id: "builtin_claude", label: "Claude", url: "https://claude.ai/" }),
]);

export function normalizeHomepageUrl(raw, { required = false } = {}) {
  if (raw === undefined || raw === null) {
    assertInput(!required, "默认主页须为有效的 HTTP/HTTPS 网址，且不能包含用户名或密码");
    return "";
  }
  assertInput(typeof raw === "string", "默认主页须为有效的 HTTP/HTTPS 网址，且不能包含用户名或密码");
  const trimmed = raw.trim();
  if (!trimmed) {
    assertInput(!required, "默认主页须为有效的 HTTP/HTTPS 网址，且不能包含用户名或密码");
    return "";
  }
  let url;
  try { url = new URL(trimmed); } catch { /* validated below */ }
  assertInput(
    url && ["https:", "http:"].includes(url.protocol) && !url.username && !url.password
      && url.href.length <= 4096,
    "默认主页须为有效的 HTTP/HTTPS 网址，且不能包含用户名或密码"
  );
  return url.href;
}

export function normalizeLinkedAccounts(raw, current = null) {
  if (raw === undefined) {
    return Array.isArray(current?.linkedAccounts)
      ? normalizeLinkedAccounts(current.linkedAccounts)
      : [];
  }
  assertInput(Array.isArray(raw), "关联账号格式必须是数组");
  assertInput(raw.length <= 50, "单个窗口最多关联 50 个网站");
  const bySite = new Map();
  for (const entry of raw) {
    assertInput(entry && typeof entry === "object" && !Array.isArray(entry), "关联账号条目格式无效");
    const site = typeof entry.site === "string" ? entry.site.trim() : "";
    assertInput(site.length > 0 && site.length <= 64, "网站名称须为 1–64 个字符");
    assertInput(Array.isArray(entry.accounts), `网站「${site}」必须提供账号列表`);
    const siteKey = site.toLocaleLowerCase();
    let group = bySite.get(siteKey);
    if (!group) {
      group = { site, accounts: [], seen: new Set() };
      bySite.set(siteKey, group);
    }
    for (const rawAccount of entry.accounts) {
      assertInput(typeof rawAccount === "string", `网站「${group.site}」的账号标识必须是字符串`);
      const account = rawAccount.trim();
      assertInput(account.length > 0 && account.length <= 128, `网站「${group.site}」的账号标识须为 1–128 个字符`);
      const accountKey = account.toLocaleLowerCase();
      if (!group.seen.has(accountKey)) {
        group.seen.add(accountKey);
        group.accounts.push(account);
      }
    }
    assertInput(group.accounts.length > 0, `网站「${group.site}」至少需要填写 1 个关联账号`);
    assertInput(group.accounts.length <= 50, `网站「${group.site}」最多关联 50 个账号`);
  }
  assertInput(bySite.size <= 50, "单个窗口最多关联 50 个网站");
  return [...bySite.values()].map(({ site, accounts }) => ({ site, accounts }));
}

function withModeDefaults(value) {
  return {
    ...value,
    homepage: typeof value.homepage === "string" ? value.homepage : "",
    browserEngine: value.browserEngine === "edge" ? "edge" : "chrome",
    timezoneMode: value.timezoneMode === "fixed" ? "fixed" : "auto",
    localeMode: value.localeMode === "fixed" ? "fixed" : "auto",
    linkedAccounts: Array.isArray(value.linkedAccounts) ? value.linkedAccounts : [],
    pendingProxyExtensionCheck: value.pendingProxyExtensionCheck === true,
  };
}

export function normalizeTemporaryWindow(input, current = null) {
  assertInput(input && typeof input === "object", "窗口配置不能为空");
  const name = typeof input.name === "string" ? input.name.trim() : "";
  const note = input.note ?? "";
  assertInput(name.length > 0 && name.length <= 100, "名称须为 1–100 个字符");
  assertInput(typeof note === "string" && note.length <= 2000, "备注最多 2000 个字符");
  const homepage = input.homepage === undefined
    ? (current ? normalizeHomepageUrl(current.homepage ?? "") : "")
    : normalizeHomepageUrl(input.homepage);
  assertInput(typeof input.proxyId === "string" && input.proxyId.length > 0, "请选择出口节点");
  const currentEngine = current ? (current.browserEngine === "edge" ? "edge" : "chrome") : null;
  const browserEngine = input.browserEngine === undefined ? (currentEngine ?? "chrome") : input.browserEngine;
  assertInput(browserEngine === "chrome" || browserEngine === "edge", "浏览器内核只能为 chrome 或 edge");
  assertInput(!currentEngine || browserEngine === currentEngine, "临时窗口创建后不可更改浏览器内核，请新建窗口以使用其他浏览器");
  const {
    timezoneMode = current?.timezoneMode ?? "auto",
    localeMode = current?.localeMode ?? "auto",
    timezone: timezoneInput = current?.timezoneMode === "fixed" ? current.timezone : undefined,
    locale: localeInput = current?.localeMode === "fixed" ? current.locale : undefined,
  } = input;
  assertInput(timezoneMode === "auto" || timezoneMode === "fixed", "时区模式只能为自动推测或固定");
  assertInput(localeMode === "auto" || localeMode === "fixed", "语言模式只能为自动推测或固定");
  const timezone = timezoneMode === "fixed" ? normalizeTimezone(timezoneInput) : null;
  if (timezoneMode === "fixed") {
    assertInput(Boolean(timezone), "请提供有效的 IANA 时区，例如 Asia/Shanghai 或 America/Los_Angeles");
  }
  const locale = localeMode === "fixed" ? normalizeLocale(localeInput) : null;
  if (localeMode === "fixed") {
    assertInput(Boolean(locale) && locale !== "und", "请提供有效的语言标签，例如 zh-CN 或 en-US");
  }
  const linkedAccounts = normalizeLinkedAccounts(input.linkedAccounts, current);
  return { name, note, homepage, browserEngine, proxyId: input.proxyId, timezoneMode, localeMode, timezone, locale, linkedAccounts };
}

function runtimeConfigChanged(current, config) {
  if (current.proxyId !== config.proxyId) return true;
  if (current.homepage !== config.homepage) return true;
  if (current.timezoneMode !== config.timezoneMode) return true;
  if (current.localeMode !== config.localeMode) return true;
  if (config.timezoneMode === "fixed" && current.timezone !== config.timezone) return true;
  if (config.localeMode === "fixed" && current.locale !== config.locale) return true;
  return false;
}

async function pathExists(target) {
  try {
    await fs.lstat(target);
    return true;
  } catch (cause) {
    if (cause?.code === "ENOENT") return false;
    throw cause;
  }
}

export class SqliteTemporaryWindowStore {
  constructor(repository) { this.db = repository.db; }
  list() { return this.db.prepare("SELECT config_json FROM temporary_windows ORDER BY rowid").all().map(row => JSON.parse(row.config_json)); }
  get(id) {
    const row = this.db.prepare("SELECT config_json FROM temporary_windows WHERE id=?").get(id);
    return row ? JSON.parse(row.config_json) : null;
  }
  save(value) {
    this.db.prepare(`INSERT INTO temporary_windows(id, proxy_id, config_json) VALUES (?, ?, ?)
      ON CONFLICT(id) DO UPDATE SET proxy_id=excluded.proxy_id, config_json=excluded.config_json`)
      .run(value.id, value.proxyId, JSON.stringify(value));
    return value;
  }
  remove(id) { this.db.prepare("DELETE FROM temporary_windows WHERE id=?").run(id); }

  listTrash() {
    return this.db
      .prepare("SELECT id, deleted_at, proxy_name_snapshot, config_json FROM temporary_windows_trash ORDER BY deleted_at DESC, rowid DESC")
      .all()
      .map(row => ({
        id: row.id,
        deletedAt: row.deleted_at,
        proxyNameSnapshot: row.proxy_name_snapshot ?? null,
        config: JSON.parse(row.config_json),
      }));
  }

  getTrash(id) {
    const row = this.db
      .prepare("SELECT id, deleted_at, proxy_name_snapshot, config_json FROM temporary_windows_trash WHERE id=?")
      .get(id);
    if (!row) return null;
    return {
      id: row.id,
      deletedAt: row.deleted_at,
      proxyNameSnapshot: row.proxy_name_snapshot ?? null,
      config: JSON.parse(row.config_json),
    };
  }

  moveToTrash(id, { deletedAt, proxyNameSnapshot = null, config }) {
    const tx = this.db.transaction(() => {
      this.db
        .prepare(`INSERT INTO temporary_windows_trash(id, deleted_at, proxy_name_snapshot, config_json) VALUES (?, ?, ?, ?)
          ON CONFLICT(id) DO UPDATE SET deleted_at=excluded.deleted_at, proxy_name_snapshot=excluded.proxy_name_snapshot, config_json=excluded.config_json`)
        .run(id, deletedAt, proxyNameSnapshot, JSON.stringify(config));
      this.db.prepare("DELETE FROM temporary_windows WHERE id=?").run(id);
    });
    tx();
  }

  restoreFromTrash(id, value) {
    const tx = this.db.transaction(() => {
      this.db
        .prepare("INSERT INTO temporary_windows(id, proxy_id, config_json) VALUES (?, ?, ?)")
        .run(value.id, value.proxyId, JSON.stringify(value));
      this.db.prepare("DELETE FROM temporary_windows_trash WHERE id=?").run(id);
    });
    tx();
    return value;
  }

  markTrashPurging(id) {
    const entry = this.getTrash(id);
    if (!entry) return false;
    if (entry.config?.purging === true) return true;
    this.db
      .prepare("UPDATE temporary_windows_trash SET config_json=? WHERE id=?")
      .run(JSON.stringify({ ...entry.config, purging: true }), id);
    return true;
  }

  removeTrash(id) {
    return this.db.prepare("DELETE FROM temporary_windows_trash WHERE id=?").run(id).changes > 0;
  }

  listHomepagePresets() {
    return this.db
      .prepare("SELECT id, label, url, created_at FROM temporary_window_homepage_presets ORDER BY sort_order ASC, created_at ASC, rowid ASC")
      .all()
      .map(row => ({
        id: row.id,
        label: row.label,
        url: row.url,
        createdAt: row.created_at,
      }));
  }

  addHomepagePreset({ id, label, url, createdAt }) {
    const tx = this.db.transaction(() => {
      const row = this.db.prepare("SELECT COALESCE(MAX(sort_order), -1) AS maxOrder FROM temporary_window_homepage_presets").get();
      const nextOrder = Number(row?.maxOrder ?? -1) + 1;
      this.db
        .prepare("INSERT INTO temporary_window_homepage_presets(id, label, url, sort_order, created_at) VALUES (?, ?, ?, ?, ?)")
        .run(id, label, url, nextOrder, createdAt);
    });
    tx();
    return this.listHomepagePresets();
  }

  removeHomepagePreset(id) {
    const changes = this.db
      .prepare("DELETE FROM temporary_window_homepage_presets WHERE id=?")
      .run(id).changes;
    return { removed: changes > 0, presets: this.listHomepagePresets() };
  }
}

// Configurations and Chrome profiles survive closing/restarting. Deleting a window
// moves both config and profile into the recycle bin until explicitly purged.
export class TemporaryWindowManager {
  constructor({
    store,
    dataRoot,
    proxies,
    acquireChrome,
    browserRuns,
    onChanged = () => {},
    onTrashChanged = () => {},
    onHomepagePresetsChanged = () => {},
    probe = lookupThroughProxy,
  }) {
    Object.assign(this, {
      store,
      proxies,
      acquireChrome,
      browserRuns,
      onChanged,
      onTrashChanged,
      onHomepagePresetsChanged,
      probe,
    });
    this.dataRoot = path.resolve(dataRoot);
    this.profileRoot = path.resolve(this.dataRoot, "temporary-windows");
    this.trashRoot = path.resolve(this.dataRoot, "temporary-windows-trash");
    this.sessions = new Map();
    this.pending = new Map();
    this.activeImports = new Set();
    this.emptyingTrash = null;
    this.stopping = false;
    this.abortController = new AbortController();
  }

  require(id) {
    const value = this.store.get(id);
    if (!value) throw error("NOT_FOUND", "临时窗口不存在");
    return value;
  }

  requireTrash(id) {
    const entry = this.store.getTrash?.(id) ?? null;
    if (!entry) throw error("NOT_FOUND", "回收站中不存在此临时窗口");
    return entry;
  }

  node(id) {
    const node = this.proxies.getNodes().find(value => value.id === id);
    if (!node || node.enabled === false || node.missing) throw error("PROXY_UNAVAILABLE", "所选出口节点不可用，请启用节点或重新选择");
    return node;
  }

  view(value) {
    const normalized = withModeDefaults(value);
    const node = this.proxies.getNodes().find(node => node.id === normalized.proxyId);
    const session = this.sessions.get(normalized.id);
    const run = this.browserRuns?.listActive().find(run => run.accountId === normalized.id);
    return {
      id: normalized.id,
      name: normalized.name,
      note: normalized.note,
      homepage: normalized.homepage,
      browserEngine: normalized.browserEngine,
      proxyId: normalized.proxyId,
      timezoneMode: normalized.timezoneMode,
      localeMode: normalized.localeMode,
      linkedAccounts: normalized.linkedAccounts,
      pendingProxyExtensionCheck: normalized.pendingProxyExtensionCheck,
      createdAt: normalized.createdAt,
      updatedAt: normalized.updatedAt,
      timezone: normalized.timezone ?? null,
      locale: normalized.locale ?? null,
      exitIp: normalized.exitIp ?? null,
      detectedAt: normalized.detectedAt ?? null,
      proxyName: node?.name ?? null,
      proxyUnavailable: !node || node.enabled === false || !!node.missing,
      state: this.pending.has(normalized.id) ? "busy" : run?.state === "close_failed" ? "close_failed" : session || run ? "open" : "closed",
      openedAt: session?.openedAt ?? null,
    };
  }

  trashView(entry) {
    const normalized = withModeDefaults(entry.config);
    const node = this.proxies.getNodes().find(item => item.id === normalized.proxyId);
    return {
      id: normalized.id,
      name: normalized.name,
      note: normalized.note,
      homepage: normalized.homepage,
      browserEngine: normalized.browserEngine,
      proxyId: normalized.proxyId,
      timezoneMode: normalized.timezoneMode,
      localeMode: normalized.localeMode,
      linkedAccounts: normalized.linkedAccounts,
      pendingProxyExtensionCheck: normalized.pendingProxyExtensionCheck,
      createdAt: normalized.createdAt,
      updatedAt: normalized.updatedAt,
      deletedAt: entry.deletedAt,
      timezone: normalized.timezone ?? null,
      locale: normalized.locale ?? null,
      exitIp: normalized.exitIp ?? null,
      detectedAt: normalized.detectedAt ?? null,
      proxyName: node?.name ?? entry.proxyNameSnapshot ?? null,
      proxyExists: Boolean(node && !node.missing),
      proxyUnavailable: !node || node.enabled === false || !!node.missing,
    };
  }

  list() { return this.store.list().map(value => this.view(value)); }
  listTrash() { return (this.store.listTrash?.() ?? []).map(entry => this.trashView(entry)); }
  listHomepagePresets() { return this.store.listHomepagePresets?.() ?? []; }
  changed() { if (!this.stopping) this.onChanged(this.list()); }
  trashChanged() { if (!this.stopping) this.onTrashChanged(this.listTrash()); }
  homepagePresetsChanged() { if (!this.stopping) this.onHomepagePresetsChanged(this.listHomepagePresets()); }

  browserRunChanged(run) {
    if (this.stopping || !run?.accountId?.startsWith("tmp_")) return;
    if (run.state === "closed") this.sessions.delete(run.accountId);
    // Finish broadcasting the source event before publishing its derived state.
    queueMicrotask(() => this.changed());
  }
  proxyIds() { return this.store.list().map(value => value.proxyId); }
  isActive(id) { return this.sessions.has(id) || this.pending.has(id) || this.browserRuns?.listActive().some(run => run.accountId === id); }
  assertIdle(id) {
    if (this.isActive(id)) throw error("RESOURCE_BUSY", "请先关闭此临时窗口并等待任务结束");
  }

  save(input) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    const current = input?.id ? withModeDefaults(this.require(input.id)) : null;
    const config = normalizeTemporaryWindow(input, current);
    let liveMetadataOnly = false;
    if (current) {
      const run = this.browserRuns?.listActive().find(item => item.accountId === current.id);
      if (this.pending.has(current.id) || run?.state === "close_failed") {
        throw error("RESOURCE_BUSY", "请先关闭此临时窗口并等待任务结束");
      }
      if (this.sessions.has(current.id) || run) {
        if (runtimeConfigChanged(current, config)) {
          throw error("RESOURCE_BUSY", "窗口运行中仅可修改名称、备注与关联账号，修改节点、主页或时区语言请先关闭窗口");
        }
        liveMetadataOnly = true;
      }
    }
    if (!liveMetadataOnly) this.node(config.proxyId);
    const now = new Date().toISOString();
    if (liveMetadataOnly) {
      const value = {
        ...current,
        name: config.name,
        note: config.note,
        linkedAccounts: config.linkedAccounts,
        updatedAt: now,
      };
      this.store.save(value);
      this.changed();
      return this.view(value);
    }
    const changedProxy = current?.proxyId !== config.proxyId;
    const keepAutoTimezone = Boolean(current) && config.timezoneMode === "auto" && !changedProxy && current.timezoneMode === "auto";
    const keepAutoLocale = Boolean(current) && config.localeMode === "auto" && !changedProxy && current.localeMode === "auto";
    const switchedToAuto = Boolean(current) && (
      (config.timezoneMode === "auto" && current.timezoneMode !== "auto") ||
      (config.localeMode === "auto" && current.localeMode !== "auto")
    );
    const anyAuto = config.timezoneMode === "auto" || config.localeMode === "auto";
    const keepDetectedMeta = Boolean(current) && !changedProxy && anyAuto && !switchedToAuto;
    const value = { ...current, ...config, id: current?.id ?? `tmp_${randomUUID()}`,
      createdAt: current?.createdAt ?? now, updatedAt: now,
      timezone: config.timezoneMode === "fixed" ? config.timezone : keepAutoTimezone ? (current.timezone ?? null) : null,
      locale: config.localeMode === "fixed" ? config.locale : keepAutoLocale ? (current.locale ?? null) : null,
      exitIp: keepDetectedMeta ? (current.exitIp ?? null) : null,
      detectedAt: keepDetectedMeta ? (current.detectedAt ?? null) : null };
    this.store.save(value); this.changed();
    return this.view(value);
  }

  addHomepagePreset(input) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    assertInput(input && typeof input === "object", "主页预设配置不能为空");
    const url = normalizeHomepageUrl(input.url, { required: true });
    const rawLabel = typeof input.label === "string" ? input.label.trim() : "";
    const label = rawLabel || new URL(url).hostname.replace(/^www\./i, "").slice(0, 40);
    assertInput(label.length > 0 && label.length <= 40, "预设名称须为 1–40 个字符");
    const existing = this.listHomepagePresets();
    assertInput(existing.length < MAX_CUSTOM_HOMEPAGE_PRESETS, `最多保存 ${MAX_CUSTOM_HOMEPAGE_PRESETS} 个自定义主页预设`);
    const urlKey = url.toLocaleLowerCase();
    const duplicated = [...BUILTIN_HOMEPAGE_PRESETS, ...existing].some(
      item => item.url.toLocaleLowerCase() === urlKey
    );
    assertInput(!duplicated, "该网址已存在于预选项中");
    const presets = this.store.addHomepagePreset({
      id: `hp_${randomUUID()}`,
      label,
      url,
      createdAt: new Date().toISOString(),
    });
    this.homepagePresetsChanged();
    return presets;
  }

  removeHomepagePreset(id) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    assertInput(typeof id === "string" && id.trim().length > 0, "无效的主页预设标识");
    const result = this.store.removeHomepagePreset(id.trim());
    if (!result.removed) throw error("NOT_FOUND", "主页预设不存在");
    this.homepagePresetsChanged();
    return result.presets;
  }

  async exclusive(id, action) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    this.require(id);
    if (this.pending.has(id)) throw error("RESOURCE_BUSY", "此临时窗口正在处理另一项操作");
    // Reserve synchronously, before the first asynchronous probe or launch.
    const task = Promise.resolve().then(action);
    this.pending.set(id, task); this.changed();
    try { return await task; }
    finally { this.pending.delete(id); this.changed(); }
  }

  async exclusiveTrash(id, action) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    if (this.emptyingTrash) throw error("RESOURCE_BUSY", "正在清空回收站，请稍后重试");
    this.requireTrash(id);
    if (this.pending.has(id)) throw error("RESOURCE_BUSY", "此临时窗口正在处理另一项操作");
    const task = Promise.resolve().then(action);
    this.pending.set(id, task);
    try { return await task; }
    finally { this.pending.delete(id); }
  }

  async detectRegion(id) {
    const value = withModeDefaults(this.require(id));
    this.node(value.proxyId);
    const udpConflict = this.proxies.getNodeUdpConflict?.(value.proxyId);
    if (udpConflict) throw error("PROXY_UNAVAILABLE", udpConflict.message);
    const fixedTimezone = value.timezoneMode === "fixed";
    const fixedLocale = value.localeMode === "fixed";
    if ((fixedTimezone && !value.timezone) || (fixedLocale && !value.locale)) {
      throw error("VALIDATION_FAILED", "固定时区或语言配置缺失，请先编辑保存");
    }
    if (fixedTimezone && fixedLocale) return value;
    await this.proxies.ensureRunning();
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    this.node(value.proxyId);
    const proxy = this.proxies.proxyForNode(value.proxyId);
    if (!proxy) throw error("PROXY_UNAVAILABLE", "无法连接所选出口节点");
    const region = await this.probe(proxy.server, { signal: this.abortController.signal, localeOnly: fixedTimezone });
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    if (!(fixedTimezone ? region?.locale : region?.timezone)) {
      this.store.save({ ...value,
        timezone: fixedTimezone ? value.timezone : null,
        locale: fixedLocale ? value.locale : null,
        exitIp: null, detectedAt: null });
      throw error("PROXY_UNAVAILABLE", `出口 IP ${fixedTimezone ? "语言" : "时区"}探测失败，请检查节点连接后重试`);
    }
    const result = { ...value,
      timezone: fixedTimezone ? value.timezone : region.timezone,
      locale: fixedLocale ? value.locale : (region.locale || "en-US"),
      exitIp: region.ip ?? null, detectedAt: new Date().toISOString() };
    this.store.save(result); this.changed();
    return result;
  }

  detect(id) {
    this.assertIdle(id);
    return this.exclusive(id, async () => this.view(await this.detectRegion(id)));
  }

  async openInitialPage(launched, targetUrl, windowName) {
    try {
      await launched.page.goto(targetUrl, {
        waitUntil: "domcontentloaded",
        timeout: INITIAL_PAGE_NAVIGATION_TIMEOUT_MS,
      });
    } catch (cause) {
      // 网页加载失败、超时或网络不可达不再报错或关闭临时窗口，保留已打开的 Chrome 交由用户操作。
      log.warn(
        `临时窗口「${windowName}」打开初始页 ${targetUrl} 未完成（已保留窗口）：${String(cause?.message || cause)}`
      );
    }
    try {
      await launched.page.bringToFront?.();
    } catch {
      // 忽略置前异常（例如窗口刚被用户手动关闭）。
    }
  }

  open(id, { operationId = null } = {}) {
    this.assertIdle(id);
    return this.exclusive(id, async () => {
      if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
      const value = await this.detectRegion(id);
      if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
      this.node(value.proxyId);
      const profileDir = await this.profilePath(id); // reject links before Chrome can follow them
      if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
      let pendingProxyCheck = Boolean(value.pendingProxyExtensionCheck);
      if (pendingProxyCheck && !hasEnabledProxyExtensionsInProfile(profileDir)) {
        pendingProxyCheck = false;
        const latest = withModeDefaults(this.require(id));
        this.store.save({ ...latest, pendingProxyExtensionCheck: false, updatedAt: new Date().toISOString() });
        this.changed();
      }
      const controller = new AbortController();
      const session = { controller, openedAt: new Date().toISOString(), launched: null, closing: null };
      this.sessions.set(id, session);
      try {
        session.launched = await this.acquireChrome({ accountId: id, operationId,
          account: { id, profileDir: path.join("temporary-windows", id) },
          purpose: "temporary-window", headless: false, signal: controller.signal,
          launchOptions: { temporaryWindow: value, manual: true } });
        session.launched.context.once("close", () => {
          // Avoid re-entering the registry's graceful-close callback synchronously.
          setImmediate(() => {
            if (this.sessions.get(id) === session) void this.closeSession(id).catch(() => {});
          });
        });
        if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
      } catch (cause) {
        await this.closeSession(id).catch(() => {});
        throw cause;
      }
      const targetUrl = pendingProxyCheck
        ? "chrome://extensions/"
        : (value.homepage || (value.browserEngine === "edge" ? "edge://newtab/" : "chrome://newtab/"));
      await this.openInitialPage(session.launched, targetUrl, value.name);
      this.changed();
      return { ok: true };
    });
  }

  async closeSession(id) {
    const session = this.sessions.get(id);
    if (session?.closing) return session.closing;
    const close = async () => {
      const run = this.browserRuns?.listActive().find(run => run.accountId === id);
      const result = run?.state === "close_failed" ? await this.browserRuns.recheck(run.browserRunId)
        : session?.launched ? await session.launched.release("temporary-window-close")
          : run ? await this.browserRuns.close(run.browserRunId, "temporary-window-close") : null;
      if ((result && result.state !== "closed") || this.browserRuns?.listActive().some(run => run.accountId === id)) {
        throw error("RESOURCE_BUSY", "浏览器尚未完全关闭，请重试关闭后再编辑或删除");
      }
      if (this.sessions.get(id) === session) this.sessions.delete(id);
      const stored = this.store.get(id);
      if (stored?.pendingProxyExtensionCheck) {
        try {
          const profileDir = await this.profilePath(id);
          if (!hasEnabledProxyExtensionsInProfile(profileDir)) {
            this.store.save({
              ...withModeDefaults(stored),
              pendingProxyExtensionCheck: false,
              updatedAt: new Date().toISOString(),
            });
          }
        } catch {
          // Keep pending check active if profile state cannot be inspected.
        }
      }
      this.changed();
      return { ok: true };
    };
    const task = close();
    if (session) session.closing = task;
    try { return await task; }
    finally { if (session) session.closing = null; this.changed(); }
  }

  close(id) {
    return this.exclusive(id, () => this.closeSession(id));
  }

  async validateDirectoryPath(root, id, label) {
    assertInput(/^tmp_[0-9a-f-]{36}$/.test(id), "无效的临时窗口标识");
    const target = path.resolve(root, id);
    assertInput(path.dirname(target) === root, `无效的${label}目录`);
    for (const candidate of [root, target]) {
      try {
        const stat = await fs.lstat(candidate);
        assertInput(stat.isDirectory() && !stat.isSymbolicLink(), `${label}目录不能是文件或链接`);
      } catch (cause) { if (cause.code !== "ENOENT") throw cause; }
    }
    return target;
  }

  profilePath(id) {
    return this.validateDirectoryPath(this.profileRoot, id, "临时窗口");
  }

  trashPath(id) {
    return this.validateDirectoryPath(this.trashRoot, id, "临时窗口回收站");
  }

  // 删除临时窗口改为移入回收站，完整保留配置与 Profile 数据直至手动彻底删除。
  remove(id) {
    this.assertIdle(id);
    if (this.emptyingTrash) throw error("RESOURCE_BUSY", "正在清空回收站，请稍后重试");
    return this.exclusive(id, async () => {
      if (this.emptyingTrash) throw error("RESOURCE_BUSY", "正在清空回收站，请稍后重试");
      const current = withModeDefaults(this.require(id));
      const source = await this.profilePath(id);
      const destination = await this.trashPath(id);
      const hasProfile = await pathExists(source);
      if (hasProfile) {
        if (await pathExists(destination)) {
          throw error("RESOURCE_BUSY", "回收站已存在同标识目录，请先处理回收站中的旧条目");
        }
        await fs.mkdir(this.trashRoot, { recursive: true });
        renamePathSync(source, destination);
      }
      const node = this.proxies.getNodes().find(item => item.id === current.proxyId);
      try {
        this.store.moveToTrash(id, {
          deletedAt: new Date().toISOString(),
          proxyNameSnapshot: node?.name ?? null,
          config: current,
        });
      } catch (cause) {
        if (hasProfile && !(await pathExists(source)) && (await pathExists(destination))) {
          try { renamePathSync(destination, source); } catch { /* 保留原始错误 */ }
        }
        throw cause;
      }
      this.changed();
      this.trashChanged();
      return { ok: true };
    });
  }

  async restore(id, { proxyId = null } = {}) {
    const restored = await this.exclusiveTrash(id, async () => {
      const entry = this.requireTrash(id);
      if (entry.config?.purging === true) {
        throw error("VALIDATION_FAILED", "该临时窗口已开始彻底删除且部分数据可能已清除，无法恢复，请重新点击彻底删除完成清理");
      }
      if (this.store.get(id)) {
        throw error("RESOURCE_BUSY", "该临时窗口已存在于列表中，无法重复恢复");
      }
      const current = withModeDefaults(entry.config);
      let targetProxyId;
      if (typeof proxyId === "string" && proxyId.trim()) {
        this.node(proxyId.trim());
        targetProxyId = proxyId.trim();
      } else {
        const exists = this.proxies.getNodes().some(item => item.id === current.proxyId && !item.missing);
        if (!exists) {
          throw error("PROXY_UNAVAILABLE", "原出口节点已删除或失效，请重新选择可用出口节点后再恢复");
        }
        targetProxyId = current.proxyId;
      }

      const changedProxy = targetProxyId !== current.proxyId;
      const keepAutoTimezone = current.timezoneMode === "auto" && !changedProxy;
      const keepAutoLocale = current.localeMode === "auto" && !changedProxy;
      const anyAuto = current.timezoneMode === "auto" || current.localeMode === "auto";
      const keepDetectedMeta = !changedProxy && anyAuto;
      const next = {
        ...current,
        proxyId: targetProxyId,
        updatedAt: new Date().toISOString(),
        timezone: current.timezoneMode === "fixed" ? current.timezone : keepAutoTimezone ? (current.timezone ?? null) : null,
        locale: current.localeMode === "fixed" ? current.locale : keepAutoLocale ? (current.locale ?? null) : null,
        exitIp: keepDetectedMeta ? (current.exitIp ?? null) : null,
        detectedAt: keepDetectedMeta ? (current.detectedAt ?? null) : null,
      };

      const source = await this.trashPath(id);
      const destination = await this.profilePath(id);
      const hasProfile = await pathExists(source);
      if (hasProfile) {
        if (await pathExists(destination)) {
          throw error("RESOURCE_BUSY", "目标 Profile 目录已存在，为避免覆盖已中止恢复");
        }
        await fs.mkdir(this.profileRoot, { recursive: true });
        renamePathSync(source, destination);
      }

      try {
        this.store.restoreFromTrash(id, next);
      } catch (cause) {
        if (hasProfile && !(await pathExists(source)) && (await pathExists(destination))) {
          try { renamePathSync(destination, source); } catch { /* 保留原始错误 */ }
        }
        throw cause;
      }
      return next;
    });
    // 在 exclusiveTrash 释放 pending 锁后再生成视图并推送，避免恢复出的窗口停留在 busy 状态。
    this.changed();
    this.trashChanged();
    return this.view(restored);
  }

  purgeTrash(id) {
    return this.exclusiveTrash(id, async () => {
      const target = await this.trashPath(id);
      // 递归删除前先标记清理中；若因文件占用中途失败，允许重试彻底删除但阻止恢复残缺 Profile。
      this.store.markTrashPurging?.(id);
      await fs.rm(target, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
      this.store.removeTrash(id);
      this.trashChanged();
      return { ok: true };
    });
  }

  emptyTrash() {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    if (this.emptyingTrash) throw error("RESOURCE_BUSY", "正在清空回收站，请稍后重试");
    const snapshot = this.store.listTrash?.() ?? [];
    if (snapshot.some(entry => this.pending.has(entry.id))) {
      throw error("RESOURCE_BUSY", "回收站中有条目正在处理中，请稍后重试");
    }
    const task = (async () => {
      let purgedCount = 0;
      for (const entry of snapshot) {
        if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
        const target = await this.trashPath(entry.id);
        this.store.markTrashPurging?.(entry.id);
        await fs.rm(target, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
        if (this.store.removeTrash(entry.id)) purgedCount += 1;
      }
      return { ok: true, purgedCount };
    })();
    this.emptyingTrash = task;
    return task.finally(() => {
      this.emptyingTrash = null;
      this.trashChanged();
    });
  }

  clearData(id, { clearLinkedAccounts = false } = {}) {
    this.assertIdle(id);
    return this.exclusive(id, async () => {
      const current = withModeDefaults(this.require(id));
      const target = await this.profilePath(id);
      await fs.rm(target, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
      if (clearLinkedAccounts || current.pendingProxyExtensionCheck) {
        this.store.save({
          ...current,
          ...(clearLinkedAccounts ? { linkedAccounts: [] } : {}),
          pendingProxyExtensionCheck: false,
          updatedAt: new Date().toISOString(),
        });
      }
      return { ok: true };
    });
  }

  scanChromeProfiles(params = {}) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    return scanChromeUserData({
      userDataDir: params?.userDataDir ?? null,
      dataRoot: this.dataRoot,
      existingWindows: this.store.list(),
    });
  }

  async importChromeProfiles(params = {}, { operationId = null, update = null } = {}) {
    if (this.stopping) throw error("AGENT_DRAINING", "Agent 正在退出");
    if (this.activeImports.size > 0) throw error("RESOURCE_BUSY", "当前已有 Chrome Profile 导入任务正在进行，请等待完成后重试");
    const task = importChromeProfilesToTemporaryWindows({
      userDataDir: params?.userDataDir ?? null,
      skipCache: params?.skipCache !== false,
      clearSessions: params?.clearSessions !== false,
      items: params?.items,
      dataRoot: this.dataRoot,
      profileRoot: this.profileRoot,
      validateProxy: (proxyId) => this.node(proxyId),
      normalizeWindow: (item) => normalizeTemporaryWindow({ ...item, browserEngine: "chrome" }, null),
      commitWindow: (record) => {
        this.store.save(record);
        this.changed();
        return this.view(record);
      },
      operationId: operationId || randomUUID(),
      update,
      signal: this.abortController.signal,
      isStopping: () => this.stopping,
    });
    this.activeImports.add(task);
    try {
      return await task;
    } finally {
      this.activeImports.delete(task);
    }
  }

  async shutdown() {
    this.stopping = true;
    this.abortController.abort();
    for (const session of this.sessions.values()) session.controller.abort();
    await Promise.allSettled([...this.sessions.keys()].map(id => this.closeSession(id)));
    await Promise.allSettled([
      ...this.pending.values(),
      ...this.activeImports,
      ...(this.emptyingTrash ? [this.emptyingTrash] : []),
    ]);
    await Promise.allSettled([...this.sessions.keys()].map(id => this.closeSession(id)));
  }
}
