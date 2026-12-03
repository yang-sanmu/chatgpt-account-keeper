import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { randomUUID } from "node:crypto";
import { IcloudManager } from "../src/icloud/manager.js";
import { ICLOUD_DEFAULT_CONFIG, IcloudError, HOUR, classifyIcloudFailure, retryAfterTime, parseIcloudList, initialIcloudData, SqliteIcloudStore, validateDeleteEmails } from "../src/icloud/model.js";
import { IcloudBrowser, hmeEndpoint } from "../src/icloud/browser.js";
import { openKeeperRepository } from "../src/persistence/sqliteRepository.js";
import { assertRequestContract, assertMethodResultContract, assertOutgoingContract } from "../src/agent/contractValidator.js";

const NOW = Date.parse("2026-10-22T10:00:00Z");
const raw = (id = "old", extra = {}) => ({ origin: "ON_DEMAND", anonymousId: id, domain: "", forwardToEmail: "private@example.com",
  hme: `${id}@example.com`, label: "G", note: "云端备注", createTimestamp: NOW - 2 * HOUR, isActive: true, recipientMailId: "", ...extra });
const payload = rows => ({ success: true, timestamp: NOW / 1000, result: { hmeEmails: rows, forwardToEmails: [], selectedForwardTo: "private@example.com" } });

function fixture(t, overrides = {}) {
  let now = NOW; let saved = structuredClone(overrides.data ?? initialIcloudData());
  const calls = { launches: [], closes: 0, creates: 0, deletes: [], syncs: 0, hooks: null };
  const remote = { accountKey: "test-account", emails: parseIcloudList(payload([raw()])) };
  const store = { load: () => structuredClone(saved), save: data => { saved = structuredClone(data); } };
  const options = { store, dataRoot: path.join(os.tmpdir(), `icloud-unit-${randomUUID()}`), now: () => now,
    setTimer: () => ({ unref() {} }), clearTimer() {},
    browserFactory: hooks => ({
      async launch(config, request) { calls.hooks = hooks; calls.launches.push({ config, request }); },
      async openLogin() {},
      async sync() { calls.syncs++; if (overrides.onSync) await overrides.onSync(); if (overrides.syncError) throw overrides.syncError; hooks.onList(structuredClone(remote)); return structuredClone(remote); },
      async create(config, before) {
        const id = `new${++calls.creates}`; before(`${id}@example.com`);
        if (overrides.onCreate) await overrides.onCreate();
        if (overrides.createError) throw overrides.createError;
        remote.emails.push(...parseIcloudList(payload([raw(id, { label: config.label, note: config.note, createTimestamp: now })])));
        return `${id}@example.com`;
      },
      async delete(row, before) {
        calls.deletes.push(row);
        if (overrides.beforeDelete) await overrides.beforeDelete(row);
        before();
        if (overrides.onDelete) await overrides.onDelete(row);
        if (overrides.deleteError) throw overrides.deleteError;
        remote.emails = remote.emails.filter(item => item.id !== row.id);
      },
      async close() { calls.closes++; if (overrides.onClose) await overrides.onClose(); if (overrides.closeError) throw overrides.closeError; },
    }), ...overrides.managerOptions };
  const manager = new IcloudManager(options);
  t.after(() => manager.shutdown());
  return { manager, store, options, remote, calls, clock: value => { now = value; }, saved: () => saved };
}

test("deletion validates the entire batch before launching and deduplicates case-insensitively", async t => {
  assert.deepEqual(validateDeleteEmails([" Old@example.com ", "old@example.com"]), ["old@example.com"]);
  const { manager, calls } = fixture(t);
  for (const emails of [[], ["old@example.com", "bad address"], Array(1001).fill("old@example.com"), [null]]) {
    await assert.rejects(manager.delete({ emails }), error => error.kind === "validation");
  }
  assert.equal(calls.launches.length, 0);
  assertRequestContract({ id: "delete-request", method: "icloud.delete", params: { emails: ["old@example.com"] }, commandId: randomUUID() });
});

test("batch deletion handles active and inactive addresses, skips absent ones and preserves other metadata", async t => {
  const { manager, remote, calls } = fixture(t);
  remote.emails.push(...parseIcloudList(payload([raw("inactive", { isActive: false }), raw("keep")])));
  await manager.sync(); manager.updateLocal({ ids: ["keep"], localNote: "保留备注", usage: "used" });
  const result = await manager.delete({ emails: ["OLD@example.com", "old@example.com", "absent@example.com", "inactive@example.com"] });
  assert.deepEqual(result, { ok: true, count: 2, skipped: 1 });
  assert.deepEqual(calls.deletes.map(row => [row.id, row.remoteState]), [["old", "active"], ["inactive", "inactive"]]);
  assert.equal(manager.state().emails.length, 1);
  assert.equal(manager.state().emails[0].localNote, "保留备注");
  assert.equal(manager.state().emails[0].usage, "used");
  assertMethodResultContract("icloud.getState", manager.state());
  assert.equal(calls.launches.length, calls.closes);
});

test("deleting selected missing addresses removes their local records across sync and restart", async t => {
  const { manager, remote, calls, options } = fixture(t);
  remote.emails.push(...parseIcloudList(payload([raw("second"), raw("keep")])));
  await manager.sync(); manager.updateLocal({ ids: ["keep"], localNote: "保留备注", usage: "used" });
  remote.emails = []; await manager.sync();
  assert.ok(manager.state().emails.every(row => row.remoteState === "missing"));
  assert.deepEqual(await manager.delete({ emails: ["OLD@example.com", "second@example.com", "old@example.com"] }), { ok: true, count: 2, skipped: 0 });
  assert.equal(calls.deletes.length, 0, "missing addresses require no remote deletion");
  const remaining = manager.state().emails;
  assert.deepEqual(remaining.map(row => row.id), ["keep"]);
  assert.equal(remaining[0].localNote, "保留备注"); assert.equal(remaining[0].usage, "used");
  await manager.sync();
  const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
  assert.deepEqual(restarted.state().emails, remaining);
  assert.match(restarted.state().lastMessage, /同步/);
});

test("a mixed batch removes local missing records and remote addresses, skipping only unknown addresses", async t => {
  const { manager, remote, calls } = fixture(t);
  remote.emails.push(...parseIcloudList(payload([raw("active")])));
  await manager.sync(); remote.emails = remote.emails.filter(row => row.id !== "old");
  assert.deepEqual(await manager.delete({ emails: ["old@example.com", "active@example.com", "unknown@example.com"] }), { ok: true, count: 2, skipped: 1 });
  assert.deepEqual(manager.state().emails, []);
  assert.deepEqual(calls.deletes.map(row => row.id), ["active"]);
});

test("failed sync cannot erase a selected cached missing address", async t => {
  const overrides = {};
  const { manager, remote, calls } = fixture(t, overrides);
  await manager.sync(); remote.emails = []; await manager.sync();
  overrides.syncError = new IcloudError("service", "同步失败");
  await assert.rejects(manager.delete({ emails: ["old@example.com"] }), /同步失败/);
  assert.equal(manager.state().emails[0].id, "old");
  assert.equal(calls.deletes.length, 0);
});

test("a failed deletion stops the batch and retains the inactive address", async t => {
  const overrides = { deleteError: new IcloudError("service", "删除失败") };
  const { manager, remote, calls, saved } = fixture(t, overrides);
  remote.emails.push(...parseIcloudList(payload([raw("second")])));
  overrides.onDelete = () => { remote.emails[0].remoteState = "inactive"; };
  await assert.rejects(manager.delete({ emails: ["old@example.com", "second@example.com"] }), /删除失败/);
  assert.equal(calls.deletes.length, 1);
  assert.equal(manager.state().emails.find(row => row.id === "old").remoteState, "inactive");
  assert.equal(saved().pendingDelete.email, "old@example.com");
  await manager.sync();
  assert.equal(saved().pendingDelete, null);
  assert.equal(manager.state().emails.find(row => row.id === "old").remoteState, "inactive");
});

test("lost delete acknowledgement is reconciled once without another submission", async t => {
  const overrides = { deleteError: new IcloudError("timeout", "连接中断") };
  const { manager, remote, calls, saved } = fixture(t, overrides);
  overrides.onDelete = () => { assert.equal(saved().pendingDelete.email, "old@example.com"); remote.emails = []; };
  assert.deepEqual(await manager.delete({ emails: ["old@example.com"] }), { ok: true, count: 1, skipped: 0 });
  assert.equal(calls.deletes.length, 1);
  assert.equal(manager.state().emails.length, 0);
  assert.equal(saved().pendingDelete, null);
});

