# Doppel

原名 ChatGPT Account Keeper。本地多工具桌面工作台，集成 ChatGPT 多账号管理与后台自动对话、隔离临时窗口、iCloud 隐私邮箱、VPS 自建节点与 DO 节点池编排。每个账号或隔离窗口使用独立的 Google Chrome Profile；应用采用单进程 Rust + Tauri 2 架构，不监听任何管理端口，也不加载任何远端页面内容。

> Windows、Linux x64、macOS Apple Silicon/Intel 均有独立发布门禁。正式安装包仅包含单进程 Tauri 桌面程序、内置 Rust 核心（`keeper-core`）、固定版本的 `mihomo` 代理内核与选择器配置。

## 自建节点使用说明

从「工具 → VPS 自建节点」进入。仅支持使用 systemd 的 Debian 11/12/13 和 Ubuntu 20.04/22.04/24.04，部署需要 root 或 sudo 权限，按向导在云安全组放行 SSH、VLESS 的 TCP 端口和 Hysteria2 的 UDP 端口。首次连接前从云控制台核对 SSH 主机公钥指纹。验机显示的是到 SSH 标识返回的总时间。启用 TUN 时需要可用的物理网卡和内置 mihomo，证书指纹只确认对端身份。

SSH 登录可选择「私钥文件（含 .pem）」，加密私钥需填写口令。已配置 `~/.ssh/config` 的用户可用「本机 SSH 配置」选择主机，或输入别名、IP。向导识别普通 `Host` 条目中的 `HostName`、`User`、`Port` 和 `IdentityFile`，支持 `~/.ssh/` 路径。未指定私钥时依次查找 `id_ed25519`、`id_ecdsa`、`id_rsa`，使用首个存在的文件。此模式不执行外部 SSH 命令，不处理跳板机、`Include`、`Match` 或 ssh-agent。部署前请核对向导显示的目标地址与用户名。

部署会通过 APT 安装依赖、替换 sing-box 服务配置和证书并按需放行 UFW 端口。已有主机可关闭 Swap、BBR 和日志限制。服务端启动或回环检查失败会尝试恢复原配置，已安装的软件及系统优化不会撤销。断网、强制退出或取消后先检查远程服务状态。仅外网复验失败时保留服务与部署凭据，可修正安全组后重新复验。

换机克隆会让两台主机共用密钥。复验通过后在首次导入时选择接管母机，保留原代理 ID 和分组。删除本地记录不会关闭远端服务，请自行管理旧主机和密钥轮换。普通代理配置和导出文件含可用客户端凭据，切勿公开。同步 Clash 会重写 YAML 并备份原文件，请留意注释和格式变化。

## 架构

```text
Doppel（单进程）
  ├─ 桌面界面：app/          Tauri 2 · React · TypeScript（tauri-specta 强类型进程内命令与事件）
  ├─ 业务核心：crates/keeper-core  Rust · SQLite · 调度/队列/槽位 · 薄 CDP 引擎 · 进程树纳管 · IMAP/TOTP · 代理编排
  └─ 外部进程（受进程树纳管）：
       ├─ 本机 Google Chrome（临时窗口可选本机 Edge，页面内执行纯 JS page-scripts）
       └─ 私有 mihomo 代理内核
```

- **单进程托管**：管理端界面与 `KeeperCore` 运行在同一进程内。Tauri 把前端资源编进二进制，经自定义协议加载——**不监听任何管理端口，CSP 不允许任何远端源，且界面层永不直接访问 chatgpt.com**。访问 ChatGPT 是本机真实 Chrome 的职责。
- **托盘常驻**：窗口隐藏到托盘仅执行 `window.hide()`，保留 WebView 与全部未保存编辑草稿；托盘菜单直接由 Rust 核心同步调度状态，后台自动对话、巡检和调度持续运行。
- **进程树纳管**：Windows 宿主在创建受管子进程（Chrome/Edge/`mihomo`）时直接绑定创建时 Job Object（`KILL_ON_JOB_CLOSE`），宿主异常终止时系统内核自动回收整棵子孙进程树与代理内核，避免孤儿进程；macOS/Linux 通过独立进程组（PGID）在有序关闭时完整回收子孙进程。
- **持久化与加密**：SQLite（WAL、外键、v1..v22 兼容迁移）与平台用户数据目录，兼容 0.2.x 既有库和加密字段（`ipc.key` 共享配置根 + HKDF-SHA256 / AES-256-GCM，坏钥或不可读一律 fail-closed 停写并提示恢复）。安装与更新不触碰用户 Profile 与数据库。
- **VPS 自建节点** 支持在自有或获授权的 Debian / Ubuntu 主机上部署 VLESS Reality 和 Hysteria2。可选择 SSH 向导或手动命令，支持复验、离线二维码、七份客户端配置和换机接管。请遵守所在地法规及服务商使用条款。
- **浏览器**：只使用本机真实 Google Chrome（临时窗口可选本机 Edge）。未安装时返回稳定错误 `CHROME_NOT_FOUND` / `EDGE_NOT_FOUND`，不下载或回退自带 Chromium。
- **自更新**：使用 Tauri updater 从公开 GitHub Releases 检查，默认只提醒，安装前在进程内执行排空预检、数据库预更新备份、SQLite WAL checkpoint 与受管进程释放，更新后自动恢复原调度启用状态。Linux 上仅 AppImage 参与应用内更新，deb/rpm 由发行版包管理器升级。

