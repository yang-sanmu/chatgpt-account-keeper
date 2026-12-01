import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { fileURLToPath } from "node:url";
import YAML from "yaml";
import { spawnSync } from "node:child_process";
import { verifyPlatformSigning } from "../scripts/verify-platform-signing.mjs";

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const releaseSource = fs.readFileSync(
  path.join(repositoryRoot, ".github", "workflows", "windows-release.yml"),
  "utf8",
);
const release = YAML.parse(releaseSource);

for (const version of ['0.2.14', '0.2.15', '0.2.16', '0.2.17', '0.2.18', '0.2.19', '0.2.20', '0.2.21']) {
  test(`v${version} direct publication is version scoped, skips Windows signing and retains updater validation`, () => {
    const input = `publish_v${version.replaceAll('.', '_')}`;
    assert.equal(release.on.workflow_dispatch.inputs[input].default, false);
    const request = release.jobs.gate.steps.find(step => step.name === `Validate the authorized v${version} publication`);
    assert.ok(request.run.includes(`test "$VERSION" = '${version}'`));
    assert.match(request.run, /n_minus_one_verified/);
    const windows = release.jobs.build.steps.find(step => step.name === 'Configure Windows Authenticode signing');
    assert.ok(windows.run.includes(input));
    const updater = release.jobs.gate.steps.find(step => step.name === 'Validate release notes and updater signing configuration');
    assert.equal(updater.if, undefined);
    assert.match(updater.run, /TAURI_SIGNING_PRIVATE_KEY is required/);
    const create = release.jobs.aggregate.steps.find(step => step.name === 'Create the single GitHub Draft or one-time public Release');
    assert.ok(create.if.includes(input));
    assert.match(create.run, new RegExp(`${input}.*then\\n\\s+release_visibility=\\(--latest\\)`));
    assert.ok(release.jobs.aggregate.steps.some(step => step.name === `Confirm unsigned Windows asset for v${version}`));
  });
}

test('v0.2.13 direct publication is version scoped, skips Windows signing and retains updater validation', () => {
  assert.equal(release.on.workflow_dispatch.inputs.publish_v0_2_13.default, false);
  const request = release.jobs.gate.steps.find(step => step.name === 'Validate the authorized v0.2.13 publication');
  assert.match(request.run, /test "\$VERSION" = '0\.2\.13'/);
  assert.match(request.run, /n_minus_one_verified/);
  const windows = release.jobs.build.steps.find(step => step.name === 'Configure Windows Authenticode signing');
  assert.match(windows.run, /publish_v0_2_13/);
  const updater = release.jobs.gate.steps.find(step => step.name === 'Validate release notes and updater signing configuration');
  assert.equal(updater.if, undefined);
  assert.match(updater.run, /TAURI_SIGNING_PRIVATE_KEY is required/);
  const create = release.jobs.aggregate.steps.find(step => step.name === 'Create the single GitHub Draft or one-time public Release');
  assert.match(create.if, /publish_v0_2_13/);
  assert.match(create.run, /publish_v0_2_13.*then\n\s+release_visibility=\(--latest\)/);
  assert.ok(release.jobs.aggregate.steps.some(step => step.name === 'Confirm unsigned Windows asset for v0.2.13'));
});
const ci = YAML.parse(fs.readFileSync(path.join(repositoryRoot, ".github", "workflows", "ci.yml"), "utf8"));
const publishScript = fs.readFileSync(
  path.join(repositoryRoot, "scripts", "publish-windows-release.ps1"),
  "utf8",
);
const localBuildScript = fs.readFileSync(
  path.join(repositoryRoot, "scripts", "build-local-release.ps1"),
  "utf8",
);

test("release workflow builds the four Tauri targets and aggregates once", () => {
  assert.equal(release.name, "Cross-platform Tauri release candidate");
  assert.deepEqual(Object.keys(release.jobs), ["gate", "build", "aggregate"]);
  const matrix = release.jobs.build.strategy.matrix.include;
  assert.deepEqual(matrix.map((entry) => entry.rid).sort(), [
    "linux-x64",
    "osx-arm64",
    "osx-x64",
    "win-x64",
  ]);
  assert.equal(matrix.find((entry) => entry.rid === "linux-x64").runner, "ubuntu-22.04");
  assert.deepEqual(release.jobs.aggregate.needs, ["gate", "build"]);
  assert.equal(release.on.workflow_dispatch.inputs.release_notes.required, true);
});