for (const lostAcknowledgement of [false, true]) {
  test(`a stale list after deletion retains intent until sync (lost acknowledgement: ${lostAcknowledgement})`, async t => {
    const overrides = lostAcknowledgement ? { deleteError: new IcloudError("timeout", "未收到删除结果") } : {};
    const { manager, remote, calls, saved } = fixture(t, overrides);
    const original = structuredClone(remote.emails[0]);
    remote.emails.push(...parseIcloudList(payload([raw("second")])));
    let stale = true;
    overrides.onDelete = () => { remote.emails = remote.emails.filter(row => row.id !== original.id); };
    overrides.onSync = () => {
      if (calls.deletes.length && stale && !remote.emails.some(row => row.id === original.id)) remote.emails.push(original);
    };
    await assert.rejects(manager.delete({ emails: [original.email, "second@example.com"] }));
    assert.equal(saved().pendingDelete?.email, original.email);
    assert.equal(manager.state().status, "uncertain");
    assert.equal(calls.deletes.length, 1, "the remaining batch must not run before reconciliation");
    stale = false; remote.emails = remote.emails.filter(row => row.id !== original.id);
    await manager.sync();
    assert.equal(saved().pendingDelete, null);
    assert.deepEqual(manager.state().emails.map(row => row.id), ["second"]);
    assert.equal(calls.deletes.length, 1, "sync resolves deletion without submitting again");
  });
}

test("unverified delete survives restart, pauses automation and resolves on explicit sync", async t => {
  const overrides = {};
  const { manager, calls, saved, options } = fixture(t, overrides);
  overrides.onDelete = () => { overrides.syncError = new IcloudError("service", "同步失败"); };
  await assert.rejects(manager.delete({ emails: ["old@example.com"] }), /同步失败/);
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().config.enabled, true, "uncertain delete pauses scheduling without wiping user preference");
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
  assert.equal(saved().pendingDelete.email, "old@example.com");
  assert.equal(manager.state().emails.length, 1);
  await assert.rejects(manager.create(), /先同步/);
  await manager.tick();
  assert.equal(calls.creates, 0);
  const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
  assert.equal(restarted.state().status, "uncertain");
  assert.equal(restarted.state().nextRunAt, null);
  assert.equal(restarted.timer, null);
  delete overrides.syncError;
  await restarted.sync();
  assert.equal(restarted.state().status, "idle");
  assert.equal(restarted.state().config.enabled, true);
  assert.notEqual(restarted.state().nextRunAt, null);
  assert.equal(saved().pendingDelete, null);
  assert.equal(calls.deletes.length, 1, "restart only reconciles; never replays a delete");
});

test("deletion refuses a different Apple account and serializes against other iCloud work", async t => {
  const overrides = {};
  const { manager, remote, calls } = fixture(t, overrides);
  await manager.sync(); remote.accountKey = "different-account";
  await assert.rejects(manager.delete({ emails: ["old@example.com"] }), error => error.kind === "account");
  assert.equal(calls.deletes.length, 0);
  remote.accountKey = "test-account";
  let release; overrides.onSync = () => new Promise(resolve => { release = resolve; });
  const work = manager.sync();
  while (!release) await new Promise(resolve => setImmediate(resolve));
  await assert.rejects(manager.delete({ emails: ["old@example.com"] }), error => error.code === "RESOURCE_BUSY");
  release(); await work;
});

test("default automation waits for login, then runs until the server limit every 61 minutes", async t => {
  const overrides = {}; const { manager, calls, clock } = fixture(t, overrides);
  assert.deepEqual(manager.state().config, {
    enabled: true, mode: "until_limit", batchSize: 5, intervalMinutes: 61, networkMode: "direct", label: "G", note: "",
  });
  manager.schedule();
  clock(NOW + 3 * HOUR); await manager.tick();
  await assert.rejects(manager.runNow(), /等待登录/);
  assert.equal(calls.launches.length, 0);
  assert.equal(manager.timer, null);
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.state().config.enabled, true);
  await manager.sync();
  const firstRun = NOW + 3 * HOUR + 61 * 60_000;
  assert.equal(manager.state().nextRunAt, new Date(firstRun).toISOString());
  assert.notEqual(manager.timer, null);
  overrides.onCreate = () => {
    if (calls.creates === 2) {
      const error = new IcloudError("limit", "达到限额", manager.now() + HOUR);
      error.creationRejected = true; throw error;
    }
  };
  clock(firstRun); await manager.tick();
  assert.equal(calls.creates, 2);
  assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 1);
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().nextRunAt, new Date(firstRun + 61 * 60_000).toISOString());
});

for (const status of ["not_logged_in", "needs_login"]) {
  test(`enabled settings can be saved and restarted while ${status} without launching Chrome`, async t => {
    const data = initialIcloudData(); data.status = status;
    if (status === "needs_login") data.accountKey = "test-account";
    data.nextRunAt = NOW + HOUR;
    const { manager, calls, options } = fixture(t, { data });
    manager.stop();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, label: "自定义标签", intervalMinutes: 75 });
    assert.equal(manager.state().status, status);
    assert.equal(manager.state().nextRunAt, null);
    const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
    restarted.schedule(); await restarted.tick();
    assert.equal(restarted.state().config.enabled, true);
    assert.equal(restarted.state().config.label, "自定义标签");
    assert.equal(restarted.timer, null);
    assert.equal(calls.launches.length, 0);
    await restarted.sync();
    assert.equal(restarted.state().status, "idle");
    assert.equal(restarted.state().nextRunAt, new Date(NOW + 75 * 60_000).toISOString());
  });
}

test("the manual browser's first list starts the default schedule without requiring another sync", async t => {
  const { manager, calls, remote, clock } = fixture(t);
  await manager.open();
  clock(NOW + HOUR);
  calls.hooks.onList(structuredClone(remote));
  const nextRunAt = new Date(NOW + HOUR + 61 * 60_000).toISOString();
  assert.equal(manager.state().nextRunAt, nextRunAt);
  assert.notEqual(manager.timer, null);
  await manager.close();
  assert.equal(manager.state().nextRunAt, nextRunAt);
  assert.equal(calls.creates, 0);
});

for (const kind of ["service", "rate_limit"]) {
  test(`a ${kind} sync failure while awaiting re-login cannot resume automation or hide the login reminder`, async t => {
    const data = initialIcloudData(); data.accountKey = "test-account"; data.status = "needs_login";
    const overrides = { data, syncError: new IcloudError(kind, "连接暂时失败") };
    const { manager, calls } = fixture(t, overrides);
    manager.saveConfig({ ...data.config, enabled: true });
    await assert.rejects(manager.sync());
    assert.equal(manager.state().status, "needs_login");
    assert.equal(manager.state().config.enabled, true);
    assert.equal(manager.state().nextRunAt, null);
    assert.equal(manager.timer, null);
    await manager.tick();
    assert.equal(calls.launches.length, 1);
    delete overrides.syncError;
    await manager.sync();
    assert.equal(manager.state().status, "idle");
    assert.equal(manager.state().nextRunAt, new Date(NOW + 61 * 60_000).toISOString());
  });
}

test("saving legacy settings without mode fields preserves the existing creation strategy", t => {
  const { manager } = fixture(t);
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, mode: "batch", batchSize: 2 });
  const { mode, batchSize, ...legacyInput } = manager.state().config;
  manager.saveConfig({ ...legacyInput, label: "新标签" });
  assert.equal(manager.state().config.mode, mode);
  assert.equal(manager.state().config.batchSize, batchSize);
  assert.equal(manager.state().config.label, "新标签");
});

test("verified list schema keeps cloud fields, uses milliseconds, and rejects incomplete snapshots", () => {
  const [row] = parseIcloudList(payload([raw()]));
  assert.equal(row.cloudNote, "云端备注"); assert.equal(row.createdAt, "2026-10-22T08:00:00.000Z");
  assert.equal(row.remoteState, "active"); assert.equal(row.id, "old");
  for (const body of [{ success: false }, payload([raw(), raw()]), payload([raw("a", { isActive: "true" })]), { success: true, result: {} }]) {
    assert.throws(() => parseIcloudList(body), error => error.kind === "format");
  }
  assert.deepEqual(parseIcloudList(payload([])), []);
});

test("sync preserves local metadata, marks imported records unknown and retains missing cloud addresses", async t => {
  const { manager, remote } = fixture(t);
  await manager.sync();
  assert.equal(manager.state().emails[0].usage, "unknown");
  manager.updateLocal({ ids: ["old"], usage: "used", localNote: "本地独立备注" });
  remote.emails[0].cloudNote = "云端更改"; remote.emails[0].remoteState = "inactive";
  await manager.sync();
  assert.equal(manager.state().emails[0].localNote, "本地独立备注");
  assert.equal(manager.state().emails[0].usage, "used"); assert.equal(manager.state().emails[0].cloudNote, "云端更改");
  remote.emails = []; await manager.sync();
  assert.equal(manager.state().emails[0].remoteState, "missing");
  assert.equal(manager.state().emails[0].usage, "used");
});

