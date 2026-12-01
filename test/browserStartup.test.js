import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { waitForDevToolsEndpoint, configureChromeLauncher, getChromeLauncher, launchForAccount } from "../src/browser.js";
import { ChromeProcessLauncher } from "../src/chromeProcessLauncher.js";
import { configureStoreBackend } from "../src/store.js";
import { configureProxyStoreBackend, stopAll } from "../src/proxyManager.js";
import { configureHostNetworkDetector } from "../src/network/hostNetwork.js";
import { fromRoot } from "../src/paths.js";

test("account launch preserves inherited defaults and only forwards an explicit fixed environment", async t => {
  const fixtureRoot = path.join(fromRoot(), "tmp");
  fs.mkdirSync(fixtureRoot, { recursive: true });
  const profile = fs.mkdtempSync(path.join(fixtureRoot, "keeper-launch-environment-"));
  const account = { id: "launch-environment-test", profileDir: path.relative(fromRoot(), profile), groupId: null };
  let environment = { mode: "inherit", version: 0 };
  const restoreStore = configureStoreBackend({ getAccount: () => account,
    getAccountEnvironment: () => environment, effectiveProxyId: () => null });
  const previous = getChromeLauncher(); const captured = [];
  const stop = new Error("stop before creating a real browser");
  configureChromeLauncher({ launch: async options => { captured.push(options); throw stop; } });
  t.after(() => {
    configureChromeLauncher(previous); restoreStore();
    assert.equal(path.dirname(profile), fixtureRoot); fs.rmSync(profile, { recursive: true, force: true });
  });
  await assert.rejects(launchForAccount(account, { headless: false, runToken: "inherit" }), error => error === stop);
  assert.equal(captured[0].launchArgs.locale, "zh-CN");
  assert.equal(Object.hasOwn(captured[0].launchArgs, "timezoneId"), false);
  assert.equal(captured[0].environmentMode, "inherit");
  environment = { mode: "fixed", version: 1, locale: "de-DE", timezone: "Europe/Berlin" };
  await assert.rejects(launchForAccount(account, { headless: false, manual: true, runToken: "fixed" }), error => error === stop);
  assert.equal(captured[1].launchArgs.locale, "de-DE");
  assert.equal(captured[1].launchArgs.timezoneId, "Europe/Berlin");
  assert.equal(captured[1].environmentMode, "fixed");
  assert.equal(captured[1].manual, true);
});

test("iCloud direct mode ignores configured proxy; inherit uses it with an independent Chinese Profile", async t => {
  const fixtureRoot = path.join(fromRoot(), "tmp");
  fs.mkdirSync(fixtureRoot, { recursive: true });
  const profile = fs.mkdtempSync(path.join(fixtureRoot, "keeper-icloud-network-"));
  const account = { id: "icloud_primary", profileDir: path.relative(fromRoot(), profile) };
  const restoreHost = configureHostNetworkDetector(() => ({
    platform: process.platform,
    source: "os-network-interfaces",
    detectedAt: new Date().toISOString(),
    interfaces: [],
    virtualAdapters: [],
    recommendedInterface: null,
    tunConflict: { detected: false, adapterName: null, description: null, fakeIpDetected: false, detail: null },
  }));
  const restoreStore = configureStoreBackend({ getAccount: () => { throw new Error("must not resolve a ChatGPT account"); } });
  const restoreProxy = configureProxyStoreBackend({ readProxyStore: () => ({ nodes: [], network: { mode: "system", systemProxyUrl: "http://127.0.0.1:31999" } }) });
  const previous = getChromeLauncher(); const captured = [];
  const stop = new Error("stop before creating a real browser");
  configureChromeLauncher({ launch: async options => { captured.push(options); throw stop; } });
  t.after(() => {
    stopAll();
    configureChromeLauncher(previous); restoreProxy(); restoreStore(); restoreHost();
    assert.equal(path.dirname(profile), fixtureRoot); fs.rmSync(profile, { recursive: true, force: true });
  });
  for (const mode of ["direct", "inherit"]) {
    await assert.rejects(launchForAccount(account, { headless: false, runToken: mode, icloud: { networkMode: mode } }), error => error === stop);
  }
  assert.equal(captured[0].launchArgs.proxy, undefined);
  assert.ok(captured[0].launchArgs.args.includes("--no-proxy-server"));
  assert.equal(captured[1].launchArgs.proxy.server, "http://127.0.0.1:31999");
  assert.equal(captured[1].launchArgs.args.includes("--no-proxy-server"), false);
  assert.equal(captured[0].launchArgs.locale, "zh-CN");
  assert.equal(captured[0].manual, false);
  assert.equal(captured[0].userDataDir, profile);
});