test("CI has one Tauri cargo gate and keeps the four-platform Node matrix", () => {
  assert.deepEqual(Object.keys(ci.jobs), ["tauri-client", "agent-tests"]);
  const tauriCommands = ci.jobs["tauri-client"].steps.map((step) => step.run ?? "").join("\n");
  assert.match(tauriCommands, /cargo fmt/);
  assert.match(tauriCommands, /cargo clippy/);
  assert.match(tauriCommands, /cargo test/);
  assert.deepEqual(
    ci.jobs["agent-tests"].strategy.matrix.include.map((entry) => entry.rid).sort(),
    ["linux-x64", "osx-arm64", "osx-x64", "win-x64"],
  );
  assert.equal(JSON.stringify(ci).includes("NativeAOT"), false);
});

test("Windows publishes the Chrome broker before staging and smoking the Agent", () => {
  const steps = release.jobs.build.steps;
  const broker = steps.findIndex((step) => step.name === "Publish chrome-launcher broker");
  const stage = steps.findIndex(
    (step) => step.name === "Stage Tauri resources, generate Agent SBOM and smoke the private Agent",
  );
  assert.ok(broker >= 0 && broker < stage);
  assert.match(steps[stage].run, /--chrome-launcher artifacts\/chrome-launcher\/chrome-launcher\.exe/);
  assert.match(steps[stage].run, /smoke-staged-agent\.mjs/);
  assert.match(steps[stage].run, /npm sbom/);
});

test("release pipeline uses Tauri updater signatures and contains no VeloPack build path", () => {
  assert.match(releaseSource, /TAURI_SIGNING_PRIVATE_KEY/);
  assert.match(releaseSource, /TAURI_SIGNING_PRIVATE_KEY_PASSWORD is required/);
  assert.match(releaseSource, /tauri:build:release/);
  assert.match(releaseSource, /collect-tauri-artifacts\.mjs/);
  assert.match(releaseSource, /write-latest-json\.mjs/);
  assert.doesNotMatch(releaseSource, /vpk pack|NativeAOT|dotnet publish desktop/i);
  assert.equal((releaseSource.match(/gh release create/g) ?? []).length, 1);
});

test("normal Draft retains N-1 and updater gates while Windows Authenticode is optional", t => {
  assert.match(releaseSource, /n_minus_one_verified/);
  const gate = release.jobs.aggregate.steps.find(step => step.name === "Require human and platform signing gates before Draft");
  assert.match(gate.run, /verify-platform-signing\.mjs artifacts\/assets/);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "keeper-signing-gate-"));
  t.after(() => { assert.equal(path.dirname(root), os.tmpdir()); fs.rmSync(root, { recursive: true, force: true }); });
  for (const rid of ["osx-arm64", "osx-x64", "linux-x64"]) fs.writeFileSync(path.join(root, `SIGNED-${rid}.txt`), "verified");
  assert.throws(() => verifyPlatformSigning(root), /Windows/);
  fs.writeFileSync(path.join(root, "UNSIGNED-win-x64.txt"), "not configured");
  assert.doesNotThrow(() => verifyPlatformSigning(root));
  for (const rid of ["osx-arm64", "osx-x64", "linux-x64"]) {
    const marker = path.join(root, `UNSIGNED-${rid}.txt`);
    fs.writeFileSync(marker, "not signed"); assert.throws(() => verifyPlatformSigning(root), new RegExp(rid)); fs.unlinkSync(marker);
    fs.writeFileSync(path.join(root, `SIGNED-${rid}.txt`), "");
    assert.throws(() => verifyPlatformSigning(root), new RegExp(rid));
    fs.writeFileSync(path.join(root, `SIGNED-${rid}.txt`), "verified");
  }
  assert.match(releaseSource, /xcrun stapler validate/);
  assert.match(releaseSource, /Get-AuthenticodeSignature/);
  assert.match(releaseSource, /"\$minisign_bin" -V/);
});