test("creation persists fixed label/note and marks only confirmed new addresses unused", async t => {
  const { manager, calls } = fixture(t);
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, label: "固定标签", note: "固定备注" });
  await manager.create();
  const result = manager.state();
  assert.equal(result.emails.find(row => row.id === "new1").usage, "unused");
  assert.equal(result.emails.find(row => row.id === "new1").label, "固定标签");
  assert.equal(result.emails.find(row => row.id === "new1").cloudNote, "固定备注");
  assert.equal(result.emails.find(row => row.id === "old").usage, "unknown");
  assert.equal(calls.creates, 1); assert.equal(calls.closes, 1); assert.equal(result.pendingEmail, null);
  assertMethodResultContract("icloud.getState", result);
  assertOutgoingContract({ event: "icloud.changed", seq: 1, revision: 1, instanceId: randomUUID(), occurredAt: new Date(NOW).toISOString(), payload: result });
});

test("manual and automatic single-mode creation share a persistent rolling-hour cap, including restart", async t => {
  const { manager, options, calls, clock } = fixture(t);
  await manager.sync(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "single", intervalMinutes: 1 });
  for (let i = 0; i < 5; i++) { clock(NOW + i * 60_000); await manager.create({ automatic: i % 2 === 0 }); }
  await assert.rejects(manager.create(), error => error.kind === "rate_limit"); assert.equal(calls.creates, 5);
  const restart = new IcloudManager(options); t.after(() => restart.shutdown());
  await assert.rejects(restart.create(), error => error.kind === "rate_limit"); assert.equal(calls.creates, 5);
  clock(NOW + HOUR + 2000); await restart.create(); assert.equal(calls.creates, 6);
});

test("legacy settings retain single mode and their saved interval", t => {
  const data = initialIcloudData(); delete data.config.mode; delete data.config.batchSize;
  data.config.intervalMinutes = 60; data.config.enabled = false; data.config.networkMode = "system";
  const { manager } = fixture(t, { data });
  assert.equal(manager.state().config.mode, "single");
  assert.equal(manager.state().config.batchSize, 5);
  assert.equal(manager.state().config.intervalMinutes, 60);
  assert.equal(manager.state().config.enabled, false);
  assert.equal(manager.state().config.networkMode, "system");
  assertMethodResultContract("icloud.getState", manager.state());
});

test("a scheduled batch creates five sequentially in one browser, then waits sixty minutes", async t => {
  const { manager, calls, clock } = fixture(t);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", intervalMinutes: 60 });
  assert.equal(manager.state().nextRunAt, new Date(NOW + HOUR).toISOString());
  clock(NOW + HOUR); await manager.tick();
  assert.equal(calls.creates, 5);
  assert.equal(calls.launches.length, 2); // initial sync + one browser for the whole batch
  assert.equal(calls.closes, 2);
  assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 5);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
  assert.match(manager.state().lastMessage, /本轮结束，已申请 5 个/);
  clock(NOW + 2 * HOUR); await manager.tick();
  assert.equal(calls.creates, 10);
  clock(NOW + 3 * HOUR); await manager.create();
  assert.equal(calls.creates, 11, "the manual button still requests exactly one address");
});

test("until-limit mode passes local estimates, stops on server 429 and retains cooldown across restart", async t => {
  const overrides = {};
  const { manager, remote, calls, clock, options } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
  clock(NOW + HOUR);
  manager.data.attempts = Array(5).fill(NOW + HOUR - 1000);
  remote.emails = parseIcloudList(payload(Array.from({ length: 5 }, (_, i) => raw(`external${i}`, { createTimestamp: NOW + HOUR - 1000 }))));
  const rate = classifyIcloudFailure({ status: 429, retryAfter: "7200" }, NOW + HOUR);
  rate.creationRejected = true;
  overrides.onCreate = () => { if (calls.creates === 7) overrides.createError = rate; };
  await manager.tick();
  assert.equal(calls.creates, 7);
  assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 6);
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().status, "cooldown");
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 3 * HOUR).toISOString());
  const restart = new IcloudManager(options); t.after(() => restart.shutdown());
  await restart.tick();
  assert.equal(calls.creates, 7);
  assert.equal(restart.state().nextRunAt, new Date(NOW + 3 * HOUR).toISOString());
});

test("runNow cancels the old timer, runs the saved batch and schedules from completion", async t => {
  const timers = new Map();
  const overrides = { managerOptions: {
    setTimer: (callback, delay) => { const token = {}; timers.set(token, { callback, delay }); return token; },
    clearTimer: token => timers.delete(token),
  } };
  const { manager, calls, clock, saved } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", intervalMinutes: 60 });
  const originalTimer = manager.timer;
  let finishFirst;
  overrides.onCreate = () => calls.creates === 1 ? new Promise(resolve => { finishFirst = resolve; }) : undefined;
  clock(NOW + 10 * 60_000);
  const round = manager.runNow({ operationId: "manual-round" });
  while (!finishFirst) await new Promise(resolve => setImmediate(resolve));
  assert.equal(timers.has(originalTimer), false);
  assert.equal(timers.size, 0);
  assert.equal(manager.state().nextRunAt, null);
  await assert.rejects(manager.runNow(), error => error.code === "RESOURCE_BUSY");
  // The original deadline passes while this round is still running.
  clock(NOW + HOUR + 60_000);
  finishFirst();
  assert.equal((await round).count, 5);
  assert.equal(calls.creates, 5);
  assert.equal(calls.launches.at(-1).request.operationId, "manual-round");
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR + 60_000).toISOString());
  assert.equal(saved().nextRunAt, NOW + 2 * HOUR + 60_000);
  assert.equal(timers.size, 1);
  assert.equal(timers.get(manager.timer).delay, HOUR);
});

for (const outcome of ["success", "limit", "long-cooldown"]) {
  test(`${outcome} schedules from final sync and browser cleanup completion`, async t => {
    const timers = new Map();
    const overrides = { managerOptions: {
      setTimer: (callback, delay) => { const token = {}; timers.set(token, { callback, delay }); return token; },
      clearTimer: token => timers.delete(token),
    } };
    const { manager, calls, clock, saved } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: outcome === "success" ? "batch" : "until_limit", batchSize: 1, intervalMinutes: 60 });
    overrides.onCreate = () => {
      clock(NOW + 2 * 60_000);
      if (outcome !== "success") {
        const error = new IcloudError("rate_limit", "达到限额", NOW + (outcome === "long-cooldown" ? 3 : 1) * HOUR);
        error.creationRejected = true; throw error;
      }
    };
    overrides.onSync = () => { if (calls.creates) clock(NOW + 5 * 60_000); };
    let finishClose;
    overrides.onClose = () => new Promise(resolve => { finishClose = resolve; });
    const round = outcome === "success" ? manager.runNow() : manager.tick();
    while (!finishClose) await new Promise(resolve => setImmediate(resolve));
    assert.equal(timers.size, 0, "no next timer while this round is still closing its browser");
    clock(NOW + 6 * 60_000);
    finishClose(); await round;
    const expected = outcome === "long-cooldown" ? NOW + 3 * HOUR : NOW + 66 * 60_000;
    assert.equal(saved().nextRunAt, expected);
    assert.equal(manager.state().nextRunAt, new Date(expected).toISOString());
    assert.equal(timers.size, 1);
    assert.equal(timers.get(manager.timer).delay, expected - manager.now());
  });
}

test("stopping during browser cleanup does not schedule another round", async t => {
  const overrides = {}; const { manager, clock } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "single" });
  overrides.onClose = () => { clock(NOW + 5 * 60_000); manager.stop(); };
  await manager.runNow();
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
});

test("runNow requires enabled automation and a closed manual browser without changing the schedule", async t => {
  const { manager, calls } = fixture(t);
  manager.stop();
  await assert.rejects(manager.runNow(), error => error.kind === "validation");
  assert.equal(calls.launches.length, 0);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  const next = manager.state().nextRunAt;
  await manager.open();
  await assert.rejects(manager.runNow(), error => error.kind === "validation");
  assert.equal(manager.state().nextRunAt, next);
  assert.equal(calls.creates, 0);
});

test("runNow retries during cooldown while scheduled rounds keep waiting", async t => {
  const overrides = {}; const { manager, calls, clock } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
  overrides.onCreate = () => {
    if (calls.creates >= 3) {
      const rate = classifyIcloudFailure({ status: 429, retryAfter: "7200" }, manager.now());
      rate.creationRejected = true; throw rate;
    }
  };
  assert.deepEqual(await manager.runNow(), { ok: true, count: 2, limited: true });
  assert.equal(calls.creates, 3);
  assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 2);
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
  clock(NOW + 10 * 60_000);
  await manager.tick();
  assert.equal(calls.creates, 3);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
  assert.deepEqual(await manager.runNow(), { ok: true, count: 0, limited: true });
  assert.equal(calls.creates, 4, "a manual round reaches iCloud despite the saved cooldown");
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
  assert.equal(manager.state().cooldownUntil, new Date(NOW + 2 * HOUR).toISOString());
});

