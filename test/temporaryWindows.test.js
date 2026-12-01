import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import fsp from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import http from "node:http";
import { EventEmitter } from "node:events";
import { randomUUID } from "node:crypto";
import { openKeeperRepository } from "../src/persistence/sqliteRepository.js";
import { createSqliteRuntimeAdapters } from "../src/persistence/runtimeAdapters.js";
import { TemporaryWindowManager, SqliteTemporaryWindowStore, normalizeTemporaryWindow } from "../src/temporaryWindows.js";
import * as proxies from "../src/proxyManager.js";
import { configureStoreBackend } from "../src/store.js";
import { ApplicationServices } from "../src/application/services.js";
import { assertRequestContract, assertMethodResultContract, assertOutgoingContract } from "../src/agent/contractValidator.js";
import { lookupThroughProxy } from "../src/geo.js";
import { ApplicationEventBus } from "../src/application/events.js";
import { EdgeNotFoundError } from "../src/browser.js";
import { errorEnvelope } from "../src/application/errors.js";

const config = { name: "日本窗口", note: "测试备注", homepage: "https://example.com/", proxyId: "custom_tokyo" };
const nodes = ["tokyo", "berlin"].map(name => ({ id: `custom_${name}`, name,
  enabled: true, missing: false, raw: { type: "http", server: "localhost", port: name === "tokyo" ? 31001 : 31002 } }));
const tick = () => new Promise(resolve => setImmediate(resolve));

async function fixture(t, overrides = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "keeper-temporary-"));
  const repository = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  repository.replaceProxyNodes(nodes);
  const store = new SqliteTemporaryWindowStore(repository);
  const launched = [];
  const runs = new Map();
  const registry = { listActive: () => [...runs.values()], close: async id => {
    const run = runs.get(id); if (!run) return null;
    if (run.state === "close_failed") return run;
    runs.delete(id); return { ...run, state: "closed" };
  }, recheck: async id => { runs.delete(id); return { state: "closed" }; } };
  const manager = new TemporaryWindowManager({ store, dataRoot: root, browserRuns: registry,
    proxies: { getNodes: () => repository.getProxyState().nodes, ensureRunning: async () => {},
      proxyForNode: id => ({ server: `http://127.0.0.1:${id === config.proxyId ? 21000 : 21001}` }) },
    probe: async () => ({ timezone: "Asia/Tokyo", locale: "ja-JP", ip: "203.0.113.1" }),
    acquireChrome: async request => {
      const context = new EventEmitter();
      const run = { browserRunId: randomUUID(), accountId: request.accountId, state: "running" };
      runs.set(run.browserRunId, run);
      const value = { request, context, page: { goto: async url => { value.url = url; } },
        release: async () => { context.emit("close"); return registry.close(run.browserRunId); } };
      launched.push(value); return value;
    }, ...overrides });
  t.after(async () => {
    await manager.shutdown(); await tick(); repository.close();
    assert.equal(path.dirname(root), os.tmpdir());
    fs.rmSync(root, { recursive: true, force: true });
  });
  return { root, repository, store, manager, launched, runs, registry };
}

test("temporary windows bind nodes without creating accounts/groups; configuration survives a database reopen", async t => {
  const { root, manager, repository } = await fixture(t);
  const value = manager.save(config);
  assertMethodResultContract("temporaryWindows.save", value);
  assert.deepEqual(repository.listAccounts(), []); assert.deepEqual(repository.listGroups(), []);
  await manager.detect(value.id);
  const second = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  try {
    const saved = new SqliteTemporaryWindowStore(second).get(value.id);
    assert.equal(saved.name, config.name); assert.equal(saved.proxyId, config.proxyId);
    assert.equal(saved.timezone, "Asia/Tokyo"); assert.equal(saved.exitIp, "203.0.113.1");
  } finally { second.close(); }
  const edited = manager.save({ ...config, id: value.id, proxyId: "custom_berlin" });
  assert.equal(edited.timezone, null); assert.equal(edited.detectedAt, null);
});

test("open uses the selected node, detected region and homepage; closing preserves data", async t => {
  const { manager, root, launched } = await fixture(t);
  const value = manager.save(config);
  const profile = path.join(root, "temporary-windows", value.id);
  fs.mkdirSync(profile, { recursive: true }); fs.writeFileSync(path.join(profile, "Cookies"), "saved session");
  await manager.open(value.id);
  assert.equal(manager.list()[0].state, "open");
  assert.equal(launched[0].url, config.homepage);
  assert.equal(launched[0].request.purpose, "temporary-window");
  assert.equal(launched[0].request.launchOptions.temporaryWindow.timezone, "Asia/Tokyo");
  assert.equal(launched[0].request.launchOptions.manual, true);
  assert.equal(launched[0].request.launchOptions.temporaryWindow.proxyId, config.proxyId);
  assert.equal(launched[0].request.account.profileDir, path.join("temporary-windows", value.id));
  for (const action of ["open", "detect", "clearData", "remove"]) assert.throws(() => manager[action](value.id), { code: "RESOURCE_BUSY" });
  // While open, runtime config edits are rejected, while metadata-only edits succeed.
  assert.throws(() => manager.save({ ...config, id: value.id, proxyId: "custom_berlin" }), { code: "RESOURCE_BUSY" });
  assert.throws(() => manager.save({ ...config, id: value.id, homepage: "https://other.example/" }), { code: "RESOURCE_BUSY" });
  const liveEdited = manager.save({
    ...config,
    id: value.id,
    name: "日本窗口-运行中改名",
    note: "运行中改备注",
    linkedAccounts: [{ site: "Google", accounts: ["alice@gmail.com"] }],
  });
  assert.equal(liveEdited.name, "日本窗口-运行中改名");
  assert.equal(liveEdited.note, "运行中改备注");
  assert.deepEqual(liveEdited.linkedAccounts, [{ site: "Google", accounts: ["alice@gmail.com"] }]);
  assert.equal(liveEdited.state, "open");
  await manager.close(value.id); await tick();
  assert.equal(manager.list()[0].state, "closed");
  assert.equal(fs.readFileSync(path.join(profile, "Cookies"), "utf8"), "saved session");
  await manager.open(value.id);
  assert.equal(launched[1].request.account.profileDir, launched[0].request.account.profileDir);
  launched[1].context.emit("close"); await tick(); await tick();
  assert.equal(manager.list()[0].state, "closed");
});

