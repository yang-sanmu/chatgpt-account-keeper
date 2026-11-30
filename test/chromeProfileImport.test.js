import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { EventEmitter } from "node:events";
import { createHash, randomUUID } from "node:crypto";
import { openKeeperRepository } from "../src/persistence/sqliteRepository.js";
import { createSqliteRuntimeAdapters } from "../src/persistence/runtimeAdapters.js";
import { TemporaryWindowManager, SqliteTemporaryWindowStore } from "../src/temporaryWindows.js";
import { ApplicationServices } from "../src/application/services.js";
import { assertRequestContract, assertMethodResultContract, assertOutgoingContract } from "../src/agent/contractValidator.js";
import { buildSanitizedLocalState, detectSyncState, gaiaIdHashBase64, scanChromeUserData } from "../src/chromeProfileImport.js";

const nodes = [
  { id: "custom_jp", name: "日本节点", enabled: true, missing: false, raw: { type: "http", server: "localhost", port: 31001 } },
  { id: "custom_us", name: "美国节点", enabled: true, missing: false, raw: { type: "http", server: "localhost", port: 31002 } },
];

function createSyntheticChromeUserData(root) {
  const userDataDir = path.join(root, "chrome-user-data");
  fs.mkdirSync(userDataDir, { recursive: true });

  const localState = {
    os_crypt: {
      encrypted_key: "RFBBUElfS0VZX0JBU0U2NA==",
      app_bound_encrypted_key: "QVBQX0JPVU5EX0tFWV8xMjM=",
    },
    profile: {
      last_used: "Profile 2",
      last_active_profiles: ["Default", "Profile 2"],
      info_cache: {
        Default: {
          name: "个人主号",
          user_name: "alice@gmail.com",
          gaia_name: "Alice",
          avatar_icon: "chrome://theme/IDR_PROFILE_AVATAR_1",
        },
        "Profile 1": {
          name: "工作环境",
          user_name: "work@company.com",
          gaia_name: "Alice Work",
        },
        "Profile 2": {
          name: "测试小号",
          user_name: "",
          gaia_name: "",
        },
        "System Profile": { name: "System" },
        "Guest Profile": { name: "Guest" },
      },
    },
    browser: {
      show_profile_picker_on_startup: true,
    },
  };
  fs.writeFileSync(path.join(userDataDir, "Local State"), JSON.stringify(localState), "utf8");

  // Default profile with cookies, cache, service worker storage, sessions, sync enabled, and SwitchyOmega enabled.
  const defDir = path.join(userDataDir, "Default");
  fs.mkdirSync(path.join(defDir, "Network"), { recursive: true });
  fs.mkdirSync(path.join(defDir, "Cache"), { recursive: true });
  fs.mkdirSync(path.join(defDir, "Service Worker", "ScriptCache"), { recursive: true });
  fs.mkdirSync(path.join(defDir, "Service Worker", "CacheStorage"), { recursive: true });
  fs.mkdirSync(path.join(defDir, "Sessions"), { recursive: true });
  const extVerDir = path.join(defDir, "Extensions", "padekgcemlokbadohgkifijomclgjgif", "2.5.21_0");
  fs.mkdirSync(path.join(extVerDir, "_locales", "zh_CN"), { recursive: true });
  fs.writeFileSync(path.join(defDir, "Network", "Cookies"), "encrypted-cookie-bytes-default");
  fs.writeFileSync(path.join(defDir, "Bookmarks"), "{\"roots\":{}}");
  fs.writeFileSync(path.join(defDir, "Cache", "data_0"), "x".repeat(4096));
  fs.writeFileSync(path.join(defDir, "Service Worker", "ScriptCache", "sw.js"), "self.addEventListener('fetch',()=>{})");
  fs.writeFileSync(path.join(defDir, "Service Worker", "CacheStorage", "index"), "offline-data");
  fs.writeFileSync(path.join(defDir, "Sessions", "Session_12345"), "old-open-tab");
  fs.writeFileSync(
    path.join(extVerDir, "manifest.json"),
    JSON.stringify({ name: "__MSG_manifest_app_name__", permissions: ["proxy", "storage"] })
  );
  fs.writeFileSync(
    path.join(extVerDir, "_locales", "zh_CN", "messages.json"),
    JSON.stringify({ manifest_app_name: { message: "Proxy SwitchyOmega" } })
  );
  fs.writeFileSync(
    path.join(defDir, "Preferences"),
    JSON.stringify({
      profile: { name: "个人主号" },
      sync: { keep_everything_synced: true, has_setup_completed: true },
      extensions: {
        settings: {
          padekgcemlokbadohgkifijomclgjgif: {
            state: 1,
            path: "padekgcemlokbadohgkifijomclgjgif/2.5.21_0",
          },
          disabledproxyext: {
            state: 0,
            manifest: { name: "Disabled VPN", permissions: ["proxy"] },
          },
        },
      },
    })
  );

  // Profile 1 with cookies and Login Data, no proxy extensions, sync off.
  const p1Dir = path.join(userDataDir, "Profile 1");
  fs.mkdirSync(path.join(p1Dir, "Network"), { recursive: true });
  fs.mkdirSync(path.join(p1Dir, "Code Cache"), { recursive: true });
  fs.writeFileSync(path.join(p1Dir, "Network", "Cookies"), "encrypted-cookie-bytes-p1");
  fs.writeFileSync(path.join(p1Dir, "Login Data"), "encrypted-passwords-p1");
  fs.writeFileSync(path.join(p1Dir, "Code Cache", "js_0"), "y".repeat(2048));
  fs.writeFileSync(path.join(p1Dir, "Preferences"), JSON.stringify({ profile: { name: "工作环境" } }));

  // Profile 2 minimal.
  const p2Dir = path.join(userDataDir, "Profile 2");
  fs.mkdirSync(p2Dir, { recursive: true });
  fs.writeFileSync(path.join(p2Dir, "Preferences"), JSON.stringify({ profile: { name: "测试小号" } }));

  // Excluded system/guest directories.
  fs.mkdirSync(path.join(userDataDir, "System Profile"), { recursive: true });
  fs.writeFileSync(path.join(userDataDir, "System Profile", "Preferences"), "{}");
  fs.mkdirSync(path.join(userDataDir, "Guest Profile"), { recursive: true });
  fs.writeFileSync(path.join(userDataDir, "Guest Profile", "Preferences"), "{}");

  return { userDataDir, localState };
}