for (const mode of ["single", "batch", "until_limit"]) {
  test(`zero-success manual ${mode} round preserves deadlines, attempts and the timer across restart`, async t => {
    const timers = new Map();
    const overrides = { managerOptions: {
      setTimer: (callback, delay) => { const token = {}; timers.set(token, { callback, delay }); return token; },
      clearTimer: token => timers.delete(token),
    } };
    const { manager, clock, saved, options } = fixture(t, overrides);
    await manager.sync();
    manager.data.cooldownUntil = NOW + 30 * 60_000;
    manager.data.attempts = Array(4).fill(NOW - 60_000);
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode, intervalMinutes: 60 });
    const previous = saved();
    overrides.onCreate = () => {
      const rate = new IcloudError("rate_limit", "达到限额", manager.now() + 2 * HOUR);
      rate.creationRejected = true; throw rate;
    };
    overrides.onClose = () => clock(NOW + 20 * 60_000);
    clock(NOW + 10 * 60_000);
    assert.deepEqual(await manager.runNow(), { ok: true, count: 0, limited: true });
    assert.equal(saved().nextRunAt, previous.nextRunAt);
    assert.equal(saved().cooldownUntil, previous.cooldownUntil);
    assert.deepEqual(saved().attempts, previous.attempts);
    assert.equal(timers.size, 1);
    assert.equal(timers.get(manager.timer).delay, 40 * 60_000);
    const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
    assert.equal(restarted.state().nextRunAt, new Date(previous.nextRunAt).toISOString());
    assert.equal(restarted.state().cooldownUntil, new Date(previous.cooldownUntil).toISOString());
  });
}

for (const outcome of ["limit", "network", "auth", "stop"]) {
  test(`zero-success manual ${outcome} keeps the original wait without reviving stopped automation`, async t => {
    const overrides = {}; const { manager, clock, saved } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
    clock(NOW + 10 * 60_000);
    if (["network", "auth"].includes(outcome)) {
      overrides.syncError = new IcloudError(outcome === "auth" ? "auth" : "service", "同步失败");
    } else {
      overrides.onCreate = () => {
        if (outcome === "stop") manager.stop();
        const rate = new IcloudError("rate_limit", "达到限额", NOW + 2 * HOUR);
        rate.creationRejected = true; throw rate;
      };
    }
    overrides.onClose = () => clock(NOW + 15 * 60_000);
    if (["network", "auth"].includes(outcome)) await assert.rejects(manager.runNow());
    else assert.equal((await manager.runNow()).count, 0);
    const scheduled = ["limit", "network"].includes(outcome);
    assert.equal(manager.state().config.enabled, outcome !== "stop");
    assert.equal(saved().cooldownUntil, null);
    assert.equal(saved().nextRunAt, scheduled ? NOW + HOUR : null);
    assert.deepEqual(saved().attempts, []);
    if (!scheduled) assert.equal(manager.timer, null);
    if (outcome === "limit") assert.equal(manager.state().status, "idle");
    if (outcome === "auth") assert.equal(manager.state().status, "needs_login");
  });
}

test("a manual round with a confirmed success still reschedules even when a later attempt fails", async t => {
  const overrides = {}; const { manager, calls, clock, saved } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
  clock(NOW + 10 * 60_000);
  overrides.onCreate = () => {
    if (calls.creates === 2) {
      const error = new IcloudError("rate_limit", "达到限额", NOW + 2 * HOUR);
      error.creationRejected = true; throw error;
    }
  };
  overrides.onClose = () => clock(NOW + 20 * 60_000);
  assert.deepEqual(await manager.runNow(), { ok: true, count: 1, limited: true });
  assert.equal(saved().cooldownUntil, NOW + 2 * HOUR);
  assert.equal(saved().nextRunAt, NOW + 2 * HOUR);
});

test("automatic reconciliation counts an already-created address before ending on a limit", async t => {
  const overrides = {}; const { manager, remote, clock, saved } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
  clock(NOW + 10 * 60_000);
  overrides.onCreate = () => {
    remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: manager.now() })])));
    throw new IcloudError("rate_limit", "其他请求受到限流", manager.now() + HOUR);
  };
  overrides.onClose = () => clock(NOW + 20 * 60_000);
  assert.deepEqual(await manager.runNow(), { ok: true, count: 1, limited: true });
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(saved().cooldownUntil, NOW + 70 * 60_000);
  assert.equal(saved().nextRunAt, NOW + 80 * 60_000);
});

for (const kind of ["rate_limit", "limit"]) {
  test(`a ${kind} during reconciliation ends a recovered creation instead of starting another`, async t => {
    const overrides = {}; const { manager, remote, calls } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 2, intervalMinutes: 60 });
    overrides.onCreate = () => {
      if (calls.creates === 1) {
        remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
        throw new IcloudError("timeout", "未收到创建完成提示");
      }
    };
    overrides.onSync = () => {
      if (calls.creates === 1) {
        calls.hooks.onList(structuredClone(remote));
        throw new IcloudError(kind, "其他请求达到限额", NOW + 2 * HOUR);
      }
    };
    assert.deepEqual(await manager.runNow(), { ok: true, count: 1, limited: true });
    assert.equal(calls.creates, 1);
    assert.equal(manager.state().pendingEmail, null);
    assert.equal(manager.state().cooldownUntil, new Date(NOW + 2 * HOUR).toISOString());
    assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
  });
}

test("a reconciliation limit does not hide an authentication failure", async t => {
  const overrides = {}; const { manager, remote, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 2 });
  overrides.onCreate = () => {
    remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
    throw new IcloudError("auth", "需要重新登录");
  };
  overrides.onSync = () => {
    if (calls.creates) {
      calls.hooks.onList(structuredClone(remote));
      throw new IcloudError("rate_limit", "同步限流", NOW + 2 * HOUR);
    }
  };
  await assert.rejects(manager.runNow(), error => error.kind === "auth");
  assert.equal(calls.creates, 1);
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
  assert.equal(manager.state().status, "needs_login");
  assert.equal(manager.state().cooldownUntil, new Date(NOW + 2 * HOUR).toISOString());
});

test("shutdown during a zero-success manual round saves the original deadlines", async t => {
  const overrides = {}; const { manager, calls, clock, saved, options } = fixture(t, overrides);
  await manager.sync();
  manager.data.cooldownUntil = NOW + 30 * 60_000;
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
  const previous = saved();
  overrides.onCreate = () => {
    const rate = new IcloudError("rate_limit", "达到限额", NOW + 2 * HOUR);
    rate.creationRejected = true; throw rate;
  };
  let cancelSync;
  overrides.onSync = () => calls.creates ? new Promise((resolve, reject) => { cancelSync = reject; }) : undefined;
  clock(NOW + 10 * 60_000);
  const round = manager.runNow();
  while (!cancelSync) await new Promise(resolve => setImmediate(resolve));
  const shutdown = manager.shutdown();
  cancelSync(new IcloudError("cancelled", "应用退出"));
  await round; await shutdown;
  assert.equal(saved().nextRunAt, previous.nextRunAt);
  assert.equal(saved().cooldownUntil, previous.cooldownUntil);
  assert.deepEqual(saved().attempts, previous.attempts);
  assert.equal(manager.timer, null);
  const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
  assert.equal(restarted.state().nextRunAt, new Date(previous.nextRunAt).toISOString());
  assert.equal(restarted.state().cooldownUntil, new Date(previous.cooldownUntil).toISOString());
});

for (const mode of ["single", "batch", "until_limit"]) {
  test(`manual ${mode} round ignores saved cooldown and rolling-hour estimates for the entire round`, async t => {
    const overrides = {}; const { manager, remote, calls, clock } = fixture(t, overrides);
    remote.emails = parseIcloudList(payload(Array.from({ length: 5 }, (_, i) => raw(`external${i}`, { createTimestamp: NOW - 60_000 }))));
    await manager.sync();
    manager.data.attempts = Array(5).fill(NOW - 60_000);
    manager.data.cooldownUntil = NOW + 3 * HOUR;
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode, batchSize: 5, intervalMinutes: 60 });
    await manager.tick();
    assert.equal(calls.creates, 0);
    overrides.onCreate = () => {
      if (mode === "until_limit" && calls.creates === 3) {
        const rate = new IcloudError("rate_limit", "达到限额", NOW + HOUR);
        rate.creationRejected = true; throw rate;
      }
    };
    overrides.onClose = () => clock(NOW + 5 * 60_000);
    const result = await manager.runNow();
    assert.equal(result.count, mode === "single" ? 1 : mode === "batch" ? 5 : 2);
    assert.equal(calls.creates, mode === "single" ? 1 : mode === "batch" ? 5 : 3);
    assert.equal(manager.state().pendingEmail, null);
    assert.equal(manager.state().config.enabled, true);
    assert.equal(manager.state().cooldownUntil, mode === "until_limit" ? new Date(NOW + HOUR).toISOString() : null);
    assert.equal(manager.state().nextRunAt, new Date(NOW + 65 * 60_000).toISOString());
  });
}

