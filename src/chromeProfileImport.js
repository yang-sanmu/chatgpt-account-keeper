import fs from "node:fs";
import fsp from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { createHash, randomUUID } from "node:crypto";
import { ApplicationError, ERROR_CODES, assertInput, normalizeApplicationError } from "./application/errors.js";
import { applyWebrtcProfilePolicy } from "./browser.js";
import { isPathWithin } from "./persistence/platformPaths.js";
import { requiredFreeBytes } from "./migration/profileCopy.js";

const error = (code, message, cause = null) => {
  const err = new ApplicationError(ERROR_CODES[code], message);
  if (cause) err.cause = cause;
  return err;
};

const EXCLUDED_PROFILE_NAMES = new Set(["system profile", "guest profile"]);

const ALWAYS_SKIP_NAMES = new Set([
  "singletonlock",
  "singletoncookie",
  "singletonsocket",
  "lockfile",
  "lock",
  "devtoolsactiveport",
  "runningchromeversion",
  "crashpad",
  "browsermetrics",
]);

const PROFILE_CACHE_PATHS = [
  ["cache"],
  ["code cache"],
  ["gpucache"],
  ["dawngraphitecache"],
  ["dawnwebgpucache"],
  ["grshadercache"],
  ["shadercache"],
];

const SESSION_PATHS = [
  ["sessions"],
  ["current session"],
  ["current tabs"],
  ["last session"],
  ["last tabs"],
];

const PROFILE_ARTIFACT_CANDIDATES = [
  ["Preferences"],
  ["Secure Preferences"],
  ["Bookmarks"],
  ["History"],
  ["Network", "Cookies"],
  ["Cookies"],
  ["Web Data"],
];

const KNOWN_PROXY_EXTENSION_NAMES = Object.freeze({
  padekgcemlokbadohgkifijomclgjgif: "Proxy SwitchyOmega",
  pfnededegaaopdmhkdmcofjmoldfiped: "Proxy SwitchyOmega 3 (ZeroOmega)",
  fihnjjcciajhdojfnbdddfaoknhalnja: "Proxy Switcher",
});

const LOCK_ERROR_CODES = new Set(["EBUSY", "EACCES", "EPERM"]);

function pathFor(platform) {
  return platform === "win32" ? path.win32 : path.posix;
}

function normalizePathKey(value, platform = process.platform) {
  const resolved = path.resolve(value);
  return platform === "win32" ? resolved.toLowerCase() : resolved;
}

export function defaultChromeUserDataDir({
  platform = process.platform,
  env = process.env,
  homeDir = os.homedir(),
} = {}) {
  const p = pathFor(platform);
  if (platform === "win32") {
    const local = env.LOCALAPPDATA || p.join(homeDir, "AppData", "Local");
    return p.join(local, "Google", "Chrome", "User Data");
  }
  if (platform === "darwin") {
    return p.join(homeDir, "Library", "Application Support", "Google", "Chrome");
  }
  const xdgConfig = env.XDG_CONFIG_HOME || p.join(homeDir, ".config");
  return p.join(xdgConfig, "google-chrome");
}

function assertSafeDirectoryName(name) {
  assertInput(
    typeof name === "string"
      && name.length > 0
      && name.length <= 128
      && name !== "."
      && name !== ".."
      && !name.includes("/")
      && !name.includes("\\")
      && !name.includes("\0")
      && !name.includes(":"),
    `无效的 Chrome Profile 目录名：${String(name)}`
  );
  return name;
}

function isRealDirectory(target, fsImpl = fs) {
  try {
    const stat = fsImpl.lstatSync(target);
    return stat.isDirectory() && !stat.isSymbolicLink();
  } catch {
    return false;
  }
}