async function createTestContext(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "keeper-chrome-import-"));
  const dataRoot = path.join(root, "data");
  fs.mkdirSync(dataRoot, { recursive: true });
  const repository = await openKeeperRepository({ filePath: path.join(dataRoot, "keeper.db") });
  repository.replaceProxyNodes(nodes);
  const store = new SqliteTemporaryWindowStore(repository);
  const launchedUrls = [];
  const manager = new TemporaryWindowManager({
    store,
    dataRoot,
    proxies: {
      getNodes: () => repository.getProxyState().nodes,
      ensureRunning: async () => {},
      proxyForNode: () => ({ server: "http://127.0.0.1:21000" }),
    },
    probe: async () => ({ timezone: "Asia/Tokyo", locale: "ja-JP", ip: "203.0.113.1" }),
    browserRuns: { listActive: () => [] },
    acquireChrome: async () => ({
      context: new EventEmitter(),
      page: { goto: async (url) => { launchedUrls.push(url); } },
      release: async () => ({ state: "closed" }),
    }),
  });
  const adapters = createSqliteRuntimeAdapters(repository);
  const services = new ApplicationServices({
    receiptStore: adapters.receiptStore,
    runtime: {
      store: adapters.store,
      temporaryWindows: manager,
      proxies: { getNodes: () => nodes, status: () => ({ running: false }) },
    },
  });
  manager.onChanged = (windows) => assertOutgoingContract(services.events.publish("temporaryWindows.changed", windows));
  t.after(async () => {
    services.dispose();
    await manager.shutdown();
    repository.close();
    fs.rmSync(root, { recursive: true, force: true });
  });
  return { root, dataRoot, repository, store, manager, services, launchedUrls };
}