test("stopping a runNow round finishes the submitted address and cancels future automatic work", async t => {
  const overrides = {}; const { manager, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", intervalMinutes: 60 });
  overrides.onCreate = () => manager.stop();
  await manager.runNow();
  assert.equal(calls.creates, 1);
  assert.equal(manager.state().emails.find(row => row.id === "new1").usage, "unused");
  assert.equal(manager.state().config.enabled, false);
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
});

test("the observed HTTP 200 -41015 response ends a round, syncs and automatically resumes after cooldown", async t => {
  const overrides = {}; const { manager, calls, clock, saved, options } = fixture(t, overrides);
  const body = { success: false, error: { errorCode: "-41015", errorMessage: "You have reached the limit of addresses you can create right now. Please try again later.", retryAfter: 2 } };
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 61 });
  overrides.onCreate = () => {
    if (calls.creates % 3 === 0) {
      const error = classifyIcloudFailure({ status: 200, body }, manager.now());
      error.creationRejected = true; throw error;
    }
  };
  assert.deepEqual(await manager.runNow(), { ok: true, count: 2, limited: true });
  assert.equal(calls.syncs, 5, "initial sync, round start, two successes, and rejected submission all sync automatically");
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().status, "cooldown");
  assert.equal(manager.state().nextRunAt, new Date(NOW + 61 * 60_000).toISOString());
  assert.equal(saved().pendingCreate, null);
  const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
  clock(NOW + 61 * 60_000); await restarted.tick();
  assert.equal(calls.creates, 6);
  assert.equal(restarted.state().emails.filter(row => row.usage === "unused").length, 4);
  assert.equal(restarted.state().config.enabled, true);
  assert.equal(restarted.state().pendingEmail, null);
});

test("a lost success acknowledgement is reconciled automatically without stopping the round", async t => {
  const overrides = {}; const { manager, remote, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 2 });
  overrides.onCreate = () => {
    if (calls.creates === 1) {
      remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
      throw new IcloudError("timeout", "未收到成功提示");
    }
  };
  assert.equal((await manager.runNow()).count, 2);
  assert.equal(calls.creates, 2);
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 2);
});

for (const kind of ["format", "service", "timeout"]) {
  test(`the fifth created address is confirmed automatically after one ${kind} list failure`, async t => {
    const overrides = {}; const { manager, calls } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 5, intervalMinutes: 60 });
    let failed = false;
    overrides.onSync = () => {
      if (calls.creates === 5 && !failed) {
        failed = true;
        throw new IcloudError(kind, "iCloud 列表格式不受支持，已保留上次同步数据");
      }
    };
    assert.equal((await manager.runNow()).count, 5);
    assert.equal(calls.creates, 5, "retry only reads the list; never submits the fifth address again");
    assert.equal(calls.syncs, 8);
    assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 5);
    assert.equal(manager.state().pendingEmail, null);
    assert.equal(manager.state().config.enabled, true);
  });
}

test("a temporarily stale list is retried before requesting another address", async t => {
  const overrides = {}; const { manager, remote, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 1 });
  let newRow; let reconciliations = 0;
  overrides.onSync = () => {
    if (!calls.creates) return;
    if (++reconciliations === 1) newRow = remote.emails.pop();
    else remote.emails.push(newRow);
  };
  assert.equal((await manager.runNow()).count, 1);
  assert.equal(reconciliations, 2);
  assert.equal(calls.creates, 1);
  assert.equal(manager.state().pendingEmail, null);
});

test("persistent malformed lists stop after three reconciliation attempts and preserve the submitted address", async t => {
  const overrides = {}; const { manager, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 5 });
  overrides.onSync = () => { if (calls.creates === 5) throw new IcloudError("format", "列表格式异常"); };
  await assert.rejects(manager.runNow(), error => error.kind === "format");
  assert.equal(calls.creates, 5);
  assert.equal(calls.syncs, 9);
  assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 4);
  assert.equal(manager.state().pendingEmail, "new5@example.com");
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
  assert.equal(manager.state().config.enabled, true);
});

for (const kind of ["auth", "account", "rate_limit", "limit", "cancelled"]) {
  test(`reconciliation does not retry a ${kind} response`, async t => {
    const overrides = {}; const { manager, calls } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "batch", batchSize: 5 });
    overrides.onSync = () => { if (calls.creates) throw new IcloudError(kind, "同步无法继续"); };
    await assert.rejects(manager.runNow(), error => error.kind === kind);
    assert.equal(calls.syncs, 3);
    assert.equal(calls.creates, 1);
  });
}

test("a rejected limit needs no manual acknowledgement even if the following sync fails", async t => {
  const overrides = {}; const { manager, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit" });
  overrides.onCreate = () => {
    overrides.syncError = new IcloudError("service", "同步暂时失败");
    const error = new IcloudError("rate_limit", "达到限额", NOW + HOUR);
    error.creationRejected = true; throw error;
  };
  assert.equal((await manager.create({ automatic: true })).limited, true);
  assert.equal(calls.syncs, 3);
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().status, "cooldown");
});

test("ordinary retry messages are service errors, not address limits", () => {
  for (const errorMessage of ["Something went wrong. Please try again later.", "服务暂时不可用，请稍后再试"]) {
    const error = classifyIcloudFailure({ status: 503, body: { success: false, error: { errorMessage } } }, NOW);
    assert.equal(error.kind, "service");
  }
  assert.equal(classifyIcloudFailure({ status: 200, body: { success: false, error: { errorCode: "-41015" } } }, NOW).kind, "rate_limit");
});

test("quantity-limit responses retain a longer Retry-After deadline", async t => {
  const error = classifyIcloudFailure({ status: 200, retryAfter: "7200",
    body: { success: false, error: { errorMessage: "You have reached the limit of addresses" } } }, NOW);
  assert.equal(error.kind, "limit");
  error.creationRejected = true;
  const { manager } = fixture(t, { createError: error });
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
  assert.equal((await manager.create({ automatic: true })).limited, true);
  assert.equal(manager.state().cooldownUntil, new Date(NOW + 2 * HOUR).toISOString());
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
});

for (const scenario of ["limit then auth", "timeout then limit"]) {
  test(`${scenario} preserves server cooldown through automatic reconciliation and restart`, async t => {
    const overrides = {}; const { manager, remote, options } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 15 });
    const rate = new IcloudError("rate_limit", "达到限额", NOW + 2 * HOUR);
    overrides.onCreate = () => {
      if (scenario === "limit then auth") {
        rate.creationRejected = true;
        overrides.syncError = new IcloudError("auth", "需要重新登录");
        throw rate;
      }
      overrides.syncError = rate;
      throw new IcloudError("timeout", "未收到创建结果");
    };
    await assert.rejects(manager.create({ automatic: true }));
    assert.equal(manager.state().config.enabled, true);
    assert.equal(manager.state().status, scenario === "limit then auth" ? "needs_login" : "uncertain");
    assert.equal(manager.state().cooldownUntil, new Date(NOW + 2 * HOUR).toISOString());
    if (scenario === "limit then auth") {
      assert.equal(manager.state().nextRunAt, null);
      assert.equal(manager.timer, null);
    } else {
      assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
      assert.notEqual(manager.timer, null);
    }
    const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
    overrides.syncError = null;
    if (scenario === "timeout then limit") remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
    await restarted.sync();
    assert.equal(restarted.state().config.enabled, true);
    assert.equal(restarted.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
  });
}

for (const mode of ["batch", "until_limit"]) {
  test(`stopping ${mode} finishes the submitted address without starting another`, async t => {
    const overrides = {}; const { manager, calls } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode, intervalMinutes: 60 });
    overrides.onCreate = () => manager.stop();
    await manager.tick();
    assert.equal(calls.creates, 1);
    assert.equal(manager.state().emails.find(row => row.id === "new1").usage, "unused");
    assert.equal(manager.state().config.enabled, false);
    assert.equal(manager.state().nextRunAt, null);
    assert.equal(manager.state().pendingEmail, null);
    assert.equal(manager.state().busy, false);
  });
}