test("iCloud system mode ignores stale project systemProxyUrl and bound UDP conflict fails closed with specific message", async t => {
  const fixtureRoot = path.join(fromRoot(), "tmp");
  fs.mkdirSync(fixtureRoot, { recursive: true });
  const profile = fs.mkdtempSync(path.join(fixtureRoot, "keeper-icloud-system-"));
  const icloudAccount = { id: "icloud_primary", profileDir: path.relative(fromRoot(), profile) };
  const hy2Account = { id: "hy2-acc", profileDir: path.relative(fromRoot(), profile), groupId: "g_hy2" };
  const hy2Node = {
    id: "px_hy2",
    name: "JP HY2",
    enabled: true,
    missing: false,
    directOutbound: false,
    raw: { name: "JP HY2", type: "hysteria2", server: "jp.example.test", port: 443, password: "pw" },
  };
  const restoreStore = configureStoreBackend({
    getAccount: (id) => (id === hy2Account.id ? hy2Account : null),
    getAccountEnvironment: () => ({ mode: "fixed", locale: "en-US", version: 1 }),
    getGroup: () => ({ id: "g_hy2", proxyId: hy2Node.id }),
    getGroups: () => [{ id: "g_hy2", proxyId: hy2Node.id }],
    effectiveProxyId: (acc) => (acc.id === hy2Account.id ? hy2Node.id : null),
  });
  let currentNetwork = { mode: "direct", systemProxyUrl: "http://127.0.0.1:31999" };
  const restoreProxy = configureProxyStoreBackend({
    readProxyStore: () => ({ nodes: [hy2Node], network: currentNetwork }),
  });
  const previous = getChromeLauncher();
  const captured = [];
  const stop = new Error("stop before creating a real browser");
  configureChromeLauncher({ launch: async options => { captured.push(options); throw stop; } });
  t.after(() => {
    stopAll();
    configureChromeLauncher(previous); restoreProxy(); restoreStore();
    assert.equal(path.dirname(profile), fixtureRoot); fs.rmSync(profile, { recursive: true, force: true });
  });

  await assert.rejects(
    launchForAccount(icloudAccount, { headless: false, runToken: "icloud-sys", icloud: { networkMode: "system" } }),
    error => error === stop
  );
  assert.notEqual(captured[0].launchArgs.proxy?.server, "http://127.0.0.1:31999");

  currentNetwork = { mode: "system", systemProxyUrl: "http://127.0.0.1:7890" };
  await assert.rejects(
    launchForAccount(hy2Account, { headless: false, runToken: "hy2-conflict" }),
    error => error.code === "PROXY_UNAVAILABLE" && /hysteria2/.test(error.message) && /直连出站/.test(error.message)
  );
});

// Exercise the real polling loop and filesystem. Only elapsed time is accelerated;
// a late Chrome endpoint should not require a 12-second test on every run.
function endpointFixture(t, onAdvance = () => {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "keeper-endpoint-"));
  const file = path.join(dir, "DevToolsActivePort");
  const started = Date.now();
  let now = started;
  const realSetTimeout = globalThis.setTimeout;
  t.mock.method(Date, "now", () => now);
  t.mock.method(globalThis, "setTimeout", (callback, ms, ...args) =>
    realSetTimeout(() => {
      now += ms;
      onAdvance(now - started, { file, now });
      callback(...args);
    }, 0)
  );
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const publish = (content, mtime = now) => {
    fs.writeFileSync(file, content);
    fs.utimesSync(file, mtime / 1000, mtime / 1000);
  };
  return { dir, file, started, publish, elapsed: () => now - started };
}