test("the unsigned public-release exception is locked to v0.2.11", () => {
  const inputs = release.on.workflow_dispatch.inputs;
  const requestGate = release.jobs.gate.steps.find(
    (step) => step.name === "Validate the one-time unsigned v0.2.11 request",
  );
  const markerGate = release.jobs.aggregate.steps.find(
    (step) => step.name === "Require explicit unsigned markers for the one-time v0.2.11 release",
  );
  const createRelease = release.jobs.aggregate.steps.find(
    (step) => step.name === "Create the single GitHub Draft or one-time public Release",
  );

  assert.equal(inputs.publish_unsigned_v0_2_11.default, false);
  assert.match(requestGate.run, /VERSION" != '0\.2\.11'/);
  assert.match(requestGate.run, /publish_draft/);
  assert.match(requestGate.run, /n_minus_one_verified/);
  assert.match(markerGate.run, /UNSIGNED-\$rid\.txt/);
  assert.match(createRelease.if, /publish_unsigned_v0_2_11/);
  assert.match(createRelease.run, /release_visibility=\(--latest\)/);
  assert.match(releaseSource, /TAURI_SIGNING_PRIVATE_KEY is required/);

  assert.match(publishScript, /\[switch\] \$PublishUnsignedV0211/);
  assert.match(publishScript, /Version -ne '0\.2\.11'/);
  assert.match(publishScript, /publish_unsigned_v0_2_11=/);
});

test("unsigned release rejects other versions and conflicting attestations before dispatch", {
  skip: process.platform !== "win32",
}, () => {
  const psBin = spawnSync("where.exe", ["pwsh"]).status === 0 ? "pwsh" : "powershell";
  for (const [args, expected] of [
    [["-Version", "0.2.10", "-Mode", "Release"], /restricted to version 0\.2\.11/],
    [["-Version", "0.2.12", "-Mode", "Release"], /restricted to version 0\.2\.11/],
    [["-Version", "0.2.11", "-Mode", "Candidate"], /only valid with -Mode Release/],
    [["-Version", "0.2.11", "-Mode", "Release", "-NMinusOneVerified"], /cannot be combined/],
  ]) {
    const result = spawnSync(psBin, [
      "-NoProfile", "-NonInteractive", "-File",
      path.join(repositoryRoot, "scripts", "publish-windows-release.ps1"),
      "-PublishUnsignedV0211", ...args,
    ], { encoding: "utf8", timeout: 30_000 });
    assert.equal(result.error, undefined);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, expected);
  }
});