test("clear data affects only the selected profile and preserves settings; remove moves to recycle bin until purged", async t => {
  const { manager, root, store } = await fixture(t);
  const first = manager.save(config); const second = manager.save({ ...config, name: "另一窗口" });
  const paths = [first, second].map(value => path.join(root, "temporary-windows", value.id));
  for (const dir of paths) { fs.mkdirSync(dir, { recursive: true }); fs.writeFileSync(path.join(dir, "Cookies"), "private"); }
  const unchanged = store.get(first.id);
  const cleaning = manager.clearData(first.id);
  assert.throws(() => manager.open(first.id), { code: "RESOURCE_BUSY" });
  await cleaning;
  assert.equal(fs.existsSync(paths[0]), false); assert.equal(fs.existsSync(paths[1]), true);
  assert.deepEqual(store.get(first.id), unchanged);
  await manager.remove(second.id);
  assert.equal(fs.existsSync(paths[1]), false); assert.equal(store.get(second.id), null);
  assert.equal(fs.readFileSync(path.join(root, "temporary-windows-trash", second.id, "Cookies"), "utf8"), "private");
  assert.equal(manager.listTrash().length, 1);
  assert.equal(manager.listTrash()[0].id, second.id);
  assert.ok(store.get(first.id));
  await manager.purgeTrash(second.id);
  assert.equal(fs.existsSync(path.join(root, "temporary-windows-trash", second.id)), false);
  assert.equal(manager.listTrash().length, 0);
});

test("failed and unavailable probes never launch Chrome and can be retried", async t => {
  let succeed = false;
  const { manager, launched, repository } = await fixture(t, { probe: async () => succeed ? { timezone: "Europe/Berlin", locale: "de-DE" } : null });
  const value = manager.save(config);
  await assert.rejects(manager.open(value.id), { code: "PROXY_UNAVAILABLE" });
  assert.equal(launched.length, 0); assert.equal(manager.list()[0].state, "closed");
  succeed = true; await manager.open(value.id); await manager.close(value.id); await tick();
  assert.equal(manager.list()[0].timezone, "Europe/Berlin");
  succeed = false; await assert.rejects(manager.detect(value.id), { code: "PROXY_UNAVAILABLE" });
  assert.equal(manager.list()[0].timezone, null);
  repository.setProxyNodeEnabled(config.proxyId, false);
  await assert.rejects(manager.open(value.id), { code: "PROXY_UNAVAILABLE" });
  assert.equal(launched.length, 1);
});

test("a pending probe excludes duplicate launches and edits; shutdown cancels it without launching", async t => {
  let entered;
  const started = new Promise(resolve => { entered = resolve; });
  const { manager, launched } = await fixture(t, { probe: (_server, { signal }) => new Promise(resolve => {
    entered(); signal.addEventListener("abort", () => resolve(null), { once: true });
  }) });
  const value = manager.save(config);
  const pending = manager.open(value.id);
  const rejection = assert.rejects(pending, { code: "AGENT_DRAINING" });
  await started;
  assert.throws(() => manager.open(value.id), { code: "RESOURCE_BUSY" });
  assert.throws(() => manager.save({ ...config, id: value.id }), { code: "RESOURCE_BUSY" });
  await manager.shutdown(); await rejection;
  assert.equal(launched.length, 0); assert.equal(manager.pending.size, 0);
});

test("failed Chrome reclamation blocks destructive actions and close retries recheck ownership", async t => {
  const { manager, runs } = await fixture(t);
  const value = manager.save(config);
  await manager.open(value.id);
  const run = [...runs.values()][0];
  run.state = "close_failed";
  assert.equal(manager.list()[0].state, "close_failed");
  assert.throws(() => manager.clearData(value.id), { code: "RESOURCE_BUSY" });
  await manager.close(value.id);
  assert.equal(manager.list()[0].state, "closed");
  await manager.clearData(value.id);
});

test("browser state changes reach IPC in sequence before the derived temporary-window event", async t => {
  const events = new ApplicationEventBus();
  const { manager, runs } = await fixture(t, {
    onChanged: windows => events.publish("temporaryWindows.changed", windows),
  });
  const value = manager.save(config);
  await manager.open(value.id);
  // Production subscribes the manager before starting the IPC server.
  events.subscribe(event => {
    if (event.event === "browserRun.changed") manager.browserRunChanged(event.payload);
  });
  const received = [];
  events.subscribe(event => received.push(event));
  const run = [...runs.values()][0];
  runs.clear();
  events.publish("browserRun.changed", { ...run, state: "closed" });
  await tick();
  assert.deepEqual(received.map(event => event.event), ["browserRun.changed", "temporaryWindows.changed"]);
  assert.equal(received[1].seq, received[0].seq + 1);
  assert.equal(received[1].payload[0].state, "closed");
});