test("headless readiness accepts a fresh endpoint published after the old 10s limit", async (t) => {
  let fixture;
  let published = false;
  fixture = endpointFixture(t, (elapsed) => {
    if (!published && elapsed >= 12_000) {
      published = true;
      fixture.publish("32123\n/devtools/browser/new-browser\n");
    }
  });
  fixture.publish("32122\n/devtools/browser/previous-browser\n", fixture.started - 60_000);
  assert.equal(
    await waitForDevToolsEndpoint(fixture.dir, fixture.started),
    "ws://127.0.0.1:32123/devtools/browser/new-browser"
  );
  assert.ok(fixture.elapsed() >= 12_000);
  assert.ok(fixture.elapsed() < 30_000);
});

test("headless readiness never accepts an old file and reports why its budget expired", async (t) => {
  const fixture = endpointFixture(t);
  const content = "32122\n/devtools/browser/previous-browser\n";
  fixture.publish(content, fixture.started - 60_000);
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, { timeoutMs: 200 }),
    (error) => {
      assert.equal(error.code, "CHROME_DEVTOOLS_TIMEOUT");
      assert.match(error.message, /DevToolsActivePort.*旧/);
      assert.match(error.message, /200ms/);
      assert.equal(error.message.includes(fixture.dir), false);
      return true;
    }
  );
  assert.equal(fixture.elapsed(), 200);
  assert.equal(fs.readFileSync(fixture.file, "utf8"), content, "must not clear profile state");
});

test("headless readiness distinguishes an absent endpoint file without exposing profile paths", async (t) => {
  const fixture = endpointFixture(t);
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, { timeoutMs: 100 }),
    (error) => {
      assert.equal(error.code, "CHROME_DEVTOOLS_TIMEOUT");
      assert.match(error.message, /DevToolsActivePort.*尚未/);
      assert.equal(error.message.includes(fixture.dir), false);
      return true;
    }
  );
  assert.equal(fixture.elapsed(), 100);
});

test("headless readiness reports early exit only after the owned job is empty", async (t) => {
  const fixture = endpointFixture(t);
  fixture.publish("32122\n/devtools/browser/previous-browser\n", fixture.started - 60_000);
  const readProcessState = async () => ({
    ok: true,
    count: fixture.elapsed() >= 2_000 ? 0 : 1,
    rootAlive: false,
    rootExitCode: 21,
  });
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, { timeoutMs: 3_000, readProcessState }),
    (error) => {
      assert.equal(error.code, "CHROME_EXITED_BEFORE_DEVTOOLS");
      assert.match(error.message, /DevToolsActivePort.*旧.*退出码 21.*Job 进程数 0/);
      assert.ok(error.elapsedMs >= 2_000 && error.elapsedMs < 3_000);
      return true;
    }
  );
});

test("headless readiness timeout includes the live process snapshot", async (t) => {
  const fixture = endpointFixture(t);
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, {
      timeoutMs: 1_200,
      readProcessState: async () => ({ ok: true, count: 2, rootAlive: true }),
    }),
    (error) => error.code === "CHROME_DEVTOOLS_TIMEOUT"
      && /根进程存活，Job 进程数 2/.test(error.message)
  );
});