for (const kind of ["limit", "timeout"]) {
  test(`until-limit mode stops the round on ${kind} and retains earlier successes`, async t => {
    const overrides = {}; const { manager, calls } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 60 });
    const error = new IcloudError(kind, "模拟服务端响应");
    if (kind === "limit") error.creationRejected = true;
    overrides.onCreate = () => { if (calls.creates === 3) overrides.createError = error; };
    await manager.tick();
    assert.equal(calls.creates, 3);
    assert.equal(manager.state().emails.filter(row => row.usage === "unused").length, 2);
    assert.equal(manager.state().config.enabled, true);
    assert.equal(manager.state().status, kind === "limit" ? "cooldown" : "uncertain");
    assert.equal(manager.state().pendingEmail, kind === "limit" ? null : "new3@example.com");
    if (kind === "timeout") {
      assert.equal(manager.state().nextRunAt, new Date(NOW + 5 * 60_000).toISOString());
      assert.notEqual(manager.timer, null);
    }
  });
}

test("addresses created on other devices also defer single-mode creation", async t => {
  const { manager, remote, calls } = fixture(t);
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, mode: "single" });
  remote.emails = parseIcloudList(payload(Array.from({ length: 5 }, (_, i) => raw(`external${i}`, { createTimestamp: NOW - 60_000 }))));
  await assert.rejects(manager.create(), error => error.kind === "rate_limit"); assert.equal(calls.creates, 0);
});

test("429 and generic quantity limits retain automation and respect cooldown", async t => {
  const rate = classifyIcloudFailure({ status: 429, retryAfter: "3600" }, NOW);
  rate.creationRejected = true;
  const { manager, calls } = fixture(t, { createError: rate });
  await manager.sync(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  await assert.rejects(manager.create(), error => error.kind === "rate_limit");
  assert.equal(manager.state().status, "cooldown"); assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().cooldownUntil, new Date(NOW + HOUR).toISOString());
  await assert.rejects(manager.create()); assert.equal(calls.creates, 1);
  const limit = classifyIcloudFailure({ body: { success: false, error: { errorMessage: "已达到创建地址上限" } } }, NOW);
  assert.equal(limit.kind, "limit");
  manager.failed("create", limit); assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().status, "cooldown");
  assert.equal(retryAfterTime("invalid", NOW), NOW + HOUR);
  assert.equal(retryAfterTime(new Date(NOW + HOUR).toUTCString(), NOW), NOW + HOUR);
});

test("lost create acknowledgement survives restart and reconciles without another create", async t => {
  const { manager, remote, options, calls } = fixture(t, { createError: new IcloudError("timeout", "模拟超时") });
  await assert.rejects(manager.create());
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().nextRunAt, new Date(NOW + 5 * 60_000).toISOString());
  assert.notEqual(manager.timer, null);
  const restarted = new IcloudManager(options); t.after(() => restarted.shutdown());
  await restarted.tick(); assert.equal(calls.creates, 1, "background tick before reconcile time must not create again");
  await assert.rejects(restarted.create()); assert.equal(calls.creates, 1);
  remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
  assert.equal((await restarted.create()).reconciled, true);
  assert.equal(restarted.state().pendingEmail, null);
  assert.equal(restarted.state().emails.find(row => row.id === "new1").usage, "unused"); assert.equal(calls.creates, 1);
});

test("a rate error after submission cannot clear intent unless it rejected that address", async t => {
  const { manager, remote } = fixture(t, { createError: classifyIcloudFailure({ status: 429, retryAfter: "7200" }, NOW) });
  await assert.rejects(manager.create());
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().pendingEmail, "new1@example.com");
  assert.equal(manager.state().cooldownUntil, new Date(NOW + 2 * HOUR).toISOString());
  remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 2 * HOUR).toISOString());
});

test("an explicit POST 429 is recognized before its body finishes; list 429 keeps intent uncertain", async () => {
  const browser = new IcloudBrowser({}); browser.submittedCandidate = "candidate@example.com";
  const response = { status: () => 429, headers: () => ({ "retry-after": "3600" }),
    json: () => { throw new Error("Must not await a throttled response body"); },
    request: () => ({ method: () => "POST", postDataJSON: () => ({ hme: "candidate@example.com" }) }) };
  await browser.readResponse(response, new URL("https://maildomainws.icloud.com.cn/v2/hme/reserve"), 1);
  assert.equal(browser.failure.kind, "rate_limit"); assert.equal(browser.failure.creationRejected, true);
  await browser.readResponse({ ...response, request: () => ({ method: () => "GET" }) }, new URL("https://maildomainws.icloud.com.cn/v2/hme/list"), 2);
  assert.equal(browser.failure.kind, "rate_limit"); assert.equal(browser.failure.creationRejected, undefined);
});

for (const bodyOutcome of ["aborted", "malformed"]) {
  test(`an old ${bodyOutcome} list response cannot poison a new sync`, async () => {
    const browser = new IcloudBrowser({});
    const url = new URL("https://maildomainws.icloud.com.cn/v2/hme/list?dsid=123");
    let finishBody; let failBody;
    const old = browser.readResponse({ status: () => 200, headers: () => ({}),
      json: () => new Promise((resolve, reject) => { finishBody = resolve; failBody = reject; }) }, url, ++browser.sequence);
    browser.openLogin = async () => {
      if (bodyOutcome === "aborted") failBody(new Error("Navigation discarded response body"));
      else finishBody({});
      await old;
      await browser.readResponse({ status: () => 200, headers: () => ({}), json: async () => payload([raw()]) }, url, ++browser.sequence);
    };
    browser.page = { isClosed: () => false };
    const list = await browser.sync();
    assert.equal(list.emails.length, 1);
    assert.equal(browser.failure, null);
  });
}

for (const kind of ["timeout", "service"]) {
  test(`a native navigation ${kind} after create is classified for automatic reconciliation`, async t => {
    const overrides = {}; const { manager, remote, calls } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, mode: "single" });
    const browser = new IcloudBrowser({});
    let navigations = 0;
    browser.page = {
      isClosed: () => false,
      goto: async () => {
        if (++navigations === 1) {
          const error = new Error(kind === "timeout" ? "page.goto: Timeout exceeded" : "page.goto: net::ERR_CONNECTION_RESET");
          if (kind === "timeout") error.name = "TimeoutError";
          throw error;
        }
        browser.latest = { ...structuredClone(remote), sequence: ++browser.sequence };
      },
    };
    overrides.onSync = async () => { if (calls.creates) await browser.sync(); };
    assert.equal((await manager.runNow()).count, 1);
    assert.equal(navigations, 2);
    assert.equal(manager.state().pendingEmail, null);
    assert.equal(manager.state().config.enabled, true);
    assert.equal(calls.creates, 1);
  });
}

test("authentication expiry pauses scheduling without wiping enabled preference and resumes after re-login sync", async t => {
  const overrides = {}; const { manager, calls } = fixture(t, overrides);
  await manager.sync(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  overrides.syncError = classifyIcloudFailure({ status: 421 }, NOW);
  await assert.rejects(manager.sync());
  assert.equal(manager.state().status, "needs_login");
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
  assert.equal(manager.state().emails.length, 1);
  const launchesBeforeTick = calls.launches.length;
  await manager.tick();
  assert.equal(calls.launches.length, launchesBeforeTick, "must not launch background Chrome while logged out");
  delete overrides.syncError;
  await manager.sync();
  assert.equal(manager.state().status, "idle");
  assert.equal(manager.state().config.enabled, true);
  assert.notEqual(manager.state().nextRunAt, null);
  assert.notEqual(manager.timer, null);
});

test("a navigation interrupted by closing the browser is cancelled instead of retried", async () => {
  const browser = new IcloudBrowser({});
  browser.page = { isClosed: () => true, goto: async () => { throw new Error("Target closed"); } };
  await assert.rejects(browser.sync(), error => error.kind === "cancelled");
});

test("different Apple accounts cannot mix rows or inherit auto-create permission", async t => {
  const { manager, remote } = fixture(t);
  await manager.sync(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  remote.accountKey = "other-account";
  await assert.rejects(manager.sync(), error => error.kind === "account");
  assert.equal(manager.state().config.enabled, false); assert.equal(manager.state().emails.length, 1);
});

test("concurrent actions are serialized; stop prevents following automatic work", async t => {
  let complete; const wait = new Promise(resolve => { complete = resolve; });
  const { manager, calls } = fixture(t, { onCreate: () => wait });
  await manager.sync(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  const first = manager.create({ automatic: true });
  await assert.rejects(manager.create(), error => error.code === "RESOURCE_BUSY");
  while (!calls.creates) await new Promise(resolve => setImmediate(resolve));
  manager.stop(); complete(); await first;
  await manager.tick(); assert.equal(calls.creates, 1); assert.equal(manager.state().config.enabled, false);
});

test("manual browser owns the Profile and defers background creation; network changes require closing", async t => {
  const { manager, calls } = fixture(t);
  await manager.sync(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });
  await manager.open(); await manager.tick(); assert.equal(calls.creates, 0);
  assert.throws(() => manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, networkMode: "system" }));
  await manager.close(); manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, networkMode: "system" });
  assert.equal(manager.state().config.networkMode, "system");
});