## 当前可用功能

- 账号新增、启用/停用、登录、明确强制重登、状态刷新和立即运行；状态刷新同时检查并区分 Plus 免费试用与 1/2/3 个月半价优惠资格，账号页可按优惠结果筛选。
- 用对应账号 Profile 打开/关闭真实 Google Chrome；在“打开网页”窗口完成登录后，自动同步已验证的邮箱、昵称与会话状态；邮箱尚未识别时显示“邮箱未识别”，可单独筛选。普通“登录”保留现有会话，强制重登需确认清除已保存的登录态。
- 新增账号默认在登录成功后保留 Chrome 窗口，可勾选“登录成功后自动关闭浏览器”。首次登录成功会复用当前页面检查一次优惠资格，不受自动巡检优惠开关影响；勾选自动关闭时会等检查结束后再关闭。
- 自动调度启停、持久化与重启恢复；错过任务每账号最多补跑一次并增加抖动。
- 独立 Profile、账号锁、交互抢占后台 Headless、Chrome 并发槽与错峰启动、WAF/unknown 状态保护、Headless Chrome 身份覆盖与定时缓存清理维护。
- 侧栏按三层组织：工作台（总览、任务）、工具（ChatGPT、临时窗口、iCloud 隐私邮箱、VPS 自建节点、DO 节点池）、底座与系统（代理节点、网络配置、Profile、设置）。ChatGPT 模块内部集成「账号」「账号分组」「会话策略」「运行历史」「配置」五个子标签，并在顶栏集中提供调度启停控制。
- 账号搜索/筛选/编辑/删除（支持保留、归档或永久删除对应 Profile）、分组与代理管理、会话集编辑、Profile 扫描/清理/归档/恢复/永久删除、已删除账号历史、接码邮箱自动重登与核心设置均已直连 `keeper-core`。
- 极早期旧版 JSON 目录（v0.0）用户请先经 `v0.2.21` 导入生成 `keeper.db`，再在首次引导页选择该数据目录无缝沿用。

账号页的「一键巡检」刷新当前筛选结果，「批量巡检」刷新已勾选的账号。巡检弹窗默认让每个账号使用自己的分组节点，也可为本次巡检统一指定节点。会话身份确认后，核心加密保存 `/api/auth/session` 返回的 `accessToken`。可在卡片上查询单个套餐、勾选后批量查询，或使用「一键查套餐」查询当前筛选或全部账号；Chrome 巡检拿到与当前账号匹配的套餐结果时也会自动回填。勾选账号后可复制已有 `accessToken`，每个账号一行。

优惠检查使用当前账号 `/api/auth/session` 返回的 `accessToken`，在页面内携带 `Authorization: Bearer …` 请求 `/backend-api/promo_campaign/check_coupon`，并设置 `is_coupon_from_query_param=true`。半价券标识分别为 `plus-1-month-50-pct-off`、`plus-2-months-50-pct-off`、`plus-3-months-50-pct-off`（1 个月用单数 `month`）。任一期限符合资格都归入现有“半价优惠”标签和筛选；`offline` 不会覆盖上次可信结果，程序会保留上次可信值并标记待复核。

## 临时窗口

“临时窗口”页面独立管理浏览器窗口，支持名称、备注、默认主页、浏览器引擎（Chrome / Edge）和出口节点。直接选择可用的订阅或自定义节点，无需创建账号或分组；前置连接沿用“网络配置”。默认主页为 `https://chatgpt.com/`，也可填写其他 HTTP/HTTPS 网址。

保存后可自动探测出口 IP 和时区；每次打开前再次通过所选节点探测，并在加载主页前应用时区。页面显示出口 IP、IANA 时区及最近探测时间。探测失败可重试，不使用本机时区冒充结果；节点失效时阻止打开，不回退到其他出口。