test("linked profile directories are refused and outside data stays intact", async t => {
  const { manager, root } = await fixture(t);
  const value = manager.save(config);
  const outside = path.join(root, "unrelated"); fs.mkdirSync(outside);
  const marker = path.join(outside, "keep"); fs.writeFileSync(marker, "keep");
  const profileRoot = path.join(root, "temporary-windows"); fs.mkdirSync(profileRoot);
  fs.symlinkSync(outside, path.join(profileRoot, value.id), process.platform === "win32" ? "junction" : "dir");
  await assert.rejects(manager.clearData(value.id), { code: "VALIDATION_FAILED" });
  await assert.rejects(manager.remove(value.id), { code: "VALIDATION_FAILED" });
  assert.equal(fs.readFileSync(marker, "utf8"), "keep");
});

test("proxy configuration includes independently selected nodes and protects missing references", async t => {
  const { repository, manager } = await fixture(t);
  const value = manager.save(config);
  const adapters = createSqliteRuntimeAdapters(repository);
  const restoreStore = configureStoreBackend(adapters.store);
  const restoreProxy = proxies.configureProxyStoreBackend(adapters.proxy);
  const restoreWindows = proxies.configureTemporaryProxyIds(() => manager.proxyIds());
  t.after(() => { restoreWindows(); restoreProxy(); restoreStore(); });
  repository.updateProxySettings({ network: { mode: "direct" } });
  assert.ok(proxies.buildConfig().listeners.some(listener => listener.proxy === `out-${config.proxyId}`));
  assert.ok(proxies.proxyForNode(config.proxyId).server.startsWith("http://127.0.0.1:"));
  await assert.rejects(proxies.removeCustom(config.proxyId), /临时窗口/);
  repository.replaceProxyNodes([nodes[1]]);
  assert.equal(manager.list()[0].proxyUnavailable, true);
  assert.equal(repository.getProxyState().nodes.find(node => node.id === config.proxyId).missing, true);
  assert.equal(manager.require(value.id).proxyId, config.proxyId);
});

test("temporary IPC validates commands, receipts, bootstrap, events and update blockers", async t => {
  const { manager, repository } = await fixture(t);
  const adapters = createSqliteRuntimeAdapters(repository);
  const services = new ApplicationServices({ receiptStore: adapters.receiptStore, runtime: { store: adapters.store,
    temporaryWindows: manager, proxies: { getNodes: () => nodes, status: () => ({ running: false }) } } });
  t.after(() => services.dispose());
  manager.onChanged = windows => assertOutgoingContract(services.events.publish("temporaryWindows.changed", windows));
  const request = { id: "request", method: "temporaryWindows.save", params: config, commandId: randomUUID() };
  assertRequestContract(request);
  const value = await services.execute(request);
  assert.deepEqual(await services.execute(request), value); assert.equal(manager.list().length, 1);
  assertMethodResultContract("temporaryWindows.list", await services.invoke("temporaryWindows.list"));
  assert.equal((await services.invoke("system.bootstrap")).temporaryWindows[0].name, config.name);
  assert.throws(() => assertRequestContract({ ...request, params: { ...config, groupId: "not-allowed" } }), { code: "VALIDATION_FAILED" });
  await manager.open(value.id);
  assert.equal((await services.invoke("system.prepareUpdate", {})).ready, false);
  assert.equal((await services.invoke("system.getActivity")).blockers.some(blocker => blocker.kind === "temporary-window"), true);
  await manager.close(value.id); await tick();
  const operation = await services.execute({ method: "temporaryWindows.clearData", params: { id: value.id }, commandId: randomUUID() });
  assertMethodResultContract("temporaryWindows.clearData", operation);
  assert.equal((await services.operations.waitForTerminal(operation.id)).state, "succeeded");
});

test("homepage validation rejects local files, script URLs and embedded credentials, and allows empty default", () => {
  for (const homepage of ["javascript:alert(1)", "file:///C:/private", "https://user:secret@example.com", "broken"]) {
    assert.throws(() => normalizeTemporaryWindow({ ...config, homepage }), { code: "VALIDATION_FAILED" });
  }
  assert.equal(normalizeTemporaryWindow({ name: " test ", proxyId: "x" }).homepage, "");
  assert.equal(normalizeTemporaryWindow({ name: " test ", proxyId: "x", homepage: "   " }).homepage, "");
  assert.equal(
    normalizeTemporaryWindow({ name: " test ", proxyId: "x" }, { homepage: "https://google.com/" }).homepage,
    "https://google.com/"
  );
  assert.equal(
    normalizeTemporaryWindow({ name: " test ", proxyId: "x", homepage: "" }, { homepage: "https://google.com/" }).homepage,
    ""
  );
  assert.throws(() => normalizeTemporaryWindow({ ...config, proxyId: "" }), { code: "VALIDATION_FAILED" });
});