test("overdue schedule restarts in the future; no accumulated catch-up bursts", t => {
  const data = initialIcloudData(); data.config.enabled = true; data.status = "idle"; data.accountKey = "test-account"; data.nextRunAt = NOW - 4 * HOUR;
  const { manager } = fixture(t, { data });
  assert.equal(manager.state().nextRunAt, new Date(NOW + 61 * 60_000).toISOString());
});

test("closing the manual Chrome during sync releases ownership after the action finishes", async t => {
  const overrides = {}; const { manager, calls } = fixture(t, overrides);
  await manager.open();
  let release; overrides.onSync = () => new Promise(resolve => { release = resolve; });
  const sync = manager.sync();
  while (!release) await new Promise(resolve => setImmediate(resolve));
  calls.hooks.onClosed();
  await new Promise(resolve => setImmediate(resolve));
  release(); await sync;
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(manager.state().browserOpen, false);
  assert.equal(calls.closes, 1);
});

test("persistent configuration, local notes and pending intent survive reopening SQLite", async t => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "keeper-icloud-"));
  t.after(() => { assert.equal(path.dirname(root), os.tmpdir()); fs.rmSync(root, { recursive: true, force: true }); });
  const filePath = path.join(root, "keeper.db");
  const repo = await openKeeperRepository({ filePath });
  const data = initialIcloudData(); data.config.note = "保留"; data.pendingCreate = { email: "pending@example.com", at: NOW, confirmed: false };
  new SqliteIcloudStore(repo).save(data); repo.close();
  const reopened = await openKeeperRepository({ filePath });
  try { assert.deepEqual(new SqliteIcloudStore(reopened).load(), data); } finally { reopened.close(); }
});

test("IPC rejects invalid settings and empty updates; endpoint matching excludes unrelated sites", () => {
  assertRequestContract({ id: "c", method: "icloud.saveConfig", params: { ...ICLOUD_DEFAULT_CONFIG }, commandId: randomUUID() });
  for (const params of [{ ...ICLOUD_DEFAULT_CONFIG, label: "" }, { ...ICLOUD_DEFAULT_CONFIG, intervalMinutes: 0 },
    { ...ICLOUD_DEFAULT_CONFIG, mode: "invalid" }, { ...ICLOUD_DEFAULT_CONFIG, batchSize: 0 }, { ...ICLOUD_DEFAULT_CONFIG, batchSize: 6 }]) {
    assert.throws(() => assertRequestContract({ id: "c", method: "icloud.saveConfig", params, commandId: randomUUID() }));
  }
  assert.throws(() => assertRequestContract({ id: "c", method: "icloud.updateLocal", params: { ids: ["old"] }, commandId: randomUUID() }));
  assert.equal(hmeEndpoint("https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=123").searchParams.get("dsid"), "123");
  assert.equal(hmeEndpoint("https://p203-maildomainws.icloud.com.cn.evil.test/v2/hme/list?dsid=123"), null);
  assert.equal(classifyIcloudFailure({ body: payload([raw("a", { note: "too many" })]) }), null);
});

test("batch deletion emits operation progress and cancelDelete stops cleanly between items", async t => {
  const progressEvents = [];
  const overrides = {
    managerOptions: {
      onOperationProgress: (id, patch) => progressEvents.push({ id, ...patch }),
    },
  };
  const { manager, remote, calls } = fixture(t, overrides);
  remote.emails.push(...parseIcloudList(payload([raw("second"), raw("third")])));
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true });

  let finishFirst;
  overrides.onDelete = row => {
    if (row.id === "old") return new Promise(resolve => { finishFirst = resolve; });
  };

  const deleting = manager.delete({
    emails: ["absent@example.com", "old@example.com", "second@example.com", "third@example.com"],
    operationId: "op-del-1",
  });
  while (!finishFirst) await new Promise(resolve => setImmediate(resolve));

  const cancellingState = manager.cancelDelete();
  assert.equal(cancellingState.busy, true);
  assert.match(cancellingState.lastMessage, /正在停止批量删除/);
  finishFirst();

  const result = await deleting;
  assert.deepEqual(result, {
    ok: false,
    cancelled: true,
    count: 1,
    skipped: 1,
    total: 4,
    processed: 2,
    remainingEmails: ["second@example.com", "third@example.com"],
  });
  assert.equal(calls.deletes.map(row => row.id).join(","), "old");
  assert.equal(manager.state().status, "idle");
  assert.equal(manager.state().busy, false);
  assert.equal(manager.state().config.enabled, true, "cancelling delete must preserve auto-creation");
  assert.equal(manager.state().emails.length, 2);

  const terminal = progressEvents.at(-1);
  assert.equal(terminal.id, "op-del-1");
  assert.equal(terminal.state, "cancelled");
  assert.equal(terminal.blocksUpdate, false);
  assert.deepEqual(terminal.result.remainingEmails, ["second@example.com", "third@example.com"]);
  assert.ok(progressEvents.some(event => event.stage === "cancelling"));

  // Cancellation state does not leak into a subsequent batch deletion.
  delete overrides.onDelete;
  const next = await manager.delete({ emails: ["second@example.com"], operationId: "op-del-2" });
  assert.deepEqual(next, { ok: true, count: 1, skipped: 0 });
  assert.equal(manager.state().emails.map(row => row.id).join(","), "third");
  assert.equal(progressEvents.at(-1).stage, "complete");
  assert.equal(progressEvents.at(-1).progress, 1);
});

test("cancelDelete during initial sync stops before touching any address", async t => {
  const overrides = {};
  const { manager, calls } = fixture(t, overrides);
  let releaseSync;
  overrides.onSync = () => new Promise(resolve => { releaseSync = resolve; });

  const deleting = manager.delete({ emails: ["old@example.com"], operationId: "op-del-init" });
  while (!releaseSync) await new Promise(resolve => setImmediate(resolve));
  manager.cancelDelete();
  releaseSync();

  const result = await deleting;
  assert.equal(result.cancelled, true);
  assert.equal(result.count, 0);
  assert.deepEqual(result.remainingEmails, ["old@example.com"]);
  assert.equal(calls.deletes.length, 0);
  assert.equal(manager.state().emails.length, 1);
});

test("explicit manual sync clears an absent pendingCreate, records reconciliation and resumes scheduling", async t => {
  const data = initialIcloudData();
  data.accountKey = "test-account";
  data.config = { ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 61 };
  data.status = "uncertain";
  data.pendingCreate = { email: "shoals_worth_0q@icloud.com", at: NOW - HOUR, confirmed: true };
  const { manager, saved, calls } = fixture(t, { data });
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().pendingEmail, "shoals_worth_0q@icloud.com");
  assert.equal(manager.state().nextRunAt, new Date(NOW + 5 * 60_000).toISOString());
  await manager.tick();
  assert.equal(calls.launches.length, 0, "early tick before reconcile time must wait without launching Chrome");

  await manager.sync();
  assert.equal(manager.state().pendingEmail, null);
  assert.equal(saved().pendingCreate, null);
  assert.equal(manager.state().status, "idle");
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 61 * 60_000).toISOString());
  assert.notEqual(manager.timer, null);
  assert.match(manager.state().lastMessage, /云端未找到待核对地址 shoals_worth_0q@icloud\.com/);
  assert.equal(manager.state().history[0].action, "reconcile");
});

test("failed manual sync while pendingCreate exists preserves the actual error reason", async t => {
  const data = initialIcloudData();
  data.accountKey = "test-account";
  data.status = "uncertain";
  data.pendingCreate = { email: "shoals_worth_0q@icloud.com", at: NOW - HOUR, confirmed: true };
  const { manager } = fixture(t, { data, syncError: new IcloudError("auth", "请打开 iCloud 浏览器手动登录，选择保持登录后同步列表") });
  await assert.rejects(manager.sync(), /手动登录/);
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().pendingEmail, "shoals_worth_0q@icloud.com");
  assert.match(manager.state().lastMessage, /请打开 iCloud 浏览器手动登录/);
});

test("repeated transient failures back off without permanently disabling auto-scheduling", async t => {
  const overrides = { syncError: new IcloudError("service", "网络暂时中断") };
  const { manager, clock } = fixture(t, overrides);
  delete overrides.syncError;
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 15 });
  overrides.syncError = new IcloudError("timeout", "打开 iCloud 页面超时");

  for (let i = 1; i <= 5; i++) {
    clock(NOW + i * 2 * HOUR);
    await manager.tick();
    assert.equal(manager.state().config.enabled, true, `failure #${i} must keep automation enabled`);
    assert.equal(manager.state().status, "idle");
    assert.notEqual(manager.state().nextRunAt, null);
    assert.notEqual(manager.timer, null);
  }
});