每个窗口使用数据目录下独立的 `temporary-windows/<窗口 ID>` Profile，支持从本机 Chrome Profile 扫描并批量导入。关闭窗口或重启应用保留 Cookie、登录态和浏览数据；关闭窗口后可执行“清理浏览数据”或软删至回收站（支持恢复与永久清空）。临时窗口同样参与浏览器容量、退出清理和更新阻塞检查。

## iCloud 隐私邮箱

在“iCloud 隐私邮箱”点击“打开 iCloud / 登录”，手动完成 Apple 账号登录和验证；若有“保持登录”或“信任此浏览器”选项，请选择，进入“隐藏邮件地址”后点击“同步列表”。登录态保存在数据目录下独立的 `icloud-profiles/primary` Chrome Profile，不会复用 ChatGPT 账号或其他浏览器的登录态。第一版适配中国大陆 `icloud.com.cn` 页面，并绑定首次成功同步的 Apple 账号；登录不同账号时暂停，防止混合列表和本地使用状态。

在“添加账号”或“申请设置”的“出口节点”中，可为每个 iCloud 账号单独选择订阅节点或自定义节点。登录、同步、手动与自动申请、删除及失败后的核对都使用该账号的节点。跨账号批量删除时，各账号使用各自的出口。节点停用或失效时会提示重新选择，不会自动直连。换绑前请先关闭该账号的 iCloud 浏览器。

选择“直连(不走代理)”会解除节点绑定，由 Chrome 跟随系统网络配置。如果系统启用了代理或 PAC，Chrome 仍可能使用它。申请设置中也可选择“跟随网络配置”或“系统代理”。

支持固定标签、固定云端备注与三种申请模式（**每次 1 个**、**每轮固定数量 1–5 个**、**申请到 iCloud 提示上限**）。提交前落盘 durable intent，丢回包时仅查列表核对且绝不重复提交创建。识别 HTTP 429 与服务端 `-41015` 限额响应并进入冷却，支持单条与批量“停用 → 停用列表 → 永久删除”。

## 导入自定义代理

“代理节点”页面分别显示订阅节点和自定义节点。支持多订阅管理、节点重命名与批量测速；“新增代理”弹窗支持 `IP:PORT:USER:PWD`、`hostname:port@username:password`（及 `\@`）、`http(s)/socks5` URL、`curl` 命令与 Clash YAML 批量识别导入（每次最多 100 条）。认证信息保存在本机代理配置中，不在节点列表或导入错误中回显；代理流量统一经应用托管的 `mihomo` 内核转发。

## 连接与网络排查