test("exit lookup traverses the selected proxy and validates the returned IANA timezone", async t => {
  let invalid = false; let seen;
  const server = http.createServer((req, res) => {
    seen = req.url;
    res.end(JSON.stringify({ status: "success", query: "203.0.113.3", timezone: invalid ? "Not/AZone" : "Asia/Tokyo", countryCode: "JP" }));
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  t.after(() => { server.closeAllConnections(); server.close(); });
  const endpoint = `http://127.0.0.1:${server.address().port}`;
  assert.deepEqual(await lookupThroughProxy(endpoint), { ip: "203.0.113.3", timezone: "Asia/Tokyo", locale: "ja-JP" });
  assert.match(seen, /^http:\/\/ip-api.com\/json\//);
  invalid = true; assert.equal(await lookupThroughProxy(endpoint), null);
});

test("fixed timezone and locale skip exit probing, survive proxy switches and reset cleanly when switched back to auto", async t => {
  let probeCalls = 0;
  let probeResult = null;
  const { root, manager, launched } = await fixture(t, {
    probe: async () => {
      probeCalls += 1;
      return probeResult;
    },
  });

  const saved = manager.save({
    ...config,
    timezoneMode: "fixed",
    localeMode: "fixed",
    timezone: "asia/shanghai",
    locale: "en-us",
  });
  assertMethodResultContract("temporaryWindows.save", saved);
  assert.equal(saved.timezoneMode, "fixed");
  assert.equal(saved.localeMode, "fixed");
  assert.equal(saved.timezone, "Asia/Shanghai");
  assert.equal(saved.locale, "en-US");
  assert.equal(saved.exitIp, null);
  assert.equal(saved.detectedAt, null);
  await manager.detect(saved.id);
  assert.equal(probeCalls, 0);

  // Opening a fully fixed window succeeds even if probe fails, without invoking probe.
  await manager.open(saved.id);
  assert.equal(probeCalls, 0);
  assert.equal(launched[0].request.launchOptions.temporaryWindow.timezone, "Asia/Shanghai");
  assert.equal(launched[0].request.launchOptions.temporaryWindow.locale, "en-US");
  await manager.close(saved.id); await tick();

  // Changing proxy node preserves fixed timezone/locale.
  const moved = manager.save({
    ...config,
    id: saved.id,
    proxyId: "custom_berlin",
    timezoneMode: "fixed",
    localeMode: "fixed",
    timezone: "America/Los_Angeles",
    locale: "en-US",
  });
  assert.equal(moved.timezone, "America/Los_Angeles");
  assert.equal(moved.locale, "en-US");

  // Reopening database preserves fixed modes and values.
  const reopened = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  try {
    const persisted = new SqliteTemporaryWindowStore(reopened).get(saved.id);
    assert.equal(persisted.timezoneMode, "fixed");
    assert.equal(persisted.localeMode, "fixed");
    assert.equal(persisted.timezone, "America/Los_Angeles");
    assert.equal(persisted.locale, "en-US");
  } finally { reopened.close(); }

  // Switching back to auto clears fixed timezone/locale and resumes probing.
  const backToAuto = manager.save({
    ...config,
    id: saved.id,
    proxyId: "custom_berlin",
    timezoneMode: "auto",
    localeMode: "auto",
  });
  assert.equal(backToAuto.timezoneMode, "auto");
  assert.equal(backToAuto.localeMode, "auto");
  assert.equal(backToAuto.timezone, null);
  assert.equal(backToAuto.locale, null);
  probeResult = { timezone: "Europe/Berlin", locale: "de-DE", ip: "198.51.100.2" };
  await manager.open(saved.id);
  assert.equal(probeCalls, 1);
  assert.equal(launched[1].request.launchOptions.temporaryWindow.timezone, "Europe/Berlin");
  assert.equal(launched[1].request.launchOptions.temporaryWindow.locale, "de-DE");
  await manager.close(saved.id); await tick();
});

test("legacy and partial edits preserve each omitted fixed setting", async t => {
  const { manager } = await fixture(t);
  const { id } = manager.save({ ...config, timezoneMode: "fixed", timezone: "UTC", localeMode: "fixed", locale: "ja-JP" });
  const edit = { ...config, id, name: "Renamed", proxyId: "custom_berlin" };
  const renamed = manager.save(edit);
  assert.equal(renamed.timezoneMode, "fixed");
  assert.equal(renamed.timezone, "UTC");
  assert.equal(renamed.localeMode, "fixed");
  assert.equal(renamed.locale, "ja-JP");

  const changedLocale = manager.save({ ...edit, localeMode: "auto" });
  assert.equal(changedLocale.timezone, "UTC");
  assert.equal(changedLocale.locale, null);
  await manager.detect(id);
  assert.throws(() => manager.save({ ...edit, localeMode: "fixed" }), { code: "VALIDATION_FAILED" });
  assert.throws(() => manager.save({ ...edit, timezone: null }), { code: "VALIDATION_FAILED" });
  const changedTimezone = manager.save({ ...edit, timezoneMode: "auto" });
  assert.equal(changedTimezone.timezone, null);
  assert.equal(changedTimezone.locale, "ja-JP");
});

test("a fixed timezone needs only a country code for automatic language at launch", async t => {
  let countryCode = "JP";
  const server = http.createServer((_req, res) => {
    res.end(JSON.stringify({ status: "success", countryCode, query: "203.0.113.3" }));
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  const { manager, launched } = await fixture(t, { probe: lookupThroughProxy });
  manager.proxies.proxyForNode = () => ({ server: `http://127.0.0.1:${server.address().port}` });
  const { id } = manager.save({ ...config, timezoneMode: "fixed", timezone: "UTC" });
  await manager.open(id);
  const region = launched[0].request.launchOptions.temporaryWindow;
  assert.equal(region.timezone, "UTC");
  assert.equal(region.locale, "ja-JP");
  await manager.close(id);

  countryCode = null;
  await assert.rejects(manager.open(id), { code: "PROXY_UNAVAILABLE" });
  assert.equal(manager.require(id).timezone, "UTC");
  assert.equal(manager.require(id).locale, null);

  countryCode = "JP";
  manager.save({ ...config, id, timezoneMode: "auto", localeMode: "fixed", locale: "de-DE" });
  await assert.rejects(manager.open(id), { code: "PROXY_UNAVAILABLE" });
  assert.equal(manager.require(id).locale, "de-DE");
});

test("mixed auto/fixed modes probe only the auto side and never wipe the fixed value on probe failure", async t => {
  let probeResult = { timezone: "Asia/Tokyo", locale: "ja-JP", ip: "203.0.113.9" };
  const { manager, launched } = await fixture(t, { probe: async () => probeResult });

  const autoTzFixedLocale = manager.save({
    ...config,
    timezoneMode: "auto",
    localeMode: "fixed",
    locale: "en-US",
  });
  assert.equal(autoTzFixedLocale.timezone, null);
  assert.equal(autoTzFixedLocale.locale, "en-US");

  await manager.open(autoTzFixedLocale.id);
  assert.equal(launched[0].request.launchOptions.temporaryWindow.timezone, "Asia/Tokyo");
  assert.equal(launched[0].request.launchOptions.temporaryWindow.locale, "en-US");
  assert.equal(manager.list()[0].exitIp, "203.0.113.9");
  await manager.close(autoTzFixedLocale.id); await tick();

  // Failed probe clears only the auto timezone while keeping the fixed locale intact.
  probeResult = null;
  await assert.rejects(manager.detect(autoTzFixedLocale.id), { code: "PROXY_UNAVAILABLE" });
  assert.equal(manager.list()[0].timezone, null);
  assert.equal(manager.list()[0].locale, "en-US");
  assert.equal(manager.list()[0].exitIp, null);

  // Switch to fixed timezone + auto locale and probe successfully.
  const fixedTzAutoLocale = manager.save({
    ...config,
    id: autoTzFixedLocale.id,
    timezoneMode: "fixed",
    localeMode: "auto",
    timezone: "America/New_York",
  });
  assert.equal(fixedTzAutoLocale.timezone, "America/New_York");
  assert.equal(fixedTzAutoLocale.locale, null);
  probeResult = { timezone: "Asia/Tokyo", locale: "ja-JP", ip: "203.0.113.10" };
  const detected = await manager.detect(fixedTzAutoLocale.id);
  assert.equal(detected.timezone, "America/New_York");
  assert.equal(detected.locale, "ja-JP");
});

test("fixed timezone and locale validation rejects invalid inputs and IPC contracts validate mode fields", async t => {
  for (const invalid of [
    { ...config, timezoneMode: "fixed", timezone: "" },
    { ...config, timezoneMode: "fixed", timezone: "+08:00" },
    { ...config, timezoneMode: "fixed", timezone: "Nowhere/Invalid" },
    { ...config, localeMode: "fixed", locale: "" },
    { ...config, localeMode: "fixed", locale: "zh_CN" },
    { ...config, localeMode: "fixed", locale: "und" },
    { ...config, timezoneMode: "manual" },
  ]) {
    assert.throws(() => normalizeTemporaryWindow(invalid), { code: "VALIDATION_FAILED" });
  }

  const { manager, repository } = await fixture(t);
  const adapters = createSqliteRuntimeAdapters(repository);
  const services = new ApplicationServices({
    receiptStore: adapters.receiptStore,
    runtime: { store: adapters.store, temporaryWindows: manager, proxies: { getNodes: () => nodes, status: () => ({ running: false }) } },
  });
  t.after(() => services.dispose());
  manager.onChanged = windows => assertOutgoingContract(services.events.publish("temporaryWindows.changed", windows));
  const request = {
    id: "req-fixed",
    method: "temporaryWindows.save",
    params: { ...config, timezoneMode: "fixed", localeMode: "fixed", timezone: "America/New_York", locale: "en-US" },
    commandId: randomUUID(),
  };
  assertRequestContract(request);
  const saved = await services.execute(request);
  assertMethodResultContract("temporaryWindows.save", saved);
  assert.equal(saved.timezoneMode, "fixed");
  assert.equal(saved.localeMode, "fixed");
  assert.throws(
    () => assertRequestContract({ ...request, params: { ...config, timezoneMode: "bad-mode" } }),
    { code: "VALIDATION_FAILED" }
  );
});

test("linked accounts normalize, merge duplicate sites, deduplicate accounts, survive partial edits and respect clearLinkedAccounts", async t => {
  const { root, manager, repository } = await fixture(t);
  const saved = manager.save({
    ...config,
    linkedAccounts: [
      { site: "  Google ", accounts: ["Alice@gmail.com", "alice@gmail.com", "bob@gmail.com"] },
      { site: "google", accounts: ["BOB@gmail.com", "carol@gmail.com"] },
      { site: "GitHub", accounts: ["octocat"] },
    ],
  });
  assertMethodResultContract("temporaryWindows.save", saved);
  assert.deepEqual(saved.linkedAccounts, [
    { site: "Google", accounts: ["Alice@gmail.com", "bob@gmail.com", "carol@gmail.com"] },
    { site: "GitHub", accounts: ["octocat"] },
  ]);

  // Partial edit omitting linkedAccounts preserves existing linkedAccounts.
  const partial = manager.save({ ...config, id: saved.id, name: "部分更新" });
  assert.deepEqual(partial.linkedAccounts, saved.linkedAccounts);

  // Reopen DB confirms persistence.
  const reopened = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  try {
    assert.deepEqual(new SqliteTemporaryWindowStore(reopened).get(saved.id).linkedAccounts, saved.linkedAccounts);
  } finally {
    reopened.close();
  }

  // Validation rejects invalid linkedAccounts shapes.
  for (const invalidLinked of [
    "not-array",
    [{ site: "   ", accounts: ["a"] }],
    [{ site: "Google", accounts: [] }],
    [{ site: "Google", accounts: ["   "] }],
    [{ site: "x".repeat(65), accounts: ["a"] }],
    [{ site: "Google", accounts: ["a".repeat(129)] }],
  ]) {
    assert.throws(
      () => normalizeTemporaryWindow({ ...config, linkedAccounts: invalidLinked }),
      { code: "VALIDATION_FAILED" }
    );
  }

  // clearData preserves linkedAccounts by default, and clears them when clearLinkedAccounts=true.
  const profileDir = path.join(root, "temporary-windows", saved.id);
  fs.mkdirSync(profileDir, { recursive: true });
  fs.writeFileSync(path.join(profileDir, "Cookies"), "data");
  await manager.clearData(saved.id);
  assert.equal(fs.existsSync(profileDir), false);
  assert.deepEqual(manager.list()[0].linkedAccounts, saved.linkedAccounts);

  fs.mkdirSync(profileDir, { recursive: true });
  await manager.clearData(saved.id, { clearLinkedAccounts: true });
  assert.equal(fs.existsSync(profileDir), false);
  assert.deepEqual(manager.list()[0].linkedAccounts, []);

  // Live edit rejects runtime changes when open and rejects all edits when close_failed.
  const { manager: liveManager, runs } = await fixture(t);
  const w = liveManager.save({
    ...config,
    timezoneMode: "fixed",
    localeMode: "fixed",
    timezone: "Asia/Tokyo",
    locale: "ja-JP",
  });
  await liveManager.open(w.id);
  assert.throws(
    () => liveManager.save({ ...config, id: w.id, timezoneMode: "fixed", localeMode: "fixed", timezone: "UTC", locale: "ja-JP" }),
    { code: "RESOURCE_BUSY" }
  );
  const run = [...runs.values()][0];
  run.state = "close_failed";
  assert.throws(
    () => liveManager.save({ ...config, id: w.id, name: "失败状态不能改", timezoneMode: "fixed", localeMode: "fixed", timezone: "Asia/Tokyo", locale: "ja-JP" }),
    { code: "RESOURCE_BUSY" }
  );
  await liveManager.close(w.id);
});

test("empty homepage opens chrome://newtab/ and navigation failures never close or fail the temporary window", async t => {
  let failNextGoto = false;
  let releasedCount = 0;
  const { manager, launched, runs, registry } = await fixture(t, {
    acquireChrome: async request => {
      const context = new EventEmitter();
      const run = { browserRunId: randomUUID(), accountId: request.accountId, state: "running" };
      runs.set(run.browserRunId, run);
      const value = {
        request,
        context,
        page: {
          goto: async url => {
            value.url = url;
            if (failNextGoto) throw new Error("页面导航失败：net::ERR_CONNECTION_TIMED_OUT");
          },
          bringToFront: async () => { value.focused = true; },
        },
        release: async () => {
          releasedCount += 1;
          context.emit("close");
          return registry.close(run.browserRunId);
        },
      };
      launched.push(value);
      return value;
    },
  });

  const blank = manager.save({ name: "新标签页窗口", proxyId: "custom_tokyo" });
  assert.equal(blank.homepage, "");
  await manager.open(blank.id);
  assert.equal(launched[0].url, "chrome://newtab/");
  assert.equal(launched[0].focused, true);
  assert.equal(manager.list()[0].state, "open");
  await manager.close(blank.id); await tick();
  assert.equal(releasedCount, 1);

  const unreachable = manager.save({ name: "不可达网址窗口", proxyId: "custom_tokyo", homepage: "https://unreachable.invalid/" });
  failNextGoto = true;
  const result = await manager.open(unreachable.id);
  assert.deepEqual(result, { ok: true });
  assert.equal(launched[1].url, "https://unreachable.invalid/");
  assert.equal(manager.list().find(item => item.id === unreachable.id).state, "open");
  assert.equal(releasedCount, 1, "navigation failure must not close the opened Chrome window");
  await manager.close(unreachable.id); await tick();
});

test("recycle bin preserves data across restarts, does not block proxy deletion, supports proxy reassignment on restore, and empties safely", async t => {
  const pushedWindows = [];
  const { root, manager, repository } = await fixture(t, {
    onChanged: (windows) => pushedWindows.push(windows),
  });
  const w1 = manager.save({
    ...config,
    name: "重要窗口一",
    homepage: "",
    timezoneMode: "fixed",
    localeMode: "auto",
    timezone: "Asia/Tokyo",
    linkedAccounts: [{ site: "Google", accounts: ["keep@gmail.com"] }],
  });
  const w2 = manager.save({ ...config, name: "重要窗口二", proxyId: "custom_berlin" });
  const dir1 = path.join(root, "temporary-windows", w1.id);
  const dir2 = path.join(root, "temporary-windows", w2.id);
  fs.mkdirSync(dir1, { recursive: true });
  fs.writeFileSync(path.join(dir1, "Cookies"), "important-cookie-1");
  fs.mkdirSync(dir2, { recursive: true });
  fs.writeFileSync(path.join(dir2, "Cookies"), "important-cookie-2");

  // Moving to recycle bin releases proxy references so the proxy node can be deleted cleanly.
  await manager.remove(w1.id);
  assert.deepEqual(manager.proxyIds(), ["custom_berlin"]);
  repository.replaceProxyNodes([nodes[1]]); // deletes custom_tokyo completely since nothing active references it
  assert.equal(repository.getProxyState().nodes.some(node => node.id === "custom_tokyo"), false);

  // Trash survives reopening DB.
  const reopened = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  try {
    const persistedTrash = new SqliteTemporaryWindowStore(reopened).listTrash();
    assert.equal(persistedTrash.length, 1);
    assert.equal(persistedTrash[0].id, w1.id);
    assert.equal(persistedTrash[0].proxyNameSnapshot, "tokyo");
  } finally {
    reopened.close();
  }

  const [trashed] = manager.listTrash();
  assert.equal(trashed.proxyExists, false);
  assert.equal(trashed.proxyName, "tokyo");
  assert.deepEqual(trashed.linkedAccounts, [{ site: "Google", accounts: ["keep@gmail.com"] }]);

  // Restoring without choosing a replacement proxy fails when original proxy was deleted.
  await assert.rejects(manager.restore(w1.id), { code: "PROXY_UNAVAILABLE" });

  // Restoring with a replacement proxy succeeds, returns closed state (never stuck busy), and pushes closed snapshot.
  const restored = await manager.restore(w1.id, { proxyId: "custom_berlin" });
  assert.equal(restored.id, w1.id);
  assert.equal(restored.state, "closed");
  const lastBroadcast = pushedWindows.at(-1);
  assert.equal(lastBroadcast.find(item => item.id === w1.id)?.state, "closed");
  assert.equal(restored.proxyId, "custom_berlin");
  assert.equal(restored.timezone, "Asia/Tokyo");
  assert.equal(restored.locale, null);
  assert.deepEqual(restored.linkedAccounts, [{ site: "Google", accounts: ["keep@gmail.com"] }]);
  assert.equal(fs.readFileSync(path.join(dir1, "Cookies"), "utf8"), "important-cookie-1");
  assert.equal(manager.listTrash().length, 0);

  // A proxy retained as missing:true (because another active window references it) also requires proxy reassignment on restore.
  await manager.remove(w2.id);
  repository.replaceProxyNodes([nodes[0]]); // custom_berlin becomes missing:true because w1 still references it
  assert.equal(repository.getProxyState().nodes.find(node => node.id === "custom_berlin")?.missing, true);
  assert.equal(manager.listTrash().find(item => item.id === w2.id)?.proxyExists, false);
  await assert.rejects(manager.restore(w2.id), { code: "PROXY_UNAVAILABLE" });
  const restoredW2 = await manager.restore(w2.id, { proxyId: "custom_tokyo" });
  assert.equal(restoredW2.state, "closed");
  assert.equal(restoredW2.proxyId, "custom_tokyo");

  // Empty trash permanently purges all trashed items and their profile folders.
  await manager.remove(w1.id);
  await manager.remove(w2.id);
  assert.equal(manager.listTrash().length, 2);
  const emptied = await manager.emptyTrash();
  assert.deepEqual(emptied, { ok: true, purgedCount: 2 });
  assert.equal(manager.listTrash().length, 0);
  assert.equal(fs.existsSync(path.join(root, "temporary-windows-trash", w1.id)), false);
  assert.equal(fs.existsSync(path.join(root, "temporary-windows-trash", w2.id)), false);
});

test("homepage presets validate, deduplicate against builtins, persist across DB reopens, and pass IPC v1.18 contracts", async t => {
  const { root, manager, repository } = await fixture(t);
  const adapters = createSqliteRuntimeAdapters(repository);
  const services = new ApplicationServices({
    receiptStore: adapters.receiptStore,
    runtime: { store: adapters.store, temporaryWindows: manager, proxies: { getNodes: () => nodes, status: () => ({ running: false }) } },
  });
  t.after(() => services.dispose());
  manager.onTrashChanged = items => assertOutgoingContract(services.events.publish("temporaryWindowsTrash.changed", items));
  manager.onHomepagePresetsChanged = presets => assertOutgoingContract(services.events.publish("temporaryWindowsHomepagePresets.changed", presets));

  // Builtin duplicates and invalid URLs rejected.
  assert.throws(() => manager.addHomepagePreset({ url: "https://chatgpt.com" }), { code: "VALIDATION_FAILED" });
  assert.throws(() => manager.addHomepagePreset({ url: "https://www.google.com/" }), { code: "VALIDATION_FAILED" });
  assert.throws(() => manager.addHomepagePreset({ url: "https://claude.ai" }), { code: "VALIDATION_FAILED" });
  assert.throws(() => manager.addHomepagePreset({ url: "javascript:alert(1)" }), { code: "VALIDATION_FAILED" });

  // Add via IPC with auto-derived label and explicit label.
  const addReq = { id: "add-1", method: "temporaryWindows.addHomepagePreset", params: { url: "https://github.com" }, commandId: randomUUID() };
  assertRequestContract(addReq);
  const afterFirst = await services.execute(addReq);
  assertMethodResultContract("temporaryWindows.addHomepagePreset", afterFirst);
  assert.equal(afterFirst.length, 1);
  assert.equal(afterFirst[0].label, "github.com");
  assert.equal(afterFirst[0].url, "https://github.com/");

  const afterSecond = await services.execute({
    id: "add-2",
    method: "temporaryWindows.addHomepagePreset",
    params: { label: "Gemini", url: "https://gemini.google.com/" },
    commandId: randomUUID(),
  });
  assert.equal(afterSecond.length, 2);
  assert.equal(afterSecond[1].label, "Gemini");

  // Duplicate custom URL rejected.
  assert.throws(() => manager.addHomepagePreset({ label: "GH2", url: "https://GITHUB.COM/" }), { code: "VALIDATION_FAILED" });

  // Persists across DB reopen.
  const reopened = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  try {
    assert.equal(new SqliteTemporaryWindowStore(reopened).listHomepagePresets().length, 2);
  } finally {
    reopened.close();
  }

  // Bootstrap includes trash & presets; remove works cleanly.
  const boot = await services.invoke("system.bootstrap");
  assert.equal(boot.temporaryWindowHomepagePresets.length, 2);
  assert.deepEqual(boot.temporaryWindowsTrash, []);

  const afterRemove = await services.execute({
    id: "rm-1",
    method: "temporaryWindows.removeHomepagePreset",
    params: { id: afterFirst[0].id },
    commandId: randomUUID(),
  });
  assertMethodResultContract("temporaryWindows.removeHomepagePreset", afterRemove);
  assert.equal(afterRemove.length, 1);
  assert.equal(afterRemove[0].label, "Gemini");
});

test("failed purgeTrash or emptyTrash marks the trash entry as purging, blocks restore, and still allows retry purge", async t => {
  const { root, manager } = await fixture(t);
  const w1 = manager.save({ ...config, name: "清理失败窗口一" });
  const w2 = manager.save({ ...config, name: "清理失败窗口二" });
  for (const w of [w1, w2]) {
    const dir = path.join(root, "temporary-windows", w.id);
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, "Cookies"), "cookie");
    fs.writeFileSync(path.join(dir, "Preferences"), "{}");
    await manager.remove(w.id);
  }

  let failRm = true;
  const realRm = fsp.rm.bind(fsp);
  t.mock.method(fsp, "rm", async (target, options) => {
    if (failRm) {
      fs.rmSync(path.join(target, "Cookies"), { force: true });
      const err = new Error("EBUSY: resource busy or locked");
      err.code = "EBUSY";
      throw err;
    }
    return realRm(target, options);
  });

  // 1. Single purgeTrash fails midway -> restore must be rejected, retry purgeTrash succeeds after unlock.
  await assert.rejects(manager.purgeTrash(w1.id), { code: "EBUSY" });
  await assert.rejects(manager.restore(w1.id), { code: "VALIDATION_FAILED" });
  failRm = false;
  await manager.purgeTrash(w1.id);
  assert.equal(manager.listTrash().some(item => item.id === w1.id), false);

  // 2. emptyTrash fails midway -> restore must be rejected, retry emptyTrash succeeds after unlock.
  failRm = true;
  await assert.rejects(manager.emptyTrash(), { code: "EBUSY" });
  await assert.rejects(manager.restore(w2.id), { code: "VALIDATION_FAILED" });
  failRm = false;
  const emptied = await manager.emptyTrash();
  assert.deepEqual(emptied, { ok: true, purgedCount: 1 });
  assert.equal(manager.listTrash().length, 0);
});

test("temporary windows support immutable browserEngine (chrome/edge), use edge:// URLs, and preserve engine across trash/restore", async t => {
  const { root, manager, launched } = await fixture(t);

  // Default browserEngine is chrome for backwards compatibility.
  const chromeWindow = manager.save({ ...config, name: "默认 Chrome 窗口", homepage: "" });
  assert.equal(chromeWindow.browserEngine, "chrome");
  assertMethodResultContract("temporaryWindows.save", chromeWindow);

  // Rejects unsupported browserEngine values.
  assert.throws(
    () => manager.save({ ...config, name: "非法内核", browserEngine: "firefox" }),
    { code: "VALIDATION_FAILED" }
  );

  // Create an Edge temporary window with empty homepage.
  const edgeWindow = manager.save({ ...config, name: "GitHub Edge 窗口", homepage: "", browserEngine: "edge" });
  assert.equal(edgeWindow.browserEngine, "edge");
  assertMethodResultContract("temporaryWindows.save", edgeWindow);
  assertRequestContract({
    id: "save-edge",
    method: "temporaryWindows.save",
    params: { ...config, name: "GitHub Edge 窗口", homepage: "", browserEngine: "edge" },
  });

  // Survives database reopen.
  const reopened = await openKeeperRepository({ filePath: path.join(root, "keeper.db") });
  try {
    const stored = new SqliteTemporaryWindowStore(reopened).get(edgeWindow.id);
    assert.equal(stored.browserEngine, "edge");
  } finally {
    reopened.close();
  }

  // Editing metadata or proxy without changing browserEngine keeps it locked to edge.
  const renamed = manager.save({ ...config, id: edgeWindow.id, name: "GitHub Edge 改名", homepage: "" });
  assert.equal(renamed.browserEngine, "edge");
  const sameEngine = manager.save({ ...config, id: edgeWindow.id, name: "GitHub Edge 同内核", homepage: "", browserEngine: "edge" });
  assert.equal(sameEngine.browserEngine, "edge");

  // Mutating browserEngine on an existing window (edge -> chrome or chrome -> edge) is strictly rejected.
  assert.throws(
    () => manager.save({ ...config, id: edgeWindow.id, browserEngine: "chrome" }),
    { code: "VALIDATION_FAILED" }
  );
  assert.throws(
    () => manager.save({ ...config, id: chromeWindow.id, browserEngine: "edge" }),
    { code: "VALIDATION_FAILED" }
  );

  // Opening Edge window forwards browserEngine="edge" and navigates to edge://newtab/ when homepage is blank.
  await manager.open(edgeWindow.id);
  assert.equal(launched[0].request.launchOptions.temporaryWindow.browserEngine, "edge");
  assert.equal(launched[0].url, "edge://newtab/");

  // Live editing while open still forbids changing browserEngine and preserves edge.
  assert.throws(
    () => manager.save({ ...config, id: edgeWindow.id, name: "运行中改内核", homepage: "", browserEngine: "chrome" }),
    { code: "VALIDATION_FAILED" }
  );
  await manager.close(edgeWindow.id);
  await tick();

  // Moving to trash and restoring preserves browserEngine="edge".
  await manager.remove(edgeWindow.id);
  const trash = manager.listTrash();
  assert.equal(trash.length, 1);
  assert.equal(trash[0].browserEngine, "edge");
  assertMethodResultContract("temporaryWindows.listTrash", trash);

  const restored = await manager.restore(edgeWindow.id);
  assert.equal(restored.browserEngine, "edge");
  assertMethodResultContract("temporaryWindows.list", [restored]);

  // Missing Edge normalizes to existing IPC error code INTERNAL with Edge-specific install guidance.
  const envelope = errorEnvelope(new EdgeNotFoundError(new Error("msedge.exe missing")));
  assert.deepEqual(envelope, {
    code: "INTERNAL",
    message: "未找到本机 Microsoft Edge，请安装 Edge 后重试",
    retryable: false,
  });
  assertOutgoingContract({ id: "open-edge-missing", error: envelope });
});