test("early scheduled tick before cooldownUntil defers to cooldownUntil instead of adding another interval", async t => {
  const timers = new Map();
  const overrides = {
    managerOptions: {
      setTimer: (callback, delay) => { const token = {}; timers.set(token, { callback, delay }); return token; },
      clearTimer: token => timers.delete(token),
    },
  };
  const { manager, clock, calls } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 61 });
  const cooldownAt = NOW + HOUR;
  manager.data.cooldownUntil = cooldownAt;
  manager.data.nextRunAt = cooldownAt;
  manager.data.status = "cooldown";

  // Simulate setTimeout waking 5ms before cooldownUntil.
  clock(cooldownAt - 5);
  await manager.tick();
  assert.equal(calls.launches.length, 1, "must not launch Chrome before cooldown expires");
  assert.equal(manager.state().nextRunAt, new Date(cooldownAt).toISOString());
  assert.equal(manager.state().status, "cooldown");
  assert.equal(timers.get(manager.timer).delay, 1000);
});

test("tick defers when an active browserRun is still closing instead of failing with close error", async t => {
  let activeRuns = [{ accountId: "icloud_primary", browserRunId: "run-1" }];
  const { manager, calls } = fixture(t, {
    managerOptions: {
      browserRuns: { listActive: () => activeRuns },
    },
  });
  activeRuns = [];
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 61 });
  activeRuns = [{ accountId: "icloud_primary", browserRunId: "run-1" }];
  await manager.tick();
  assert.equal(calls.launches.length, 1, "deferred while browserRun is still active");
  assert.equal(manager.state().config.enabled, true);
  assert.equal(manager.state().status, "idle");
  assert.equal(manager.state().nextRunAt, new Date(NOW + 60_000).toISOString());
});

test("reserve response tracks success, marks definite non-5xx rejections, and keeps 5xx uncertain", async () => {
  const browser = new IcloudBrowser({});
  const reserveUrl = new URL("https://maildomainws.icloud.com.cn/v2/hme/reserve");
  const postReq = { method: () => "POST", postDataJSON: () => ({ hme: "cand@example.com" }) };

  browser.submittedCandidate = "cand@example.com";
  await browser.readResponse({ status: () => 200, headers: () => ({}), json: async () => ({ success: true }), request: () => postReq }, reserveUrl, 1);
  assert.equal(browser.reservedCandidate, "cand@example.com");
  assert.equal(browser.failure, null);

  browser.failure = null; browser.reservedCandidate = null;
  await browser.readResponse({ status: () => 400, headers: () => ({}), json: async () => ({ success: false }), request: () => postReq }, reserveUrl, 2);
  assert.equal(browser.failure.kind, "service");
  assert.equal(browser.failure.creationRejected, true);

  browser.failure = null;
  await browser.readResponse({ status: () => 500, headers: () => ({}), json: async () => ({ success: false }), request: () => postReq }, reserveUrl, 3);
  assert.equal(browser.failure.kind, "service");
  assert.equal(browser.failure.creationRejected, undefined, "5xx response must keep creation uncertain");

  browser.failure = null; browser.reservedCandidate = null;
  await browser.readResponse({ status: () => 200, headers: () => ({}), json: async () => ({}), request: () => postReq }, reserveUrl, 4);
  assert.equal(browser.reservedCandidate, null);
  assert.equal(browser.failure.kind, "uncertain");
  assert.equal(classifyIcloudFailure({ status: 200, body: { success: false, error: { errorCode: -41015 } } }, NOW).kind, "rate_limit");
  assert.equal(classifyIcloudFailure({ status: 200, body: { success: false, reason: "RATE_LIMITED" } }, NOW).kind, "rate_limit");
});

test("expired cooldown is cleared on restart and acknowledge preserves enabled scheduling", async t => {
  const data = initialIcloudData();
  data.accountKey = "test-account";
  data.status = "cooldown";
  data.cooldownUntil = NOW - 60_000;
  data.config = { ...ICLOUD_DEFAULT_CONFIG, enabled: true, intervalMinutes: 61 };
  const { manager } = fixture(t, { data });
  assert.equal(manager.state().status, "idle");
  assert.equal(manager.state().cooldownUntil, null);

  manager.data.pendingCreate = { email: "pending@example.com", at: NOW - 10_000, confirmed: false };
  manager.data.status = "uncertain";
  manager.data.nextRunAt = null;
  const afterAck = manager.acknowledge();
  assert.equal(afterAck.pendingEmail, null);
  assert.equal(afterAck.status, "idle");
  assert.equal(afterAck.config.enabled, true);
  assert.equal(afterAck.nextRunAt, new Date(NOW + 61 * 60_000).toISOString());
});

test("transient sync failure while paused keeps scheduling paused until sync succeeds", async t => {
  const overrides = {};
  const { manager } = fixture(t, overrides);
  await manager.sync();
  manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, intervalMinutes: 61 });
  overrides.syncError = new IcloudError("format", "iCloud 列表格式不受支持");
  await assert.rejects(manager.sync(), error => error.kind === "format");
  assert.equal(manager.state().status, "paused");
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);

  for (const error of [new IcloudError("timeout", "打开 iCloud 页面超时"), new IcloudError("rate_limit", "暂时限流", NOW + HOUR)]) {
    overrides.syncError = error;
    await assert.rejects(manager.sync());
    assert.equal(manager.state().status, "paused", "failed sync must not un-pause automation");
    assert.equal(manager.state().nextRunAt, null);
    assert.equal(manager.timer, null);
  }

  delete overrides.syncError;
  await manager.sync();
  assert.equal(manager.state().status, "cooldown");
  assert.equal(manager.state().config.enabled, true);
  assert.notEqual(manager.state().nextRunAt, null);
  assert.notEqual(manager.timer, null);
});

for (const present of [false, true]) {
  test(`scheduled tick automatically reconciles pendingCreate when ${present ? "present" : "absent"} without creating again`, async t => {
    const overrides = { createError: new IcloudError("timeout", "未收到创建响应") };
    const { manager, remote, calls, clock } = fixture(t, overrides);
    await manager.sync();
    manager.saveConfig({ ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 61 });
    await assert.rejects(manager.runNow(), error => error.kind === "timeout");
    assert.equal(calls.creates, 1);
    assert.equal(manager.state().status, "uncertain");
    assert.equal(manager.state().pendingEmail, "new1@example.com");
    const reconcileAt = NOW + 5 * 60_000;
    assert.equal(manager.state().nextRunAt, new Date(reconcileAt).toISOString());
    assert.notEqual(manager.timer, null);

    // Transient sync failure backs off instead of freezing forever.
    overrides.syncError = new IcloudError("timeout", "网络超时");
    clock(reconcileAt);
    await manager.tick();
    assert.equal(calls.creates, 1);
    assert.equal(manager.state().status, "uncertain");
    assert.equal(manager.state().pendingEmail, "new1@example.com");
    const retryAt = reconcileAt + 10 * 60_000;
    assert.equal(manager.state().nextRunAt, new Date(retryAt).toISOString());

    delete overrides.syncError;
    if (present) remote.emails.push(...parseIcloudList(payload([raw("new1", { createTimestamp: NOW })])));
    clock(retryAt);
    await manager.tick();
    assert.equal(calls.creates, 1, "reconcile tick must only sync, never submit another create");
    assert.equal(manager.state().pendingEmail, null);
    assert.equal(manager.state().status, "idle");
    assert.equal(manager.state().config.enabled, true);
    assert.equal(manager.state().nextRunAt, new Date(retryAt + 61 * 60_000).toISOString());
    assert.notEqual(manager.timer, null);
    if (present) {
      assert.equal(manager.state().emails.find(row => row.id === "new1").usage, "unused");
    } else {
      assert.equal(manager.state().history[0].action, "reconcile");
    }
  });
}

test("auto-reconcile stops retrying when background sync hits auth failure", async t => {
  const data = initialIcloudData();
  data.accountKey = "test-account";
  data.config = { ...ICLOUD_DEFAULT_CONFIG, enabled: true, mode: "until_limit", intervalMinutes: 61 };
  data.status = "uncertain";
  data.pendingCreate = { email: "pending@example.com", at: NOW - 10 * 60_000, confirmed: true };
  const overrides = { data, syncError: new IcloudError("auth", "需要手动登录") };
  const { manager, clock } = fixture(t, overrides);
  assert.equal(manager.state().nextRunAt, new Date(NOW + 5 * 60_000).toISOString());
  clock(NOW + 5 * 60_000);
  await manager.tick();
  assert.equal(manager.state().status, "uncertain");
  assert.equal(manager.state().pendingEmail, "pending@example.com");
  assert.equal(manager.state().nextRunAt, null);
  assert.equal(manager.timer, null);
});