test("buildSanitizedLocalState preserves os_crypt and isolates only the migrated profile as Default", () => {
  const source = {
    os_crypt: { encrypted_key: "ENC", app_bound_encrypted_key: "ABE" },
    profile: {
      last_used: "Profile 2",
      last_active_profiles: ["Default", "Profile 2"],
      info_cache: {
        Default: { name: "Other", user_name: "other@example.com" },
        "Profile 1": { name: "Work", user_name: "work@example.com" },
      },
    },
    browser: { show_profile_picker_on_startup: true },
  };
  const sanitized = buildSanitizedLocalState(source, "Profile 1");
  assert.deepEqual(sanitized.os_crypt, source.os_crypt);
  assert.deepEqual(Object.keys(sanitized.profile.info_cache), ["Default"]);
  assert.equal(sanitized.profile.info_cache.Default.name, "Work");
  assert.equal(sanitized.profile.info_cache.Default.user_name, "work@example.com");
  assert.equal(sanitized.profile.last_used, "Default");
  assert.deepEqual(sanitized.profile.last_active_profiles, ["Default"]);
  assert.equal(sanitized.browser.show_profile_picker_on_startup, false);
});

test("scanChromeUserData discovers profiles, excludes system/guest, distinguishes App-Bound encryption, resolves primary account, and detects modern sync & proxy extensions", async t => {
  const { root, dataRoot } = await createTestContext(t);
  const { userDataDir } = createSyntheticChromeUserData(root);

  // Add multi-account profile where Local State has no user_name and primary account is the second entry.
  const p3Dir = path.join(userDataDir, "Profile 3");
  fs.mkdirSync(p3Dir, { recursive: true });
  fs.writeFileSync(
    path.join(p3Dir, "Preferences"),
    JSON.stringify({
      profile: { name: "多账号配置" },
      google: { services: { account_id: "gaia-primary" } },
      account_info: [
        { account_id: "gaia-secondary", gaia: "gaia-secondary", email: "secondary@gmail.com", full_name: "Secondary" },
        { account_id: "gaia-primary", gaia: "gaia-primary", email: "primary@gmail.com", full_name: "Primary" },
      ],
      sync: { transport_data_per_account: { opaque_hash: { cache_guid: "abc" } } },
    })
  );

  // Add ambiguous multi-account profile with no primary account_id and leftover selected_types_per_account.
  const p4Dir = path.join(userDataDir, "Profile 4");
  fs.mkdirSync(p4Dir, { recursive: true });
  fs.writeFileSync(
    path.join(p4Dir, "Preferences"),
    JSON.stringify({
      profile: { name: "未登录残留配置" },
      account_info: [
        { account_id: "gaia-old-1", email: "old1@gmail.com", full_name: "Old 1" },
        { account_id: "gaia-old-2", email: "old2@gmail.com", full_name: "Old 2" },
      ],
      sync: { selected_types_per_account: { old_hash: { extensions: true } } },
    })
  );

  // Add modern Sync-to-Signin profile whose selected_types_per_account uses Chromium's GaiaIdHash::FromGaiaId().ToBase64().
  const p5GaiaId = "108765432109876543210";
  const p5GaiaHash = createHash("sha256").update(p5GaiaId, "utf8").digest("base64");
  const p5Dir = path.join(userDataDir, "Profile 5");
  fs.mkdirSync(p5Dir, { recursive: true });
  fs.writeFileSync(
    path.join(p5Dir, "Preferences"),
    JSON.stringify({
      profile: { name: "新版账号同步配置" },
      google: { services: { account_id: p5GaiaId } },
      account_info: [
        { account_id: p5GaiaId, gaia: p5GaiaId, email: "modern@gmail.com", full_name: "Modern" },
      ],
      sync: { selected_types_per_account: { [p5GaiaHash]: { extensions: true } } },
    })
  );

  const scan = await scanChromeUserData({ userDataDir, dataRoot });
  assert.equal(scan.exists, true);
  assert.equal(scan.hasLocalState, true);
  assert.equal(scan.hasOsCrypt, true);
  assert.equal(scan.hasDpapiKey, true);
  assert.equal(scan.hasAppBoundEncryption, true);
  assert.equal(scan.chromeRunning, false);
  assert.deepEqual(scan.profiles.map((p) => p.directory), ["Default", "Profile 1", "Profile 2", "Profile 3", "Profile 4", "Profile 5"]);

  const def = scan.profiles[0];
  assert.equal(def.displayName, "个人主号");
  assert.equal(def.email, "alice@gmail.com");
  assert.equal(def.hasCookies, true);
  assert.equal(def.hasSync, true);
  assert.equal(def.syncState, "enabled");
  assert.ok(def.cacheBytes >= 4096);
  assert.equal(def.totalBytes, def.cacheBytes + def.withoutCacheBytes);
  assert.deepEqual(def.proxyExtensions, [{ id: "padekgcemlokbadohgkifijomclgjgif", name: "Proxy SwitchyOmega" }]);

  const p1 = scan.profiles[1];
  assert.equal(p1.displayName, "工作环境");
  assert.equal(p1.email, "work@company.com");
  assert.equal(p1.hasSync, false);
  assert.equal(p1.syncState, "unknown");
  assert.deepEqual(p1.proxyExtensions, []);

  // Primary account matches google.services.account_id instead of blindly taking account_info[0],
  // and signed-in transport-only sync reports "unknown" instead of "disabled".
  const p3 = scan.profiles[3];
  assert.equal(p3.email, "primary@gmail.com");
  assert.equal(p3.gaiaName, "Primary");
  assert.equal(p3.syncState, "unknown");
  assert.equal(p3.hasSync, false);

  // Without a current primary account, email stays null and leftover per-account sync types report "disabled".
  const p4 = scan.profiles[4];
  assert.equal(p4.email, null);
  assert.equal(p4.gaiaName, null);
  assert.equal(p4.syncState, "disabled");
  assert.equal(p4.hasSync, false);

  // Modern Sync-to-Signin profile using Base64(SHA-256(gaia_id)) reports "enabled".
  const p5 = scan.profiles[5];
  assert.equal(p5.email, "modern@gmail.com");
  assert.equal(p5.syncState, "enabled");
  assert.equal(p5.hasSync, true);

  // Direct detectSyncState edge cases using Chromium's actual Base64(SHA-256(gaia_id)) key encoding:
  const gaia1Hash = createHash("sha256").update("gaia-1", "utf8").digest("base64");
  assert.equal(gaiaIdHashBase64("gaia-1"), gaia1Hash);
  assert.equal(
    detectSyncState(
      {
        google: { services: { account_id: "gaia-1" } },
        sync: { selected_types_per_account: { [gaia1Hash]: { extensions: true } } },
      },
      "u@gmail.com"
    ),
    "enabled"
  );
  // Matches via Local State gaia_id fallback when Preferences lacks google.services.account_id.
  assert.equal(
    detectSyncState(
      {
        sync: { selected_types_per_account: { [gaia1Hash]: { extensions: true } } },
      },
      "u@gmail.com",
      "gaia-1"
    ),
    "enabled"
  );
  // Legacy email-as-account_id resolves actual numeric gaia from account_info before hashing.
  assert.equal(
    detectSyncState(
      {
        google: { services: { account_id: "u@gmail.com" } },
        account_info: [{ account_id: "u@gmail.com", gaia: "gaia-1", email: "u@gmail.com" }],
        sync: { selected_types_per_account: { [gaia1Hash]: { extensions: true } } },
      },
      "u@gmail.com"
    ),
    "enabled"
  );
  // Signed-in account whose per-account entry belongs to a different account's hash (or unhashed raw key) reports "unknown".
  assert.equal(
    detectSyncState(
      {
        google: { services: { account_id: "gaia-2" } },
        sync: { selected_types_per_account: { [gaia1Hash]: { extensions: true } } },
      },
      "u2@gmail.com"
    ),
    "unknown"
  );
  assert.equal(
    detectSyncState(
      {
        google: { services: { account_id: "gaia-1" } },
        sync: { selected_types_per_account: { "gaia-1": { extensions: true } } },
      },
      "u@gmail.com"
    ),
    "unknown"
  );
  // Signed-in account with only transport records and no explicit switches reports "unknown".
  assert.equal(
    detectSyncState(
      {
        google: { services: { account_id: "gaia-1" } },
        sync: { transport_data_per_account: { [gaia1Hash]: { cache_guid: "g1" } } },
      },
      "u@gmail.com"
    ),
    "unknown"
  );
  // No current account with leftover selected_types_per_account reports "disabled".
  assert.equal(
    detectSyncState({ sync: { selected_types_per_account: { [gaia1Hash]: { extensions: true } } } }, null),
    "disabled"
  );
  assert.equal(detectSyncState({ sync: { suppress_start: true } }, "u@gmail.com"), "disabled");
  assert.equal(detectSyncState({}, "u@gmail.com"), "unknown");
  assert.equal(detectSyncState({}, null), "disabled");
});