test("v0.2.12 explicitly skips platform signing and local verification while retaining updater gates", () => {
  const requestGate = release.jobs.gate.steps.find(step => step.name === "Validate the one-time unsigned v0.2.12 request");
  assert.equal(release.on.workflow_dispatch.inputs.publish_unsigned_v0_2_12.default, false);
  assert.match(requestGate.run, /VERSION" != '0\.2\.12'/);
  assert.match(requestGate.run, /publish_draft/);
  assert.match(requestGate.run, /n_minus_one_verified/);
  assert.match(requestGate.run, /publish_unsigned_v0_2_11/);
  const updaterGate = release.jobs.gate.steps.find(step => step.name === "Validate release notes and updater signing configuration");
  assert.equal(updaterGate.if, undefined);
  assert.match(updaterGate.run, /TAURI_SIGNING_PRIVATE_KEY_PASSWORD is required/);
  for (const name of ["Configure Windows Authenticode signing", "Configure Apple signing and notarization", "Detect and apply Linux Minisign"]) {
    const signing = release.jobs.build.steps.find(step => step.name === name);
    assert.match(signing.run, /publish_unsigned_v0_2_12/);
    assert.ok(signing.run.indexOf('exit 0') < signing.run.indexOf(name.includes("Windows") ? '$hasCertificate' : 'values=('));
  }
  const markers = release.jobs.aggregate.steps.find(step => step.name === "Require explicit unsigned markers for the one-time v0.2.12 release");
  assert.match(markers.run, /test "\$VERSION" = '0\.2\.12'/);
  assert.match(markers.run, /UNSIGNED-\$rid\.txt/);
  const create = release.jobs.aggregate.steps.find(step => step.name === "Create the single GitHub Draft or one-time public Release");
  assert.match(create.if, /publish_unsigned_v0_2_12/);
  assert.match(create.run, /release_visibility=\(--latest\)/);
  assert.match(publishScript, /publish_unsigned_v0_2_12=/);
});

test("v0.2.12 direct publication rejects invalid versions and mode combinations before dispatch", {
  skip: process.platform !== "win32",
}, () => {
  const psBin = spawnSync("where.exe", ["pwsh"]).status === 0 ? "pwsh" : "powershell";
  for (const [args, expected] of [
    [["-Version", "0.2.11", "-Mode", "Release"], /restricted to version 0\.2\.12/],
    [["-Version", "0.2.13", "-Mode", "Release"], /restricted to version 0\.2\.12/],
    [["-Version", "0.2.12", "-Mode", "Candidate"], /only valid with -Mode Release/],
    [["-Version", "0.2.12", "-Mode", "Release", "-NMinusOneVerified"], /cannot be combined/],
  ]) {
    const result = spawnSync(psBin, ["-NoProfile", "-NonInteractive", "-File",
      path.join(repositoryRoot, "scripts", "publish-windows-release.ps1"), "-PublishUnsignedV0212", ...args,
    ], { encoding: "utf8", timeout: 30_000 });
    assert.equal(result.error, undefined); assert.notEqual(result.status, 0); assert.match(result.stderr, expected);
  }
});

test("Linux only installs the pinned Minisign tool when signing is configured", () => {
  const steps = release.jobs.build.steps;
  const prerequisites = steps.find((step) => step.name === "Install Linux Tauri bundler prerequisites");
  const signing = steps.find((step) => step.name === "Detect and apply Linux Minisign");
  assert.doesNotMatch(prerequisites.run, /\bminisign\b/i);
  assert.ok(signing.run.indexOf("minisign_version=0.12") > signing.run.indexOf('if [[ "$configured" -eq 0 ]]'));
  assert.match(signing.run, /9a599b48ba6eb7b1e80f12f36b94ceca7c00b7a5173c95c3efc88d9822957e73/);
  assert.match(signing.run, /sha256sum --check/);
});

test("unsigned Apple candidates do not expose empty certificate variables to the bundler", () => {
  const apple = release.jobs.build.steps.find(
    (step) => step.name === "Configure Apple signing and notarization",
  );
  assert.equal(release.jobs.build.env.APPLE_CERTIFICATE, undefined);
  assert.equal(apple.env.MACOS_APP_CERTIFICATE_BASE64, "${{ secrets.MACOS_APP_CERTIFICATE_BASE64 }}");
  assert.match(apple.run, /APPLE_CERTIFICATE=\$MACOS_APP_CERTIFICATE_BASE64/);
  assert.match(apple.run, /APPLE_SIGNING_IDENTITY=-/);
});

test("aggregate filenames delimit the Bash version variable before suffixes", () => {
  const aggregateCommands = release.jobs.aggregate.steps.map((step) => step.run ?? "").join("\n");
  assert.doesNotMatch(aggregateCommands, /\$VERSION_/);
  assert.match(aggregateCommands, /ChatGPT-Account-Keeper_\$\{VERSION\}_windows_x86_64-setup\.exe/);
});

test("local dispatcher downloads the Tauri aggregate and requires updater attestation to publish", () => {
  assert.match(publishScript, /ChatGPT-Account-Keeper-all-\$Version/);
  assert.match(publishScript, /PublishDraft requires -UpdaterVerified/);
  assert.match(publishScript, /-Mode PublishDraft -UpdaterVerified/);
  assert.match(localBuildScript, /TAURI_SIGNING_PRIVATE_KEY_PASSWORD is required/);
  assert.match(publishScript, /UploadDraft is no longer supported/);
  assert.doesNotMatch(publishScript, /AllowExistingTag/);
  assert.match(publishScript, /latest\.json/);
  assert.doesNotMatch(publishScript, /full\.nupkg|releases\.win\.json|GptAccountKeeper\.Desktop-all/);
});