test("headless readiness does not wait for an in-flight process diagnostic", async (t) => {
  let fixture;
  fixture = endpointFixture(t, (elapsed) => {
    if (elapsed === 1_100) fixture.publish("32123\n/devtools/browser/ready\n");
  });
  const diagnostic = Promise.withResolvers();
  t.after(() => diagnostic.resolve(null));
  const readProcessState = t.mock.fn(() => diagnostic.promise);
  assert.equal(await waitForDevToolsEndpoint(fixture.dir, fixture.started, {
    timeoutMs: 1_500, readProcessState,
  }), "ws://127.0.0.1:32123/devtools/browser/ready");
  assert.equal(readProcessState.mock.callCount(), 1);
});

test("headless readiness tolerates a partially-written file until it becomes valid", async (t) => {
  let fixture;
  fixture = endpointFixture(t, (elapsed) => {
    if (elapsed >= 150) fixture.publish("32123\n/devtools/browser/ready\n");
  });
  fixture.publish("32123\n");
  assert.equal(
    await waitForDevToolsEndpoint(fixture.dir, fixture.started, { timeoutMs: 500 }),
    "ws://127.0.0.1:32123/devtools/browser/ready"
  );
});

test("headless readiness preserves cancellation instead of waiting for a startup timeout", async (t) => {
  const controller = new AbortController();
  const reason = new Error("account task cancelled");
  const fixture = endpointFixture(t, (elapsed) => {
    if (elapsed >= 100) controller.abort(reason);
  });
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, {
      timeoutMs: 500,
      signal: controller.signal,
    }),
    (error) => error.code === "CANCELLED" && error.message === reason.message
  );
  assert.equal(fixture.elapsed(), 100);
});

test("headless readiness rejects an already-cancelled launch even when a fresh file exists", async (t) => {
  const fixture = endpointFixture(t);
  fixture.publish("32123\n/devtools/browser/ready\n");
  const signal = AbortSignal.abort(new Error("already cancelled"));
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, { signal }),
    (error) => error.code === "CANCELLED" && error.message === signal.reason.message
  );
});

function launcherFixture(overrides = {}) {
  const events = [];
  const connections = [];
  const page = { url: () => "about:blank" };
  const context = { pages: () => [page] };
  const broker = {
    running: true,
    generationId: "generation",
    launch: async () => {
      events.push("launch");
      return { rootPid: 123, rootStartTime: 456 };
    },
    terminate: async () => events.push("terminate"),
    dispose_: async () => events.push("dispose"),
    forget: async () => events.push("forget"),
  };
  const launcher = new ChromeProcessLauncher({
    broker,
    findChromeExecutable: () => "chrome.exe",
    installIdentityBarrier: async () => {
      events.push("barrier");
      return { close: () => events.push("barrier-close") };
    },
    connectOverCDP: async (...args) => {
      events.push("connect");
      connections.push(args);
      return { contexts: () => [context], close: async () => events.push("browser-close") };
    },
    ...overrides,
  });
  const launch = (options = {}) => launcher.launch({
    userDataDir: "C:/temporary-profile",
    launchArgs: { args: [] },
    headless: true,
    accountId: "test-account",
    headlessIdentity: { userAgent: "Chrome/test" },
    runToken: "test-token",
    ...options,
  });
  return { events, connections, launch };
}

test("launcher waits for the new endpoint when the previous file is inside the timestamp tolerance", async (t) => {
  const fixture = endpointFixture(t, (elapsed) => {
    if (elapsed === 100) {
      fixture.publish("32123\n/devtools/browser/new-browser\n", fixture.started - 500);
    }
  });
  fixture.publish("32122\n/devtools/browser/previous-browser\n", fixture.started - 500);
  const { launch } = launcherFixture();
  const result = await launch({ userDataDir: fixture.dir });
  assert.equal(result.endpoint, "http://127.0.0.1:32123");
});

