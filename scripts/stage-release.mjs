#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { spawnSync } from "node:child_process";
import { parseArgs } from "node:util";
import { fileURLToPath } from "node:url";

const scriptDirectory = path.dirname(fileURLToPath(import.meta.url));
const repositoryRoot = path.resolve(scriptDirectory, "..");
const supportedRids = new Set(["win-x64", "linux-x64", "osx-arm64", "osx-x64"]);

export function stageRelease({
  version,
  rid,
  mihomoExecutable,
  mihomoLicense,
  outputDirectory,
  verify = true,
} = {}) {
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version ?? "")) {
    throw new Error(`Invalid release version: ${version ?? ""}`);
  }
  if (!supportedRids.has(rid)) throw new Error(`Unsupported release RID: ${rid}`);

  const mihomoFile = requireFile(mihomoExecutable, "mihomo executable");
  const mihomoLicenseFile = requireFile(mihomoLicense, "mihomo license");
  const outputRoot = path.resolve(outputDirectory ?? "");
  if (!outputDirectory) throw new Error("Output directory is required");
  if (fs.existsSync(outputRoot) && fs.readdirSync(outputRoot).length > 0) {
    throw new Error(`Release stage must be a new or empty directory: ${outputRoot}`);
  }

  fs.mkdirSync(outputRoot, { recursive: true });
  // outputRoot maps directly to Tauri's $RESOURCE root:
  //   bin/mihomo(.exe), config/selectors.json, licenses/*, SHA256SUMS
  const binRoot = path.join(outputRoot, "bin");
  const configRoot = path.join(outputRoot, "config");
  const licenseRoot = path.join(outputRoot, "licenses");
  for (const directory of [binRoot, configRoot, licenseRoot]) {
    fs.mkdirSync(directory, { recursive: true });
  }

  const windows = rid === "win-x64";
  const stagedMihomo = path.join(binRoot, windows ? "mihomo.exe" : "mihomo");
  copyFile(mihomoFile, stagedMihomo);
  if (!windows) {
    fs.chmodSync(stagedMihomo, 0o755);
  }

  copyFile(
    path.join(repositoryRoot, "config", "selectors.json"),
    path.join(configRoot, "selectors.json"),
  );
  copyFile(mihomoLicenseFile, path.join(licenseRoot, "mihomo-GPL-3.0.txt"));
  copyFile(
    path.join(repositoryRoot, "build", "runtime-versions.json"),
    path.join(licenseRoot, "runtime-versions.json"),
  );
  for (const document of ["LICENSE", "THIRD_PARTY_NOTICES.md", "PRIVACY.md", "SOURCE.md"]) {
    copyFile(path.join(repositoryRoot, document), path.join(licenseRoot, document));
  }

  if (verify) {
    run(process.execPath, [
      path.join(scriptDirectory, "verify-package.mjs"),
      outputRoot,
      version,
      rid,
    ]);
  }
  return outputRoot;
}

function requireFile(value, label) {
  const resolved = path.resolve(value ?? "");
  if (!value || !fs.existsSync(resolved) || !fs.statSync(resolved).isFile()) {
    throw new Error(`${label} does not exist: ${resolved}`);
  }
  return resolved;
}

function copyFile(source, destination) {
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.copyFileSync(source, destination);
  fs.chmodSync(destination, fs.statSync(source).mode & 0o777);
}

function run(command, args, env = process.env) {
  const result = spawnSync(command, args, {
    cwd: repositoryRoot,
    env,
    stdio: "inherit",
    windowsHide: true,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} failed with exit code ${result.status}`);
  }
}

function main() {
  const { values } = parseArgs({
    strict: true,
    options: {
      version: { type: "string" },
      rid: { type: "string" },
      mihomo: { type: "string" },
      "mihomo-license": { type: "string" },
      output: { type: "string" },
    },
  });
  stageRelease({
    version: values.version,
    rid: values.rid,
    mihomoExecutable: values.mihomo,
    mihomoLicense: values["mihomo-license"],
    outputDirectory: values.output,
  });
}

if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url))) {
  main();
}