function readJsonQuietly(filePath, fsImpl = fs) {
  try {
    const stat = fsImpl.lstatSync(filePath);
    if (!stat.isFile() || stat.isSymbolicLink()) return null;
    const parsed = JSON.parse(fsImpl.readFileSync(filePath, "utf8"));
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

function matchesRelativePrefix(partsLower, prefixes) {
  return prefixes.some(
    (prefix) =>
      partsLower.length >= prefix.length
      && prefix.every((segment, index) => partsLower[index] === segment)
  );
}

function shouldSkipAlways(entryName) {
  const lower = entryName.toLowerCase();
  return ALWAYS_SKIP_NAMES.has(lower) || lower.endsWith(".tmp");
}

function compareProfileDirectories(left, right) {
  if (left === right) return 0;
  if (left === "Default") return -1;
  if (right === "Default") return 1;
  const leftMatch = /^Profile (\d+)$/i.exec(left);
  const rightMatch = /^Profile (\d+)$/i.exec(right);
  if (leftMatch && rightMatch) return Number(leftMatch[1]) - Number(rightMatch[1]);
  if (leftMatch) return -1;
  if (rightMatch) return 1;
  return left.localeCompare(right, undefined, { numeric: true, sensitivity: "base" });
}

async function statChromeProfileTreeAsync(profilePath, { fsImpl = fs } = {}) {
  const stats = { totalBytes: 0, cacheBytes: 0, withoutCacheBytes: 0 };
  const useNativePromises = fsImpl === fs;
  const stack = [{ dir: profilePath, partsLower: [], inCache: false }];
  let visited = 0;

  while (stack.length) {
    const current = stack.pop();
    let entries;
    try {
      entries = useNativePromises
        ? await fsp.readdir(current.dir, { withFileTypes: true })
        : fsImpl.readdirSync(current.dir, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries) {
      if (entry.isSymbolicLink() || shouldSkipAlways(entry.name)) continue;
      const full = path.join(current.dir, entry.name);
      const partsLower = [...current.partsLower, entry.name.toLowerCase()];
      const inCache = current.inCache || matchesRelativePrefix(partsLower, PROFILE_CACHE_PATHS);
      try {
        if (entry.isDirectory()) {
          stack.push({ dir: full, partsLower, inCache });
        } else if (entry.isFile()) {
          const stat = useNativePromises ? await fsp.lstat(full) : fsImpl.lstatSync(full);
          stats.totalBytes += stat.size;
          if (inCache) stats.cacheBytes += stat.size;
          else stats.withoutCacheBytes += stat.size;
        }
      } catch {
        // Ignore transient files during scan.
      }
      visited += 1;
      if (visited % 100 === 0) {
        await new Promise((resolve) => setImmediate(resolve));
      }
    }
  }
  return stats;
}

function isPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err?.code === "EPERM";
  }
}

function tryOpenForLockProbe(filePath, flags, fsImpl = fs) {
  let fd = null;
  try {
    fd = fsImpl.openSync(filePath, flags);
    return false;
  } catch (err) {
    if (LOCK_ERROR_CODES.has(err?.code)) return true;
    return false;
  } finally {
    if (fd !== null) {
      try { fsImpl.closeSync(fd); } catch { /* ignore */ }
    }
  }
}

export function detectChromeLock(
  userDataDir,
  directories = [],
  { platform = process.platform, fsImpl = fs } = {}
) {
  // 1. Windows ProcessSingleton lockfile (opened by Chrome with GENERIC_WRITE | FILE_SHARE_READ).
  const lockfile = path.join(userDataDir, "lockfile");
  try {
    const stat = fsImpl.lstatSync(lockfile);
    if (stat.isFile() && !stat.isSymbolicLink()) {
      if (tryOpenForLockProbe(lockfile, "r+", fsImpl)) {
        return {
          locked: true,
          reason: "检测到 Google Chrome 正在运行（lockfile 已锁定），请完全关闭 Chrome（含系统托盘后台进程）后重试",
        };
      }
    }
  } catch {
    // ENOENT is normal when Chrome is closed.
  }

  // 2. SingletonLock (POSIX symlink to host-pid, or file on some environments).
  const singletonLock = path.join(userDataDir, "SingletonLock");
  try {
    const stat = fsImpl.lstatSync(singletonLock);
    if (stat.isSymbolicLink()) {
      let target = "";
      try { target = fsImpl.readlinkSync(singletonLock); } catch { /* ignore */ }
      const match = /-(\d+)$/.exec(target);
      if (!match || isPidAlive(Number(match[1]))) {
        return {
          locked: true,
          reason: "检测到 Google Chrome 正在运行（SingletonLock），请完全关闭 Chrome 后重试",
        };
      }
    } else if (stat.isFile()) {
      if (platform !== "win32" || tryOpenForLockProbe(singletonLock, "r+", fsImpl)) {
        return {
          locked: true,
          reason: "检测到 Google Chrome 正在运行（SingletonLock），请完全关闭 Chrome 后重试",
        };
      }
    }
  } catch {
    // ENOENT
  }

  // 3. Per-profile active file locks (Chrome on Windows holds exclusive handles on Network/Cookies & LevelDB LOCK).
  for (const directory of directories) {
    const profilePath = path.join(userDataDir, directory);
    const probes = [
      [path.join(profilePath, "Network", "Cookies"), "r"],
      [path.join(profilePath, "Cookies"), "r"],
      [path.join(profilePath, "Local Storage", "leveldb", "LOCK"), "r+"],
      [path.join(profilePath, "LOCK"), "r+"],
    ];
    for (const [probePath, flags] of probes) {
      try {
        const stat = fsImpl.lstatSync(probePath);
        if (!stat.isFile() || stat.isSymbolicLink()) continue;
      } catch {
        continue;
      }
      if (tryOpenForLockProbe(probePath, flags, fsImpl)) {
        return {
          locked: true,
          reason: `检测到 Profile「${directory}」正被 Google Chrome 占用，请完全关闭 Chrome（含托盘后台进程）后重试`,
        };
      }
    }
  }

  return { locked: false, reason: null };
}

function resolveLocalizedExtensionName(rawName, versionDir, extId, fsImpl = fs) {
  if (typeof rawName !== "string" || !rawName.trim()) {
    return KNOWN_PROXY_EXTENSION_NAMES[extId] ?? extId;
  }
  const trimmed = rawName.trim();
  const msgMatch = /^__MSG_(.+)__$/.exec(trimmed);
  if (!msgMatch) return trimmed;
  const keyLower = msgMatch[1].toLowerCase();
  if (versionDir) {
    for (const localeDir of ["zh_CN", "zh", "en", "en_US"]) {
      const messages = readJsonQuietly(path.join(versionDir, "_locales", localeDir, "messages.json"), fsImpl);
      if (!messages) continue;
      for (const [key, entry] of Object.entries(messages)) {
        if (key.toLowerCase() === keyLower && typeof entry?.message === "string" && entry.message.trim()) {
          return entry.message.trim();
        }
      }
    }
  }
  return KNOWN_PROXY_EXTENSION_NAMES[extId] ?? extId;
}

function hasProxyPermission(manifest, setting) {
  const lists = [
    manifest?.permissions,
    setting?.active_permissions?.api,
    setting?.granted_permissions?.api,
  ];
  return lists.some((list) => Array.isArray(list) && list.includes("proxy"));
}

function latestExtensionVersionDir(extRoot, fsImpl = fs) {
  try {
    const entries = fsImpl
      .readdirSync(extRoot, { withFileTypes: true })
      .filter((entry) => entry.isDirectory() && !entry.isSymbolicLink())
      .map((entry) => entry.name)
      .sort((a, b) => b.localeCompare(a, undefined, { numeric: true }));
    return entries.length ? path.join(extRoot, entries[0]) : null;
  } catch {
    return null;
  }
}

export function detectProxyExtensions(profilePath, prefs, securePrefs, { fsImpl = fs } = {}) {
  const settingsMap = new Map();
  for (const source of [prefs?.extensions?.settings, securePrefs?.extensions?.settings]) {
    if (!source || typeof source !== "object") continue;
    for (const [extId, setting] of Object.entries(source)) {
      if (setting && typeof setting === "object") {
        settingsMap.set(extId, { ...(settingsMap.get(extId) ?? {}), ...setting });
      }
    }
  }

  const extRoot = path.join(profilePath, "Extensions");
  if (isRealDirectory(extRoot, fsImpl)) {
    try {
      for (const entry of fsImpl.readdirSync(extRoot, { withFileTypes: true })) {
        if (!entry.isDirectory() || entry.isSymbolicLink()) continue;
        if (!settingsMap.has(entry.name)) settingsMap.set(entry.name, {});
      }
    } catch {
      // ignore
    }
  }

  const found = [];
  for (const [extId, setting] of settingsMap.entries()) {
    // Skip explicitly disabled or uninstalled extensions.
    if (setting.state === 0 || setting.state === 2) continue;
    if (Array.isArray(setting.disable_reasons) && setting.disable_reasons.length > 0) continue;
    if (setting.was_installed_by_default === true && setting.from_webstore !== true && !setting.manifest) continue;

    let versionDir = null;
    if (typeof setting.path === "string" && setting.path) {
      const candidate = path.isAbsolute(setting.path)
        ? setting.path
        : path.join(extRoot, setting.path);
      if (isRealDirectory(candidate, fsImpl)) versionDir = candidate;
    }
    if (!versionDir) {
      const candidateRoot = path.join(extRoot, extId);
      if (isRealDirectory(candidateRoot, fsImpl)) versionDir = latestExtensionVersionDir(candidateRoot, fsImpl);
    }

    const diskManifest = versionDir ? readJsonQuietly(path.join(versionDir, "manifest.json"), fsImpl) : null;
    const manifest = diskManifest ?? (setting.manifest && typeof setting.manifest === "object" ? setting.manifest : null);
    if (!hasProxyPermission(manifest, setting)) continue;

    const name = resolveLocalizedExtensionName(manifest?.name ?? setting.manifest?.name, versionDir, extId, fsImpl);
    found.push({ id: extId.slice(0, 128), name: name.slice(0, 200) });
  }

  return found.sort((a, b) => a.name.localeCompare(b.name));
}

export function hasEnabledProxyExtensionsInProfile(windowProfileDir, { fsImpl = fs } = {}) {
  const defaultProfilePath = path.join(windowProfileDir, "Default");
  if (!isRealDirectory(defaultProfilePath, fsImpl)) return false;
  const prefs = readJsonQuietly(path.join(defaultProfilePath, "Preferences"), fsImpl);
  const securePrefs = readJsonQuietly(path.join(defaultProfilePath, "Secure Preferences"), fsImpl);
  return detectProxyExtensions(defaultProfilePath, prefs, securePrefs, { fsImpl }).length > 0;
}

function resolvePrimaryAccount(prefs) {
  const primaryId =
    typeof prefs?.google?.services?.account_id === "string"
      ? prefs.google.services.account_id.trim()
      : "";
  if (!primaryId || !Array.isArray(prefs?.account_info)) return null;
  return (
    prefs.account_info.find(
      (entry) =>
        entry &&
        typeof entry === "object" &&
        (entry.account_id === primaryId || entry.gaia === primaryId || entry.email === primaryId)
    ) ?? null
  );
}

export function gaiaIdHashBase64(gaiaId) {
  return createHash("sha256").update(String(gaiaId), "utf8").digest("base64");
}

function resolveAccountSyncTypes(sync, candidateKeys) {
  const perAccount = sync?.selected_types_per_account;
  if (!perAccount || typeof perAccount !== "object") return null;
  for (const key of candidateKeys) {
    if (!key) continue;
    const entry = perAccount[key];
    if (entry && typeof entry === "object") return entry;
  }
  return null;
}

export function detectSyncState(prefs, email, gaiaId = null) {
  const primaryAccount = resolvePrimaryAccount(prefs);
  const primaryGaiaId =
    (typeof primaryAccount?.gaia === "string" && primaryAccount.gaia.trim())
    || (typeof gaiaId === "string" && gaiaId.trim())
    || (typeof prefs?.google?.services?.account_id === "string" && prefs.google.services.account_id.trim())
    || (typeof primaryAccount?.account_id === "string" && primaryAccount.account_id.trim())
    || null;
  const normalizedEmail = typeof email === "string" ? email.trim() : "";
  const hasCurrentAccount = Boolean(normalizedEmail || primaryGaiaId);
  if (!hasCurrentAccount) return "disabled";
  if (!prefs || typeof prefs !== "object") return "unknown";

  const sync = prefs.sync;
  if (!sync || typeof sync !== "object") return "unknown";
  if (sync.suppress_start === true) return "disabled";
  if (
    sync.keep_everything_synced === true
    || sync.requested === true
    || sync.has_setup_completed === true
  ) {
    return "enabled";
  }

  const gaiaIds = new Set(
    [
      typeof primaryAccount?.gaia === "string" ? primaryAccount.gaia.trim() : null,
      typeof gaiaId === "string" ? gaiaId.trim() : null,
      typeof prefs?.google?.services?.account_id === "string"
        ? prefs.google.services.account_id.trim()
        : null,
    ].filter(Boolean)
  );
  const candidateKeys = new Set([...gaiaIds].map(gaiaIdHashBase64));
  const accountTypes = resolveAccountSyncTypes(sync, candidateKeys);
  if (accountTypes && Object.values(accountTypes).some((enabled) => enabled === true)) {
    return "enabled";
  }

  return "unknown";
}

function nearestExistingDirectory(value, fsImpl = fs) {
  let current = path.resolve(value);
  while (!fsImpl.existsSync(current)) {
    const parent = path.dirname(current);
    if (parent === current) return null;
    current = parent;
  }
  try {
    const stat = fsImpl.statSync(current);
    return stat.isDirectory() ? current : path.dirname(current);
  } catch {
    return null;
  }
}

function availableDiskBytes(targetPath, fsImpl = fs) {
  if (typeof fsImpl.statfsSync !== "function") return null;
  const dir = nearestExistingDirectory(targetPath, fsImpl);
  if (!dir) return null;
  try {
    const stats = fsImpl.statfsSync(dir);
    const bytes = Number(stats.bavail) * Number(stats.bsize);
    return Number.isFinite(bytes) && bytes >= 0 ? bytes : null;
  } catch {
    return null;
  }
}

function isProfileDirectory(profilePath, fsImpl = fs) {
  if (!isRealDirectory(profilePath, fsImpl)) return false;
  return PROFILE_ARTIFACT_CANDIDATES.some((segments) => {
    try {
      const stat = fsImpl.lstatSync(path.join(profilePath, ...segments));
      return stat.isFile() && !stat.isSymbolicLink();
    } catch {
      return false;
    }
  });
}

export function buildSanitizedLocalState(sourceLocalState, sourceDirectory, fallbackName = null) {
  const result = {};
  if (sourceLocalState && typeof sourceLocalState === "object") {
    if (sourceLocalState.os_crypt && typeof sourceLocalState.os_crypt === "object") {
      result.os_crypt = structuredClone(sourceLocalState.os_crypt);
    }
  }
  const sourceCache = sourceLocalState?.profile?.info_cache;
  const sourceEntry =
    sourceCache && typeof sourceCache === "object"
    && sourceCache[sourceDirectory] && typeof sourceCache[sourceDirectory] === "object"
      ? structuredClone(sourceCache[sourceDirectory])
      : {};
  if (fallbackName && !sourceEntry.name) {
    sourceEntry.name = fallbackName;
  }
  result.profile = {
    info_cache: { Default: sourceEntry },
    last_used: "Default",
    last_active_profiles: ["Default"],
    profiles_order: ["Default"],
  };
  result.browser = {
    show_profile_picker_on_startup: false,
  };
  return result;
}

export async function scanChromeUserData({
  userDataDir = null,
  dataRoot,
  existingWindows = [],
  platform = process.platform,
  env = process.env,
  homeDir = os.homedir(),
  fsImpl = fs,
} = {}) {
  const rawInput = typeof userDataDir === "string" ? userDataDir.trim() : "";
  const resolvedDir = rawInput
    ? path.resolve(rawInput)
    : path.resolve(defaultChromeUserDataDir({ platform, env, homeDir }));
  const availableBytes = dataRoot ? availableDiskBytes(dataRoot, fsImpl) : null;

  if (!isRealDirectory(resolvedDir, fsImpl)) {
    return {
      userDataDir: resolvedDir,
      exists: false,
      hasLocalState: false,
      hasOsCrypt: false,
      hasDpapiKey: false,
      hasAppBoundEncryption: false,
      chromeRunning: false,
      lockReason: null,
      availableBytes,
      profiles: [],
    };
  }

  const localStatePath = path.join(resolvedDir, "Local State");
  const localState = readJsonQuietly(localStatePath, fsImpl);
  const hasLocalState = localState !== null;
  const osCrypt = localState?.os_crypt;
  const hasDpapiKey = Boolean(
    osCrypt && typeof osCrypt === "object"
    && typeof osCrypt.encrypted_key === "string" && osCrypt.encrypted_key.length > 0
  );
  const hasAppBoundEncryption = Boolean(
    osCrypt && typeof osCrypt === "object"
    && typeof osCrypt.app_bound_encrypted_key === "string" && osCrypt.app_bound_encrypted_key.length > 0
  );
  const hasOsCrypt = hasDpapiKey || hasAppBoundEncryption;

  const infoCache = localState?.profile?.info_cache && typeof localState.profile.info_cache === "object"
    ? localState.profile.info_cache
    : {};

  const candidateDirs = new Set();
  for (const key of Object.keys(infoCache)) {
    if (EXCLUDED_PROFILE_NAMES.has(key.toLowerCase())) continue;
    try {
      assertSafeDirectoryName(key);
      candidateDirs.add(key);
    } catch {
      // Ignore unsafe keys in malformed Local State.
    }
  }
  try {
    for (const entry of fsImpl.readdirSync(resolvedDir, { withFileTypes: true })) {
      if (!entry.isDirectory() || entry.isSymbolicLink()) continue;
      if (EXCLUDED_PROFILE_NAMES.has(entry.name.toLowerCase())) continue;
      if (/^(Default|Profile \d+)$/i.test(entry.name)) {
        candidateDirs.add(entry.name);
      }
    }
  } catch {
    // ignore
  }

  const validDirectories = [...candidateDirs]
    .filter((dir) => isProfileDirectory(path.join(resolvedDir, dir), fsImpl))
    .sort(compareProfileDirectories);

  const lock = detectChromeLock(resolvedDir, validDirectories, { platform, fsImpl });

  const importedCounts = new Map();
  const normalizedSourceRoot = normalizePathKey(resolvedDir, platform);
  for (const win of existingWindows) {
    const src = win?.importedChromeSource;
    if (!src || typeof src !== "object") continue;
    if (
      typeof src.userDataDir === "string"
      && typeof src.directory === "string"
      && normalizePathKey(src.userDataDir, platform) === normalizedSourceRoot
    ) {
      const key = platform === "win32" ? src.directory.toLowerCase() : src.directory;
      importedCounts.set(key, (importedCounts.get(key) ?? 0) + 1);
    }
  }

  const profiles = [];
  for (const directory of validDirectories) {
    const profilePath = path.join(resolvedDir, directory);
    const info = infoCache[directory] && typeof infoCache[directory] === "object" ? infoCache[directory] : {};
    const prefs = readJsonQuietly(path.join(profilePath, "Preferences"), fsImpl);
    const securePrefs = readJsonQuietly(path.join(profilePath, "Secure Preferences"), fsImpl);
    const displayNameRaw =
      (typeof info.name === "string" && info.name.trim())
      || (typeof info.shortcut_name === "string" && info.shortcut_name.trim())
      || (typeof prefs?.profile?.name === "string" && prefs.profile.name.trim())
      || directory;
    const primaryAccount = resolvePrimaryAccount(prefs);
    const emailRaw =
      (typeof info.user_name === "string" && info.user_name.trim())
      || (typeof primaryAccount?.email === "string" && primaryAccount.email.trim())
      || null;
    const gaiaNameRaw =
      (typeof info.gaia_name === "string" && info.gaia_name.trim())
      || (typeof primaryAccount?.full_name === "string" && primaryAccount.full_name.trim())
      || null;
    const hasCookies =
      fsImpl.existsSync(path.join(profilePath, "Network", "Cookies"))
      || fsImpl.existsSync(path.join(profilePath, "Cookies"));
    const sizeStats = await statChromeProfileTreeAsync(profilePath, { fsImpl });
    const proxyExtensions = detectProxyExtensions(profilePath, prefs, securePrefs, { fsImpl });
    const syncState = detectSyncState(prefs, emailRaw, info.gaia_id);
    const countKey = platform === "win32" ? directory.toLowerCase() : directory;

    profiles.push({
      directory,
      displayName: displayNameRaw.slice(0, 200),
      email: emailRaw ? emailRaw.slice(0, 256) : null,
      gaiaName: gaiaNameRaw ? gaiaNameRaw.slice(0, 200) : null,
      totalBytes: sizeStats.totalBytes,
      withoutCacheBytes: sizeStats.withoutCacheBytes,
      cacheBytes: sizeStats.cacheBytes,
      hasCookies,
      hasSync: syncState === "enabled",
      syncState,
      proxyExtensions,
      alreadyImportedCount: importedCounts.get(countKey) ?? 0,
    });
  }

  return {
    userDataDir: resolvedDir,
    exists: true,
    hasLocalState,
    hasOsCrypt,
    hasDpapiKey,
    hasAppBoundEncryption,
    chromeRunning: lock.locked,
    lockReason: lock.reason,
    availableBytes,
    profiles,
  };
}

async function copyProfileTreeAsync({
  sourceDir,
  targetDir,
  skipCache,
  clearSessions,
  signal,
  isStopping,
  onBytesCopied,
}) {
  await fsp.mkdir(targetDir, { recursive: true });
  const stack = [{ src: sourceDir, dst: targetDir, partsLower: [] }];
  let copiedFiles = 0;

  while (stack.length) {
    if (signal?.aborted || isStopping?.()) {
      throw error("AGENT_DRAINING", "Agent 正在退出，已中止导入");
    }
    const current = stack.pop();
    let entries;
    try {
      entries = await fsp.readdir(current.src, { withFileTypes: true });
    } catch (cause) {
      if (LOCK_ERROR_CODES.has(cause?.code)) {
        throw error("RESOURCE_BUSY", "读取 Chrome Profile 失败：文件正被 Chrome 占用，请完全关闭 Chrome 后重试", cause);
      }
      throw cause;
    }

    for (const entry of entries) {
      if (signal?.aborted || isStopping?.()) {
        throw error("AGENT_DRAINING", "Agent 正在退出，已中止导入");
      }
      if (entry.isSymbolicLink() || shouldSkipAlways(entry.name)) continue;
      const partsLower = [...current.partsLower, entry.name.toLowerCase()];
      if (skipCache && matchesRelativePrefix(partsLower, PROFILE_CACHE_PATHS)) continue;
      if (clearSessions && matchesRelativePrefix(partsLower, SESSION_PATHS)) continue;

      const srcPath = path.join(current.src, entry.name);
      const dstPath = path.join(current.dst, entry.name);
      if (entry.isDirectory()) {
        await fsp.mkdir(dstPath, { recursive: true });
        stack.push({ src: srcPath, dst: dstPath, partsLower });
      } else if (entry.isFile()) {
        try {
          const stat = await fsp.lstat(srcPath);
          if (!stat.isFile() || stat.isSymbolicLink()) continue;
          await fsp.copyFile(srcPath, dstPath);
          copiedFiles += 1;
          onBytesCopied?.(stat.size);
        } catch (cause) {
          if (LOCK_ERROR_CODES.has(cause?.code)) {
            throw error(
              "RESOURCE_BUSY",
              `文件「${partsLower.join("/")}」正被 Chrome 占用，请完全关闭 Google Chrome 后重试`,
              cause
            );
          }
          if (cause?.code === "ENOENT") {
            throw error(
              "RESOURCE_BUSY",
              `文件「${partsLower.join("/")}」在复制期间发生变化或消失，请完全关闭 Google Chrome 后重试`,
              cause
            );
          }
          throw cause;
        }
        // Periodically yield so IPC heartbeats and progress events flush promptly.
        if (copiedFiles % 25 === 0) {
          await new Promise((resolve) => setImmediate(resolve));
        }
      }
    }
  }
}

export async function importChromeProfilesToTemporaryWindows({
  userDataDir = null,
  skipCache = true,
  clearSessions = true,
  items,
  dataRoot,
  profileRoot,
  validateProxy,
  normalizeWindow,
  commitWindow,
  operationId = randomUUID(),
  update = null,
  signal = null,
  isStopping = null,
  platform = process.platform,
  env = process.env,
  homeDir = os.homedir(),
  fsImpl = fs,
} = {}) {
  assertInput(Array.isArray(items) && items.length >= 1 && items.length <= 50, "请至少选择 1 个 Chrome Profile（单次最多 50 个）");
  const rawInput = typeof userDataDir === "string" ? userDataDir.trim() : "";
  const resolvedSource = rawInput
    ? path.resolve(rawInput)
    : path.resolve(defaultChromeUserDataDir({ platform, env, homeDir }));
  const resolvedDataRoot = path.resolve(dataRoot);
  const resolvedProfileRoot = path.resolve(profileRoot);

  assertInput(isRealDirectory(resolvedSource, fsImpl), `未找到 Chrome 用户数据目录：${resolvedSource}`);
  assertInput(
    !isPathWithin(resolvedDataRoot, resolvedSource, { platform })
    && !isPathWithin(resolvedSource, resolvedDataRoot, { platform }),
    "Chrome 用户数据目录不能与本应用数据目录互相包含"
  );

  const localState = readJsonQuietly(path.join(resolvedSource, "Local State"), fsImpl);
  const osCrypt = localState?.os_crypt;
  const hasAppBoundEncryption = Boolean(
    osCrypt && typeof osCrypt === "object"
    && typeof osCrypt.app_bound_encrypted_key === "string" && osCrypt.app_bound_encrypted_key.length > 0
  );

  const preparedItems = [];
  for (const item of items) {
    assertInput(item && typeof item === "object", "导入项格式无效");
    const directory = assertSafeDirectoryName(item.directory);
    const sourceProfilePath = path.join(resolvedSource, directory);
    assertInput(
      isProfileDirectory(sourceProfilePath, fsImpl),
      `源目录中不存在有效的 Chrome Profile：${directory}`
    );
    const normalized = normalizeWindow(item);
    validateProxy(normalized.proxyId);
    const prefs = readJsonQuietly(path.join(sourceProfilePath, "Preferences"), fsImpl);
    const securePrefs = readJsonQuietly(path.join(sourceProfilePath, "Secure Preferences"), fsImpl);
    const sizeStats = await statChromeProfileTreeAsync(sourceProfilePath, { fsImpl });
    const estimatedBytes = skipCache ? sizeStats.withoutCacheBytes : sizeStats.totalBytes;
    const proxyExtensions = detectProxyExtensions(sourceProfilePath, prefs, securePrefs, { fsImpl });
    const info = localState?.profile?.info_cache?.[directory];
    const infoEmail = info?.user_name;
    const primaryAccount = resolvePrimaryAccount(prefs);
    const email =
      (typeof infoEmail === "string" && infoEmail.trim())
      || (typeof primaryAccount?.email === "string" && primaryAccount.email.trim())
      || null;
    const syncState = detectSyncState(prefs, email, info?.gaia_id);
    preparedItems.push({
      directory,
      sourceProfilePath,
      normalized,
      estimatedBytes,
      proxyExtensions,
      syncState,
      hasSync: syncState === "enabled",
    });
  }

  const uniqueDirectories = [...new Set(preparedItems.map((item) => item.directory))];
  const lock = detectChromeLock(resolvedSource, uniqueDirectories, { platform, fsImpl });
  if (lock.locked) {
    throw error("RESOURCE_BUSY", lock.reason);
  }

  const totalBytes = preparedItems.reduce((sum, item) => sum + item.estimatedBytes, 0);
  const availableBytes = availableDiskBytes(resolvedDataRoot, fsImpl);
  if (availableBytes !== null) {
    const required = requiredFreeBytes(totalBytes);
    if (availableBytes < required) {
      throw error(
        "VALIDATION_FAILED",
        `目标磁盘可用空间不足：预计需要 ${Math.ceil(required / (1024 * 1024))} MB，当前可用 ${Math.floor(availableBytes / (1024 * 1024))} MB`
      );
    }
  }

  const safeOpId = String(operationId).replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 64) || randomUUID();
  const importingRoot = path.join(resolvedDataRoot, ".importing");
  const stagingRoot = path.join(importingRoot, `chrome-import-${safeOpId}`);

  await fsp.mkdir(stagingRoot, { recursive: true });
  await fsp.mkdir(resolvedProfileRoot, { recursive: true });

  const imported = [];
  const failed = [];
  let copiedBytes = 0;
  let lastProgressAt = 0;

  const emitProgress = (index, item, force = false) => {
    const now = Date.now();
    if (!force && now - lastProgressAt < 150) return;
    lastProgressAt = now;
    const ratio = totalBytes > 0
      ? Math.min(0.99, copiedBytes / totalBytes)
      : Math.min(0.99, index / Math.max(1, preparedItems.length));
    update?.({
      stage: "importing",
      message: `正在导入 ${index + 1}/${preparedItems.length}：${item.normalized.name}（${item.directory}）`,
      progress: ratio,
    });
  };

  try {
    for (let index = 0; index < preparedItems.length; index++) {
      if (signal?.aborted || isStopping?.()) {
        throw error("AGENT_DRAINING", "Agent 正在退出，已中止导入");
      }
      const item = preparedItems[index];
      const windowId = `tmp_${randomUUID()}`;
      const stagedWindowDir = path.join(stagingRoot, windowId);
      const stagedDefaultDir = path.join(stagedWindowDir, "Default");
      const finalWindowDir = path.join(resolvedProfileRoot, windowId);
      let promoted = false;

      emitProgress(index, item, true);

      try {
        // Re-check lock right before copying each profile.
        const stepLock = detectChromeLock(resolvedSource, [item.directory], { platform, fsImpl });
        if (stepLock.locked) throw error("RESOURCE_BUSY", stepLock.reason);

        await copyProfileTreeAsync({
          sourceDir: item.sourceProfilePath,
          targetDir: stagedDefaultDir,
          skipCache,
          clearSessions,
          signal,
          isStopping,
          onBytesCopied: (bytes) => {
            copiedBytes += bytes;
            emitProgress(index, item, false);
          },
        });

        // Write sanitized Local State preserving os_crypt while isolating single Default profile.
        const sanitizedLocalState = buildSanitizedLocalState(localState, item.directory, item.normalized.name);
        await fsp.writeFile(
          path.join(stagedWindowDir, "Local State"),
          JSON.stringify(sanitizedLocalState),
          "utf8"
        );

        // Apply native WebRTC anti-leak preference on the staged profile before promoting.
        applyWebrtcProfilePolicy(stagedWindowDir);

        // Re-verify Chrome was not reopened while copying before committing the staged profile.
        const postCopyLock = detectChromeLock(resolvedSource, [item.directory], { platform, fsImpl });
        if (postCopyLock.locked) throw error("RESOURCE_BUSY", postCopyLock.reason);

        await fsp.rename(stagedWindowDir, finalWindowDir);
        promoted = true;

        const now = new Date().toISOString();
        const record = {
          ...item.normalized,
          id: windowId,
          createdAt: now,
          updatedAt: now,
          timezone: item.normalized.timezoneMode === "fixed" ? item.normalized.timezone : null,
          locale: item.normalized.localeMode === "fixed" ? item.normalized.locale : null,
          exitIp: null,
          detectedAt: null,
          pendingProxyExtensionCheck: item.proxyExtensions.length > 0,
          importedChromeSource: {
            userDataDir: resolvedSource,
            directory: item.directory,
            importedAt: now,
          },
        };
        commitWindow(record);

        imported.push({
          directory: item.directory,
          windowId,
          name: item.normalized.name,
          proxyExtensions: item.proxyExtensions,
          hasSync: item.hasSync,
          syncState: item.syncState,
        });
      } catch (cause) {
        if (cause?.code === ERROR_CODES.AGENT_DRAINING) throw cause;
        if (!promoted) {
          await fsp.rm(stagedWindowDir, { recursive: true, force: true }).catch(() => {});
        } else {
          await fsp.rm(finalWindowDir, { recursive: true, force: true }).catch(() => {});
        }
        const normalizedErr = normalizeApplicationError(cause);
        const rawCode =
          typeof cause?.code === "string" && cause.code !== normalizedErr.code
            ? cause.code
            : null;
        failed.push({
          directory: item.directory,
          name: item.normalized.name,
          error: normalizedErr.message,
          code: normalizedErr.code,
          ...(rawCode ? { rawCode } : {}),
        });
      }
    }
  } finally {
    await fsp.rm(stagingRoot, { recursive: true, force: true }).catch(() => {});
    await fsp.rmdir(importingRoot).catch(() => {});
  }

  if (imported.length === 0 && failed.length > 0) {
    const first = failed[0];
    throw new ApplicationError(first.code, first.error, {
      retryable: first.code === ERROR_CODES.RESOURCE_BUSY,
      ...(first.rawCode ? { details: { causeCode: first.rawCode } } : {}),
    });
  }

  const result = {
    userDataDir: resolvedSource,
    hasAppBoundEncryption,
    total: preparedItems.length,
    succeededCount: imported.length,
    failedCount: failed.length,
    imported,
    failed,
  };
  update?.({
    stage: "completed",
    message: failed.length
      ? `已完成导入：成功 ${imported.length} 个，失败 ${failed.length} 个`
      : `成功导入 ${imported.length} 个 Chrome Profile`,
    progress: 1,
  });
  return result;
}
