# 本地 Windows Tauri 检查流程

本地脚本只构建 Windows x64 NSIS 检查包，不上传 Release，也不能替代 macOS/Linux
原生构建、签名、公证和真机更新验收。

## 准备

- Node.js：仅用于构建前端 Vite 资产与运行发布校验脚本，版本见 `.node-version`（不随包分发）
- Rust stable 与 MSVC C++ 工具链
- Git
- 已生成的生产 Tauri updater 私钥

在当前 PowerShell 会话中设置私钥和密码。私钥可以给出离线文件路径或文件内容；生产密钥
必须加密，脚本会在任一变量缺失时停止。

~~~powershell
$env:TAURI_SIGNING_PRIVATE_KEY = 'D:\offline-backup\gpt-account-keeper-updater.key'
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = '<password>'
~~~

`app/src-tauri/tauri.conf.json` 中还必须已经内联对应公钥。脚本会拒绝 M5 占位符。

## 构建

六处版本（`app/package.json`、`app/package-lock.json` 两处、`app/src-tauri/tauri.conf.json`、`app/src-tauri/Cargo.toml`、`crates/keeper-core/Cargo.toml`）一致后运行：

~~~powershell
.\scripts\build-local-release.ps1 -Version 0.3.0
~~~

脚本执行：

1. 检查工作树与六处版本一致性。
2. 安装 `app/` 前端依赖（`npm ci --prefix app --ignore-scripts`）。
3. 默认运行前端 `typecheck` / `vitest` / `vite build` 与 Rust `fmt` / `clippy` / `cargo test --workspace` 门禁。
4. 下载固定版本 `mihomo` 并校验 SHA-256。
5. 生成单进程 `release-resources`（`mihomo`、`config/selectors.json`、`licenses/` 与 `SHA256SUMS`）。
6. 运行 `verify-package.mjs` 强制按 RID 白名单校验资源，拒绝 Node、Chromium/Chrome、`.NET`、`public/index.html` 与调试符号混入。
7. 使用 Tauri 生成 NSIS 与 updater `.sig`，再按稳定文件名收集。

输出目录为 `artifacts\local-tauri-win-x64-<版本>`。

常用开关：

| 开关 | 用途 |
| --- | --- |
| -SkipTests | 仅在同一 commit 已经跑过全部测试时重打检查包 |
| -AllowDirty | 允许脏工作树；产物只可丢弃性检查 |

本地包会带 Tauri updater 签名，但不会做 Authenticode，因此目录中包含
UNSIGNED-win-x64.txt。Windows Authenticode 已改为可选，但本地单平台产物仍不能代替远端
四平台 Draft 门禁。SmartScreen 可能显示未知发布者提示。

原签名凭据仅在 GitHub Actions 时，可以仅为本地检查使用临时 Tauri config overlay，设置
`bundle.createUpdaterArtifacts: false`。此类包必须标记为 inspection-only，不生成 `.sig` 或
`latest.json`，不能使用正式资产收集/发布流程，也不能更换生产更新公钥。默认本地脚本仍要求
原更新签名凭据，不会因凭据缺失自动降级。0.2.12 的检查记录见 [普通模式收尾](ORDINARY_MODE_RELEASE_0_2_12.md)。

正式发布始终使用 RELEASE_REMOTE.md。publish-windows-release.ps1 的 UploadDraft 模式
会明确拒绝本地单平台上传。
