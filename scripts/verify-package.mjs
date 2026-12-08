#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";

const root = path.resolve(process.argv[2] ?? "");
const expectedVersion = process.argv[3] ?? null;
const expectedRid = process.argv[4] ?? null;
const supportedRids = new Set(["win-x64", "linux-x64", "osx-arm64", "osx-x64"]);

if (!process.argv[2] || !fs.existsSync(root) || !fs.statSync(root).isDirectory()) {
  console.error("usage: node scripts/verify-package.mjs <staged-package-dir> [version] [rid]");
  process.exit(2);
}
if (expectedRid && !supportedRids.has(expectedRid)) {
  console.error(`Unsupported release RID: ${expectedRid}`);
  process.exit(2);
}

const forbidden = [
  /(^|\/)\.local-browsers(\/|$)/i,
  /(^|\/)ms-playwright(\/|$)/i,
  /(^|\/)(?:chromium|chrome|chromium_headless_shell|firefox|webkit)(?:-\d+|\.exe)?(\/|$)/i,
  /(^|\/)chrome-(?:win|linux|mac)(\/|$)/i,
  /(^|\/)public\/(?:index\.html|app\.js|style\.css)$/i,
  /(^|\/)node_modules(\/|$)/i,
  /(^|\/)node(?:\.exe)?$/i,
  /(^|\/)chrome-launcher(?:\.exe)?$/i,
  /^agent(\/|$)/i,
  /^GptAccountKeeper\.Desktop(?:\.exe)?$/i,
  /\.pdb$/i,
];

const files = [];
function walk(directory) {
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    const absolute = path.join(directory, entry.name);
    if (entry.isDirectory()) walk(absolute);
    else if (entry.isFile()) files.push(absolute);
  }
}
walk(root);

const relativeFiles = files
  .map((file) => path.relative(root, file).split(path.sep).join("/"))
  .filter((file) => file !== "SHA256SUMS");

const violations = relativeFiles.filter((file) =>
  forbidden.some((pattern) => pattern.test(file))
);
if (violations.length) {
  console.error("Release package contains forbidden legacy/browser/development assets:");
  for (const violation of violations) console.error(`  - ${violation}`);
  process.exit(1);
}

const requiredPatterns = [
  /^bin\/mihomo(?:\.exe)?$/i,
  /^config\/selectors\.json$/i,
  /^licenses\/mihomo-GPL-3\.0\.txt$/i,
  /^licenses\/runtime-versions\.json$/i,
  /^licenses\/LICENSE$/i,
  /^licenses\/THIRD_PARTY_NOTICES\.md$/i,
  /^licenses\/PRIVACY\.md$/i,
  /^licenses\/SOURCE\.md$/i,
];
const missing = requiredPatterns.filter((pattern) =>
  !relativeFiles.some((file) => pattern.test(file))
);
if (missing.length) {
  console.error("Release package is missing required single-process runtime/licensing assets:");
  for (const pattern of missing) console.error(`  - ${pattern}`);
  process.exit(1);
}

const allowedFiles = new Set([
  "config/selectors.json",
  "licenses/mihomo-GPL-3.0.txt",
  "licenses/runtime-versions.json",
  "licenses/LICENSE",
  "licenses/THIRD_PARTY_NOTICES.md",
  "licenses/PRIVACY.md",
  "licenses/SOURCE.md",
]);
if (expectedRid) {
  allowedFiles.add(expectedRid === "win-x64" ? "bin/mihomo.exe" : "bin/mihomo");
} else {
  allowedFiles.add("bin/mihomo.exe");
  allowedFiles.add("bin/mihomo");
}
const unexpected = relativeFiles.filter((file) => !allowedFiles.has(file));
if (unexpected.length) {
  console.error("Release package contains unexpected files outside the single-process allowlist:");
  for (const file of unexpected) console.error(`  - ${file}`);
  process.exit(1);
}

const selectors = JSON.parse(fs.readFileSync(path.join(root, "config", "selectors.json"), "utf8"));
if (!selectors || typeof selectors !== "object" || typeof selectors.url !== "string" || !selectors.url.trim()) {
  console.error("Staged config/selectors.json is missing a valid url field.");
  process.exit(1);
}

const runtimeManifest = JSON.parse(
  fs.readFileSync(path.join(root, "licenses", "runtime-versions.json"), "utf8"),
);
if (runtimeManifest.node || runtimeManifest.playwrightCore) {
  console.error("runtime-versions.json must not declare legacy Node or playwrightCore runtimes.");
  process.exit(1);
}

if (expectedRid) {
  const windows = expectedRid === "win-x64";
  const mihomoRelative = windows ? "bin/mihomo.exe" : "bin/mihomo";
  if (!relativeFiles.includes(mihomoRelative)) {
    console.error(`Release package does not match ${expectedRid}: missing ${mihomoRelative}`);
    process.exit(1);
  }
  if (!windows && process.platform !== "win32") {
    const mode = fs.statSync(path.join(root, ...mihomoRelative.split("/"))).mode;
    if ((mode & 0o111) === 0) {
      console.error(`Release package contains non-executable ${expectedRid} binary: ${mihomoRelative}`);
      process.exit(1);
    }
  }
  if (!runtimeManifest.mihomo?.runtimes?.[expectedRid]) {
    console.error(`runtime-versions.json does not pin mihomo for ${expectedRid}.`);
    process.exit(1);
  }
}

if (expectedVersion && !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(expectedVersion)) {
  console.error(`Invalid release version: ${expectedVersion}`);
  process.exit(1);
}

const manifest = relativeFiles
  .sort((a, b) => a.localeCompare(b))
  .map((relative) => {
    const absolute = path.join(root, ...relative.split("/"));
    const hash = crypto.createHash("sha256").update(fs.readFileSync(absolute)).digest("hex");
    return `${hash}  ${relative}`;
  })
  .join("\n");

fs.writeFileSync(path.join(root, "SHA256SUMS"), `${manifest}\n`, "utf8");
console.log(
  `Verified ${relativeFiles.length} single-process resource files; no Node/node_modules/chrome-launcher/Chromium/web-panel assets found.`,
);