test("launcher uses a ready listener when the port file stays stale and rechecks ownership before attach", async (t) => {
  const fixture = endpointFixture(t);
  fixture.publish("32122\n/devtools/browser/previous-browser\n", fixture.started - 60_000);
  const ownedPorts = [[32122], [], [32123], [32123]];
  const probes = [];
  t.mock.method(globalThis, "fetch", async url => {
    probes.push(url);
    const port = new URL(url).port;
    return new Response(JSON.stringify({ webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/browser/browser-${port}` }));
  });
  const { launch, connections } = launcherFixture({
    broker: {
      running: true,
      launch: async () => ({ rootPid: 123, rootStartTime: 456 }),
      enumerate: async (_token, { includeDebugPorts }) => ({
        ok: true, count: 8, rootAlive: true, debugPorts: includeDebugPorts ? ownedPorts.shift() : null,
      }),
    },
  });
  const result = await launch({ userDataDir: fixture.dir });
  assert.deepEqual(probes, ["http://127.0.0.1:32122/json/version", "http://127.0.0.1:32123/json/version"]);
  assert.equal(result.endpoint, "http://127.0.0.1:32123");
  assert.deepEqual(connections, [["ws://127.0.0.1:32123/devtools/browser/browser-32123", { noDefaults: false }]]);
});

test("launcher cancellation before launch does not create a broker-owned process", async () => {
  const { events, launch } = launcherFixture({
    waitForDevToolsEndpoint: async () => "ws://127.0.0.1:32123/devtools/browser/ready",
  });
  const signal = AbortSignal.abort(new Error("cancelled before launch"));
  await assert.rejects(launch({ signal }), (error) => {
    assert.equal(error.code, "CANCELLED");
    assert.equal(error.message, signal.reason.message);
    assert.equal(error.ownershipCertain, true, "composition must withdraw the uncreated broker token");
    assert.notEqual(error, signal.reason, "do not contaminate a shared cancellation reason with ownership proof");
    return true;
  });
  assert.equal(signal.reason.ownershipCertain, undefined);
  assert.deepEqual(events, []);
});

test("cancelling while waiting for the broker launch permit leaves no owned process", async () => {
  const controller = new AbortController();
  const enteredPermit = Promise.withResolvers();
  const permit = Promise.withResolvers();
  const { events, launch } = launcherFixture({
    awaitLaunchPermit: async (signal) => {
      assert.equal(signal, controller.signal);
      enteredPermit.resolve();
      await permit.promise;
    },
    waitForDevToolsEndpoint: async () => "ws://127.0.0.1:32123/devtools/browser/ready",
  });
  const launching = launch({ signal: controller.signal });
  await Promise.race([enteredPermit.promise, launching]);
  assert.deepEqual(events, []);
  controller.abort("cancelled while waiting to start Chrome");
  permit.resolve();
  await assert.rejects(launching, (error) => error.code === "CANCELLED" && error.ownershipCertain === true);
  assert.deepEqual(events, []);
});

test("launcher preflight failures prove no Job was created without mutating shared errors", async () => {
  const shared = Object.freeze(Object.assign(new Error("no free debug port"), { code: "EADDRINUSE" }));
  for (const [overrides, code] of [
    [{ findChromeExecutable: () => null }, "CHROME_NOT_FOUND"],
    [{ broker: { running: false } }, "CHROME_BROKER_UNAVAILABLE"],
    [{ reserveLocalDebugPort: async () => { throw shared; } }, "EADDRINUSE"],
  ]) {
    const { events, launch } = launcherFixture(overrides);
    await assert.rejects(launch({ headless: false }), error => {
      assert.equal(error.code, code);
      assert.equal(error.ownershipCertain, true);
      return true;
    });
    assert.deepEqual(events, []);
  }
  assert.equal(shared.ownershipCertain, undefined);
});

test("launcher cancellation during real endpoint waiting never attaches or claims cleanup ownership", async (t) => {
  const controller = new AbortController();
  const reason = new Error("cancelled during readiness");
  const fixture = endpointFixture(t, (elapsed) => {
    if (elapsed >= 100) controller.abort(reason);
  });
  const { events, launch } = launcherFixture();
  await assert.rejects(
    launch({ userDataDir: fixture.dir, signal: controller.signal }),
    (error) => {
      assert.equal(error.code, "CANCELLED");
      assert.equal(error.message, reason.message);
      assert.notEqual(error.ownershipCertain, true, "a launched job still requires broker cleanup proof");
      return true;
    }
  );
  assert.deepEqual(events, ["launch"], "BrowserRun remains sole process cleanup owner");
  assert.equal(fixture.elapsed(), 100);
});

test("launcher preserves the identity barrier before Playwright attach", async () => {
  const { events, connections, launch } = launcherFixture({
    waitForDevToolsEndpoint: async () => "ws://127.0.0.1:32123/devtools/browser/ready",
  });
  const result = await launch();
  assert.deepEqual(events, ["launch", "barrier", "connect"]);
  assert.equal(result.rootPid, 123);
  assert.equal(result.endpoint, "http://127.0.0.1:32123");
  assert.deepEqual(connections, [["ws://127.0.0.1:32123/devtools/browser/ready", { noDefaults: false }]]);
});

test("manual headed windows retain their environment barrier without connecting Playwright", async () => {
  const context = { pages: () => [{ url: () => "about:blank" }] };
  const fixture = launcherFixture({ reserveLocalDebugPort: async () => 32123, waitForInteractiveCdp: async () => {},
    connectManualBrowser: async () => { fixture.events.push("manual-connect"); return { contexts: () => [context] }; },
    connectOverCDP: () => assert.fail("manual window must not connect Playwright") });
  const result = await fixture.launch({ headless: false, manual: true, headlessIdentity: null,
    environmentMode: "fixed", launchArgs: { locale: "de-DE", timezoneId: "Europe/Berlin" } });
  assert.equal(result.context, context);
  assert.deepEqual(fixture.events, ["launch", "barrier", "manual-connect"]);
});

test("inherited headed windows keep language arguments without a fatal environment barrier", async () => {
  for (const launchArgs of [{ locale: "zh-CN" }, { locale: "de-DE", timezoneId: "Europe/Berlin" }]) {
    const { events, connections, launch } = launcherFixture({
      reserveLocalDebugPort: async () => 32123,
      waitForInteractiveCdp: async () => {},
      installIdentityBarrier: async () => { throw new Error("inherited headed window must not install this barrier"); },
    });
    await launch({ headless: false, headlessIdentity: null, launchArgs });
    assert.deepEqual(events, ["launch", "connect"]);
    assert.deepEqual(connections, [["http://127.0.0.1:32123", { noDefaults: true }]]);
  }
});

test("fixed headed environments install before attach and reject initialization failure", async () => {
  const options = { headless: false, headlessIdentity: null, environmentMode: "fixed",
    launchArgs: { locale: "de-DE", timezoneId: "Europe/Berlin" } };
  const fixture = launcherFixture({ reserveLocalDebugPort: async () => 32123, waitForInteractiveCdp: async () => {} });
  await fixture.launch(options);
  assert.deepEqual(fixture.events, ["launch", "barrier", "connect"]);
  assert.deepEqual(fixture.connections, [["http://127.0.0.1:32123", { noDefaults: true }]]);
  const failed = launcherFixture({ reserveLocalDebugPort: async () => 32123, waitForInteractiveCdp: async () => {},
    installIdentityBarrier: async () => { throw new Error("locale initialization failed"); } });
  await assert.rejects(failed.launch(options), /locale initialization failed/);
  assert.deepEqual(failed.events, ["launch"], "no business attachment after an explicit fixed environment fails");
});

test("headless readiness normalizes the queue's string cancellation reason", async (t) => {
  const controller = new AbortController();
  const fixture = endpointFixture(t, () => controller.abort("queue cancelled"));
  await assert.rejects(
    waitForDevToolsEndpoint(fixture.dir, fixture.started, { signal: controller.signal }),
    (error) => error.code === "CANCELLED" && error.message === "queue cancelled"
  );
});

test("launcher cancellation during port reservation proves no broker launch occurred", async () => {
  const controller = new AbortController();
  const { events, launch } = launcherFixture({
    reserveLocalDebugPort: async () => {
      controller.abort("cancelled while reserving");
      return 32123;
    },
  });
  await assert.rejects(launch({ headless: false, signal: controller.signal }), (error) => {
    assert.equal(error.code, "CANCELLED");
    assert.equal(error.message, "cancelled while reserving");
    assert.equal(error.ownershipCertain, true);
    return true;
  });
  assert.deepEqual(events, []);
});

test("launcher routes browserEngine=edge to Edge executable, fails closed when missing, and rejects headless Edge", async () => {
  const launchedExecutables = [];
  const context = { pages: () => [{ url: () => "about:blank" }] };
  const okFixture = launcherFixture({
    broker: {
      running: true,
      generationId: "gen-edge",
      launch: async (_token, executable) => {
        launchedExecutables.push(executable);
        return { rootPid: 456, rootStartTime: 222 };
      },
    },
    findChromeExecutable: () => "C:\\Chrome\\chrome.exe",
    findEdgeExecutable: () => "C:\\Edge\\msedge.exe",
    reserveLocalDebugPort: async () => 32124,
    waitForInteractiveCdp: async () => {},
    connectManualBrowser: async () => ({ contexts: () => [context] }),
  });
  await okFixture.launch({
    headless: false,
    headlessIdentity: null,
    browserEngine: "edge",
    manual: true,
    environmentMode: "fixed",
    launchArgs: { locale: "en-US", timezoneId: "America/New_York" },
  });
  assert.deepEqual(launchedExecutables, ["C:\\Edge\\msedge.exe"]);

  const missingFixture = launcherFixture({
    findChromeExecutable: () => "C:\\Chrome\\chrome.exe",
    findEdgeExecutable: () => null,
  });
  await assert.rejects(
    missingFixture.launch({ headless: false, headlessIdentity: null, browserEngine: "edge" }),
    (error) => error.code === "EDGE_NOT_FOUND" && error.ownershipCertain === true
  );
  assert.deepEqual(missingFixture.events, []);

  const headlessFixture = launcherFixture({
    findEdgeExecutable: () => "C:\\Edge\\msedge.exe",
  });
  await assert.rejects(
    headlessFixture.launch({ headless: true, browserEngine: "edge" }),
    (error) => /仅支持 Google Chrome/.test(error.message) && error.ownershipCertain === true
  );
  assert.deepEqual(headlessFixture.events, []);
});

test("temporary window launch forwards browserEngine=edge to configured launcher", async (t) => {
  const fixtureRoot = path.join(fromRoot(), "tmp");
  fs.mkdirSync(fixtureRoot, { recursive: true });
  const profile = fs.mkdtempSync(path.join(fixtureRoot, "keeper-edge-temp-"));
  const previous = getChromeLauncher();
  const captured = [];
  const stop = new Error("stop before real edge");
  configureChromeLauncher({
    launch: async (options) => {
      captured.push(options);
      throw stop;
    },
  });
  t.after(() => {
    configureChromeLauncher(previous);
    assert.equal(path.dirname(profile), fixtureRoot);
    fs.rmSync(profile, { recursive: true, force: true });
  });

  await assert.rejects(
    launchForAccount(
      { id: "tmp_edge_test", profileDir: path.relative(fromRoot(), profile) },
      {
        headless: false,
        manual: true,
        runToken: "edge-token",
        inspectionProxyUrl: "http://127.0.0.1:21000",
        temporaryWindow: {
          id: "tmp_edge_test",
          browserEngine: "edge",
          locale: "en-US",
          timezone: "America/Los_Angeles",
        },
      }
    ),
    (error) => error === stop
  );
  assert.equal(captured.length, 1);
  assert.equal(captured[0].browserEngine, "edge");
  assert.equal(captured[0].manual, true);
  assert.equal(captured[0].environmentMode, "fixed");
});