test("importChromeProfiles preserves Service Workers, gates proxy-extension first open to chrome://extensions/, rejects corrupt Preferences, and normalizes storage errors for IPC", async t => {
  const { root, dataRoot, manager, services, launchedUrls } = await createTestContext(t);
  const { userDataDir, localState } = createSyntheticChromeUserData(root);

  const scanReq = { id: "s1", method: "temporaryWindows.scanChromeProfiles", commandId: randomUUID(), params: { userDataDir } };
  assertRequestContract(scanReq);
  const scanOp = await services.execute(scanReq);
  assertMethodResultContract("temporaryWindows.scanChromeProfiles", scanOp);
  const scanDone = await services.operations.waitForTerminal(scanOp.id);
  assert.equal(scanDone.state, "succeeded");
  assert.equal(scanDone.result.profiles.length, 3);

  const importReq = {
    id: "i1",
    method: "temporaryWindows.importChromeProfiles",
    commandId: randomUUID(),
    params: {
      userDataDir,
      skipCache: true,
      clearSessions: true,
      items: [
        {
          directory: "Default",
          name: "Chrome 个人主号",
          proxyId: "custom_jp",
          homepage: "https://chatgpt.com/",
          linkedAccounts: [{ site: "Google", accounts: ["alice@gmail.com"] }],
        },
        {
          directory: "Profile 1",
          name: "Chrome 工作环境",
          proxyId: "custom_us",
          homepage: "https://github.com/",
          linkedAccounts: [
            { site: "Google", accounts: ["work@company.com"] },
            { site: "GitHub", accounts: ["alice-work"] },
          ],
        },
      ],
    },
  };
  assertRequestContract(importReq);
  const op = await services.execute(importReq);
  assertMethodResultContract("temporaryWindows.importChromeProfiles", op);
  const done = await services.operations.waitForTerminal(op.id);
  assert.equal(done.state, "succeeded");
  assert.equal(done.result.succeededCount, 2);
  assert.equal(done.result.failedCount, 0);
  assert.equal(done.result.hasAppBoundEncryption, true);

  const windows = manager.list();
  assert.equal(windows.length, 2);
  assertMethodResultContract("temporaryWindows.list", windows);

  const first = windows.find((w) => w.name === "Chrome 个人主号");
  const second = windows.find((w) => w.name === "Chrome 工作环境");
  assert.ok(first && second);
  assert.equal(first.pendingProxyExtensionCheck, true);
  assert.equal(second.pendingProxyExtensionCheck, false);
  assert.deepEqual(first.linkedAccounts, [{ site: "Google", accounts: ["alice@gmail.com"] }]);
  assert.deepEqual(second.linkedAccounts, [
    { site: "Google", accounts: ["work@company.com"] },
    { site: "GitHub", accounts: ["alice-work"] },
  ]);

  // Closing without disabling proxy extensions keeps pendingProxyExtensionCheck=true and routes next open back to chrome://extensions/.
  await manager.open(first.id);
  assert.equal(launchedUrls[0], "chrome://extensions/");
  assert.equal(manager.list().find((w) => w.id === first.id).pendingProxyExtensionCheck, true);
  await manager.close(first.id);
  assert.equal(manager.list().find((w) => w.id === first.id).pendingProxyExtensionCheck, true);
  await manager.open(first.id);
  assert.equal(launchedUrls[1], "chrome://extensions/");

  // Simulate user disabling SwitchyOmega before closing Chrome; flag clears and next open goes to homepage.
  const firstDir = path.join(dataRoot, "temporary-windows", first.id);
  const firstPrefsPath = path.join(firstDir, "Default", "Preferences");
  const updatedFirstPrefs = JSON.parse(fs.readFileSync(firstPrefsPath, "utf8"));
  updatedFirstPrefs.extensions.settings.padekgcemlokbadohgkifijomclgjgif.state = 0;
  fs.writeFileSync(firstPrefsPath, JSON.stringify(updatedFirstPrefs), "utf8");
  await manager.close(first.id);
  assert.equal(manager.list().find((w) => w.id === first.id).pendingProxyExtensionCheck, false);
  await manager.open(first.id);
  assert.equal(launchedUrls[2], "https://chatgpt.com/");
  await manager.close(first.id);

  // Verify Default profile files copied, HTTP cache & sessions skipped, Service Worker preserved, Local State sanitized, WebRTC applied.
  assert.equal(fs.readFileSync(path.join(firstDir, "Default", "Network", "Cookies"), "utf8"), "encrypted-cookie-bytes-default");
  assert.equal(fs.existsSync(path.join(firstDir, "Default", "Bookmarks")), true);
  assert.equal(fs.existsSync(path.join(firstDir, "Default", "Cache")), false);
  assert.equal(fs.existsSync(path.join(firstDir, "Default", "Sessions")), false);
  assert.equal(fs.existsSync(path.join(firstDir, "Default", "Service Worker", "ScriptCache", "sw.js")), true);
  assert.equal(fs.existsSync(path.join(firstDir, "Default", "Service Worker", "CacheStorage", "index")), true);
  const firstLocalState = JSON.parse(fs.readFileSync(path.join(firstDir, "Local State"), "utf8"));
  assert.deepEqual(firstLocalState.os_crypt, localState.os_crypt);
  assert.deepEqual(Object.keys(firstLocalState.profile.info_cache), ["Default"]);
  assert.equal(firstLocalState.profile.info_cache.Default.user_name, "alice@gmail.com");
  const firstPrefs = JSON.parse(fs.readFileSync(path.join(firstDir, "Default", "Preferences"), "utf8"));
  assert.equal(firstPrefs.webrtc.ip_handling_policy, "disable_non_proxied_udp");

  // Verify Profile 1 was remapped to Default cleanly without leaking Default's email.
  const secondDir = path.join(dataRoot, "temporary-windows", second.id);
  assert.equal(fs.readFileSync(path.join(secondDir, "Default", "Network", "Cookies"), "utf8"), "encrypted-cookie-bytes-p1");
  assert.equal(fs.readFileSync(path.join(secondDir, "Default", "Login Data"), "utf8"), "encrypted-passwords-p1");
  assert.equal(fs.existsSync(path.join(secondDir, "Default", "Code Cache")), false);
  const secondLocalState = JSON.parse(fs.readFileSync(path.join(secondDir, "Local State"), "utf8"));
  assert.deepEqual(secondLocalState.os_crypt, localState.os_crypt);
  assert.equal(secondLocalState.profile.info_cache.Default.user_name, "work@company.com");

  // Original Chrome User Data remains completely untouched.
  assert.equal(fs.existsSync(path.join(userDataDir, "Default", "Cache", "data_0")), true);
  assert.equal(fs.existsSync(path.join(userDataDir, "Default", "Sessions", "Session_12345")), true);
  assert.equal(fs.existsSync(path.join(dataRoot, ".importing")), false);

  // Re-scanning reports alreadyImportedCount = 1 for Default and Profile 1, 0 for Profile 2.
  const rescan = await manager.scanChromeProfiles({ userDataDir });
  assert.equal(rescan.profiles.find((p) => p.directory === "Default").alreadyImportedCount, 1);
  assert.equal(rescan.profiles.find((p) => p.directory === "Profile 1").alreadyImportedCount, 1);
  assert.equal(rescan.profiles.find((p) => p.directory === "Profile 2").alreadyImportedCount, 0);

  // Corrupt Preferences fails import cleanly instead of creating an unopenable window.
  fs.writeFileSync(path.join(userDataDir, "Profile 2", "Preferences"), "{not-valid-json");
  const badPrefOp = await services.execute({
    id: "i-corrupt",
    method: "temporaryWindows.importChromeProfiles",
    commandId: randomUUID(),
    params: {
      userDataDir,
      items: [{ directory: "Profile 2", name: "损坏配置", proxyId: "custom_jp" }],
    },
  });
  const badPrefDone = await services.operations.waitForTerminal(badPrefOp.id);
  assert.equal(badPrefDone.state, "failed");
  assert.equal(badPrefDone.error.code, "INTERNAL");
  assertMethodResultContract("operations.get", await services.invoke("operations.get", { id: badPrefOp.id }));
  assert.equal(manager.list().length, 2);

  // Underlying storage error codes (e.g. SQLITE_FULL) are normalized into stable IPC error codes.
  const originalSave = manager.store.save.bind(manager.store);
  manager.store.save = () => {
    const err = new Error("database or disk is full");
    err.code = "SQLITE_FULL";
    throw err;
  };
  try {
    const fullOp = await services.execute({
      id: "i-full",
      method: "temporaryWindows.importChromeProfiles",
      commandId: randomUUID(),
      params: {
        userDataDir,
        items: [{ directory: "Profile 1", name: "磁盘满测试", proxyId: "custom_jp" }],
      },
    });
    const fullDone = await services.operations.waitForTerminal(fullOp.id);
    assert.equal(fullDone.state, "failed");
    assert.equal(fullDone.error.code, "INTERNAL");
    assert.equal(fullDone.error.details.causeCode, "SQLITE_FULL");
    assertMethodResultContract("operations.get", await services.invoke("operations.get", { id: fullOp.id }));
    assertOutgoingContract(services.events.publish("operation.changed", fullDone));
  } finally {
    manager.store.save = originalSave;
  }
});