- 账号“打开网页”和“临时窗口”使用轻量原生 CDP 会话：仅按需导航与采样，不常驻 `Runtime/Network/Log` 监听，保留独立 Profile、代理、语言/时区及 Cookie。
- “网络配置”页提供直连、系统代理、指定中转三种模式，并展示模式示意图与分组链路预览。网络配置保存前须关闭账号浏览器并等待运行任务结束，保存后下次启动生效。
- 若系统代理软件开启了 TUN / 虚拟网卡模式导致分组节点异常，可先关闭 TUN 对照，或查阅 [mihomo 官方文档](https://wiki.metacubex.one/en/config/inbound/tun/) 了解路由排除规则；应用不会自动修改其他代理软件或系统路由。

## 开发与构建

环境要求：

- Rust 稳定版（含 `rustfmt`、`clippy`）+ 平台 WebView 依赖（Windows 需 MSVC C++ 生成工具与 WebView2；Linux 需 `libwebkit2gtk-4.1-dev`）
- Node.js `24.11.1`（见 `.node-version`，**仅用于前端打包、Vitest 单测与构建脚本，不随安装包分发**）
- 本机 Google Chrome（用于运行真实浏览器集成测试与桌面使用）

前端校验与构建（`app/`）：

```powershell
cd app
npm ci
npm run typecheck
npm test
npm run build
```

Rust Workspace 门禁（仓库根目录）：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p keeper-core --features specta --lib
```

开发态运行桌面客户端：

```powershell
cd app
npm run tauri dev
```

安装包仅自带单进程可执行文件与固定版本的 `mihomo`，用户无需自行安装 Git、Node、npm、.NET 或 Playwright 浏览器。

## 数据目录与隔离运行

默认数据位置：

- Windows 数据：`%LOCALAPPDATA%\GptAccountKeeper\data`
- Windows 配置与引导：`%APPDATA%\GptAccountKeeper\desktop.json`、`bootstrap.json`、`ipc.key`
- Windows 缓存/状态：`%LOCALAPPDATA%\GptAccountKeeper\cache`、`state`
- macOS：`~/Library/Application Support/GptAccountKeeper`
- Linux：`${XDG_DATA_HOME:-~/.local/share}/gpt-account-keeper`

可通过环境变量 `GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT`（数据目录）与 `GPTACCOUNTKEEPER_CONFIG_ROOT`（配置与主密钥目录）隔离运行多份副本或做升级冒烟测试。

## 发行与更新

`.github/workflows/ci.yml` 与 `.github/workflows/windows-release.yml` 负责持续集成与四平台发布：

1. CI 运行前端 `typecheck` / `vitest` / `vite build` 以及四平台（Windows / Linux / macOS ARM64 & x64）Rust `fmt` / `clippy` / `cargo test --workspace`。
2. 发布流程下载固定版本的 `mihomo` 并校验 SHA-256，不再下载或打包 Node.js 或 `.NET`。
3. `stage-release.mjs` 与 `verify-package.mjs` 仅暂存 `bin/mihomo(.exe)`、`config/selectors.json`、`licenses/` 与 `SHA256SUMS`，并显式禁止 `node(.exe)`、`node_modules`、`chrome-launcher`、`Chromium`、`ms-playwright` 与旧 `public/` 页面进入产物。
4. 在四个原生 runner 上执行 `tauri build`，生成 Windows NSIS、两种 macOS DMG/app.tar.gz、Linux AppImage/deb/rpm 以及各自的 updater `.sig`。
5. 生成只含四个目标的 `latest.json`，汇总项目与 `mihomo` 对应源码包及 `SHA256SUMS.release.txt`。

界面品牌名为 `Doppel`。以下底层标识沿用改名前的值，**不要随品牌一起改**，否则老版本原位更新会装到新目录、丢失数据目录或与旧实例并存：

- 安装包 `productName`：`ChatGPT Account Keeper`（决定 NSIS 安装目录与卸载项）
- Bundle ID：`io.github.yang-sanmu.gptaccountkeeper`
- 默认数据目录 `GptAccountKeeper`、环境变量前缀 `GPTACCOUNTKEEPER_*`、`keeper.db`、`ipc.key`
- 单实例互斥量 `Local\GptAccountKeeper.Desktop.*`（改了会让新旧版本同时打开同一个数据库）

更新源是公开的 [GitHub Releases](https://github.com/yang-sanmu/chatgpt-account-keeper/releases)，客户端不含 GitHub Token。详细发布步骤见 [远端发布流程](docs/RELEASE_REMOTE.md)、[本地 Windows 检查流程](docs/RELEASE_LOCAL.md) 与 [N-1 → N 验收](docs/RELEASE_VERIFY.md)。

## 许可证、隐私与源码

Copyright © 2026 yang-sanmu。项目代码以 [GNU Affero General Public License v3.0 only](LICENSE) 发布。通过网络向用户提供修改版程序功能时，AGPL 第 13 条要求向这些用户提供相应版本的完整对应源码。

- [第三方组件与许可证](THIRD_PARTY_NOTICES.md)
- [隐私政策](PRIVACY.md)
- [对应源码与构建信息](SOURCE.md)

这些说明随安装包复制到 `licenses/`。AGPL 不会把第三方组件改成 AGPL；mihomo、Tauri、wry、React 与 Rust crate 各自遵循其上游许可证。Tauri 客户端把前端资源编进二进制并经自定义协议加载，不启动 HTTP 服务器，因此不构成 AGPL 第 13 条所指的“通过网络提供功能”。

本项目是非官方个人项目，与 OpenAI、Google、Apple 或其他服务提供方无隶属、赞助或背书关系。ChatGPT、OpenAI、Google Chrome 与 iCloud 等名称仅用于说明兼容对象。

## 安全与限制

- Profile 包含 Cookie、Local Storage 与登录态，代理配置可能包含订阅 Token/密码，数据库包含加密后的敏感凭据；不要提交、分享或加入普通日志。
- 主密钥文件 `ipc.key` 位于每用户配置目录：Unix 权限为 `0600`，Windows 使用受保护 DACL（移除继承并仅授予当前用户完全控制权限）。主密钥损坏或不可读时应用 fail-closed 停写，不静默覆写原密钥。
- Headless 自动化与按需网页控制通过随机、仅回环的短生命周期 Chrome DevTools Protocol 端口与本机 Chrome 通信；应用本身不监听任何管理端口。
- 登录态只承诺同一机器、同一 OS 用户迁移；DPAPI、Keychain 或密钥环可能使跨用户/跨机器迁移需要重新登录。
- 自动化访问 ChatGPT / iCloud 网页端可能违反服务条款并带来账号限制风险。本项目仅供个人学习与技术研究，使用风险自负。