test("scan and import detect active Chrome lock and reject unsafe paths", async t => {
  const { root, dataRoot, manager } = await createTestContext(t);
  const { userDataDir } = createSyntheticChromeUserData(root);

  // Reject path traversal and overlapping dataRoot.
  await assert.rejects(
    manager.importChromeProfiles({
      userDataDir,
      items: [{ directory: "../escape", name: "bad", proxyId: "custom_jp" }],
    }),
    { code: "VALIDATION_FAILED" }
  );
  await assert.rejects(
    manager.importChromeProfiles({
      userDataDir: dataRoot,
      items: [{ directory: "Default", name: "bad", proxyId: "custom_jp" }],
    }),
    { code: "VALIDATION_FAILED" }
  );

  // Simulate active Chrome SingletonLock pointing to current live PID (on POSIX) or locked file handle.
  if (process.platform === "win32") {
    // On Windows, create a SingletonLock symlink to current process PID is not needed when we test via fsImpl lock probe,
    // so test with a custom fsImpl simulating EBUSY on lockfile!
    const lockPath = path.join(userDataDir, "lockfile");
    fs.writeFileSync(lockPath, "");
    const lockedFs = {
      ...fs,
      openSync(file, flags) {
        if (path.resolve(file).toLowerCase() === path.resolve(lockPath).toLowerCase()) {
          const err = new Error("EBUSY");
          err.code = "EBUSY";
          throw err;
        }
        return fs.openSync(file, flags);
      },
    };
    const scanLocked = await scanChromeUserData({ userDataDir, dataRoot, fsImpl: lockedFs });
    assert.equal(scanLocked.chromeRunning, true);
    assert.match(scanLocked.lockReason, /lockfile/);
  } else {
    fs.symlinkSync(`localhost-${process.pid}`, path.join(userDataDir, "SingletonLock"));
    const scanLocked = await scanChromeUserData({ userDataDir, dataRoot });
    assert.equal(scanLocked.chromeRunning, true);
    await assert.rejects(
      manager.importChromeProfiles({
        userDataDir,
        items: [{ directory: "Default", name: "blocked", proxyId: "custom_jp" }],
      }),
      { code: "RESOURCE_BUSY" }
    );
  }
});
