# 单进程架构重构蓝图（Tauri 2 + `keeper-core` Rust + Web UI + Chrome 内纯 JS 脚本）

> 本文是本项目从「Tauri 管理端 + Named Pipe/UDS IPC v1 + 私有 Node 24 Agent + C# `chrome-launcher`」演进为**单进程架构**的权威设计规格与不可变约束文档（已与多轮评审达成共识）。  
> 分阶段施工计划、验收门禁与跨窗口交接清单见配套文档：[docs/SINGLE_PROCESS_ROADMAP.md](./SINGLE_PROCESS_ROADMAP.md)。

---

## 0. 已锁定前提与核心红线

1. **单进程是硬要求**：合并自有代码进程（`Tauri Rust` + `Node Agent` + `chrome-launcher`），**彻底移除 Named Pipe / Unix Domain Socket IPC v1、私有 Node 24 运行时与 `playwright-core`**。
2. **不追求“全 Rust”，按运行位置做三层语言分工**：
   - **桌面 UI**：保留现有 `app/src/`（React 19 + TypeScript + Zustand + Tailwind/Radix），沿用 `app/src/ipc/bridge.ts` 收口，业务页面尽量零重写；
   - **目标网页适配**：ChatGPT / iCloud 的 DOM 探测与页面内接口调用抽离为**纯浏览器内 JS 脚本**（跑在真实 Chrome 渲染进程中，无 Node / Playwright 依赖）；
   - **宿主核心**：所有数据、加密、网络/mihomo、代理、调度、队列、Profile、IMAP/TOTP、Chrome 进程树纳管与原生薄 CDP 客户端收敛到独立 Rust crate `crates/keeper-core`。
3. **彻底告别 C# / .NET**：删除已废弃的 `desktop/`（Avalonia）、`tools/network-isolation/`（WFP 实验工具），并在切换完成后删除 `tools/chrome-launcher/` 与 CI 中的 `.NET 10 SDK` 依赖。
4. **两条架构红线**：
   - **严禁 Node 与 Rust 同时读写同一份生产库**，也禁止“Rust 管业务 + Node 留着只跑 Playwright”的长期混合态；开发期验证一律使用**旧库副本**；
   - **禁止把业务核心直接塞进 `app/src-tauri`**（必须解耦为纯 Rust 库 `crates/keeper-core`，保证全部单元/集成测试可脱离 GUI 独立运行）。
5. **外部黑盒仅留 2 类**：`mihomo`（Go 代理内核）与本机真实 `Google Chrome`（永不下载或回退到自带 Chromium；仅「临时窗口」手动模式允许显式选用本机 `Microsoft Edge`，缺失时返回 `EDGE_NOT_FOUND`）。

---

## 1. 目标架构与仓库目录蓝图

### 1.1 运行时架构

```text
┌─────────────────────────────────────────────────────────────────────────┐
│  keeper-app（单进程：Tauri 2 + Rust + 系统 WebView）                      │
│                                                                         │
│  ┌───────────────────────────────────────────────────────────────────┐  │
│  │  前端 UI：app/src/（React 19 + TypeScript + Zustand）              │  │
│  │  编译进二进制，自定义协议加载，不监听端口，CSP 禁远端源             │  │
│  └──────────────────────────┬────────────────────────────────────────┘  │
│                             │ Tauri invoke / app.emit（进程内直连）      │
│                             │ tauri-specta 仅放壳层，自动导出 TS 绑定    │
│  ┌──────────────────────────▼────────────────────────────────────────┐  │
│  │  桌面薄壳：app/src-tauri/（窗口 / 托盘 hide / 单实例 / 自更新）     │  │
│  └──────────────────────────┬────────────────────────────────────────┘  │
│                             │ Rust 内存直调（Arc<KeeperCore>）           │
│  ┌──────────────────────────▼────────────────────────────────────────┐  │
│  │  业务核心：crates/keeper-core/（纯 Rust，可选 feature = "specta"）  │  │
│  │  ├─ storage/     SQLite v1..v19 (rusqlite) · sealedBox 加密        │  │
│  │  ├─ process/     Windows Job Object (独持句柄) · POSIX PGID        │  │
│  │  ├─ network/     mihomo (yaml-rust2) · 代理/订阅 · Geo · 测速       │  │
│  │  ├─ mail/        IMAP · OTP 解析 · TOTP · reqwest 查套餐            │  │
│  │  ├─ cdp/         自研薄 CDP 客户端 (tokio-tungstenite) · UA-CH屏障  │  │
│  │  ├─ browser/     BrowserRun · 手动/临时窗口 · 登录 · 对话 · iCloud  │  │
│  │  ├─ runtime/     调度器 · 后台队列 · 账号锁 · Operations            │  │
│  │  ├─ profile/     Profile 扫描/清理/归档 · Chrome Profile 导入       │  │
│  │  └─ page-scripts/ 纯 JS 页面探针与交互脚本（include_str! + 可覆盖） │  │
│  └───────────────┬───────────────────────────────────┬───────────────┘  │
└──────────────────┼───────────────────────────────────┼──────────────────┘
                   │ 进程树纳管                         │ 进程树纳管 + 127.0.0.1 CDP
         ┌─────────▼─────────┐                ┌────────▼────────────────┐
         │  mihomo (Go 二进制)│                │ 本机真实 Google Chrome   │
         │  私有代理内核      │◄── 代理出口 ───│ (执行 page-scripts/*.js) │
         └───────────────────┘                └─────────────────────────┘
```

### 1.2 目标目录规划（Cargo Workspace）

```text
Cargo.toml                          # Workspace 根：members = ["crates/keeper-core", "app/src-tauri"]
                                    # [profile.release] 统一定义在此，显式设置 panic = "unwind"
crates/
  keeper-core/                      # 纯 Rust 业务核心（无 tauri 依赖，对外 DTO 仅定义一次）
    Cargo.toml                      # 可选 feature = "specta"，默认关闭
    migrations/                     # v01.sql .. v19.sql（逐字节对齐旧校验和）
    page-scripts/                   # 纯浏览器内 JS（无 Node/Playwright API）
      chatgpt-health.js
      chatgpt-promo.js
      chatgpt-chat.js
      chatgpt-relogin.js
      icloud-hme.js
    src/
      lib.rs                        # KeeperCore 入口与公开 Service/Event API
      dto.rs                        # 对外 DTO（cfg_attr(feature = "specta", derive(specta::Type))）
      error.rs                      # 稳定错误码与 CoreError
      paths.rs                      # 四目录根解析、数据目录校验与双根断言
      storage/                      # SQLite v1..v19（含 v14 特例）、Repository、sealedBox、backups
      process/                      # Windows 创建时 Job Object / POSIX PGID 通用纳管器
      network/                      # mihomo、yaml-rust2 配置、订阅/自定义代理、网络模式、Geo
      mail/                         # IMAP、OTP、TOTP、reqwest 查套餐
      cdp/                          # 原生 CDP 传输、OOPIF Session、UA-CH 屏障、Network/Fetch 拦截
      browser/                      # BrowserRun 登记/回收、Chrome 发现与启动、打开网页、临时窗口、
                                    # 登录、对话、自动重登、选择器自检、iCloud
      runtime/                      # scheduler、backgroundQueue、locks、operations、JoinError 兜底
      profile/                      # profileManager、maintenance、chromeProfileImport
app/
  package.json                      # 仅前端依赖（React/Vite/TS/Vitest）
  src/                              # 保留现有 React 页面，瘦身 src/ipc/ 与 store/keeperStore.ts
  src-tauri/                        # 极薄桌面壳，开启 keeper-core/specta，托管 tauri-specta 导出
config/
  selectors.json                    # 只读默认选择器（随资源分发，数据目录可覆盖）
scripts/                            # 精简后的发布/签名/校验脚本（不再含 Node 24 与 .NET 步骤）
```

### 1.3 预期结构收益（对比 0.2.21 基线）

| 指标 | 当前架构（0.2.21） | 目标单进程架构 |
| --- | --- | --- |
| 自有运行时进程数 | 3 个（Tauri Rust + Node 24 + `chrome-launcher` .NET） | **1 个**（`keeper-app`） |
| 工具链要求 | Rust + Node 24 + .NET 10 SDK | Rust + Node（**仅构建前端 Vite 使用，不随包分发**） |
| `release-resources` 体积 | **160.55 MB**（含 `node.exe` 85.7 MB + `node_modules` 26.4 MB + broker 2.4 MB） | **~45 MB**（几乎仅剩 `mihomo` + 许可证 + `selectors.json`） |
| 跨进程 IPC / 纳管胶水 | ~12,448 行 | **0 行**（进程内 `Arc<KeeperCore>` + `tauri-specta`） |

---

## 2. 硬兼容不变量（跨窗口开发绝对不可破坏）

以下 6 条是存量 `0.2.x` 用户平滑升级的生命线，**任何阶段都不得破坏**。

### 2.1 四目录根、单实例分域与旧 JSON 升级策略
沿用 [app/src-tauri/src/paths.rs](file:///e:/GptAccount/app/src-tauri/src/paths.rs) 已实现的跨平台目录布局：
- Windows：`%APPDATA%\GptAccountKeeper`（配置/引导/`ipc.key`）、`%LOCALAPPDATA%\GptAccountKeeper\{data,cache,state}`（开发模式为 `GptAccountKeeper-dev`）；
- macOS：`~/Library/Application Support/GptAccountKeeper`；
- Linux：`${XDG_CONFIG_HOME:-~/.config}/gpt-account-keeper`（配置/`ipc.key`）、`${XDG_DATA_HOME:-~/.local/share}/gpt-account-keeper`（数据）；
- **双根严禁混用**：用户数据（`keeper.db`、`profiles/`、`temporary-windows/`、`icloud-profiles/`、`backups/`）走 `data_directory`；只读分发资源（`mihomo`、`config/selectors.json`、`licenses/`）走 `resource_dir`（数据目录覆盖优先、回落资源目录）；
- **单实例守卫**：继续按规范化 `data_directory` 分域（[app/src-tauri/src/instance.rs](file:///e:/GptAccount/app/src-tauri/src/instance.rs)），不使用官方全局 single-instance 插件；
- **旧 Express JSON 迁移策略（已做减法）**：**不向 Rust 迁移 `src/migration/`**。极早期 v0.0 JSON 目录用户统一经由已发布的 `v0.2.21` 导入一次生成 `keeper.db` 中转升级；首次启动向导只保留“新建空库 / 选择已有数据目录”及一行 0.2.21 中转提示。

### 2.2 共享配置根 `ipc.key` 安全加载 + `sealedBox` 字节级兼容规范
> **高危避坑点**：移除 IPC 后，`ipc.key` 必须继续作为本地加密主密钥。且需修复旧 [credential.rs:20](file:///e:/GptAccount/app/src-tauri/src/ipc/credential.rs#L20) 遇到读失败或格式损坏就静默覆写重建的隐患！

精确规则（对照 [paths.rs:225](file:///e:/GptAccount/app/src-tauri/src/paths.rs#L225)、[src/agent/main.js:242-244](file:///e:/GptAccount/src/agent/main.js#L242-L244)、[src/persistence/sealedBox.js](file:///e:/GptAccount/src/persistence/sealedBox.js)）：

1. **位置与加载策略（Fail-Closed）**：
   - `ipc.key` 位于**共享配置根**（`configuration_directory/ipc.key`），内容为 32 字节随机数的标准 Base64 文本（去空白后 44 字符），权限限制仅当前用户可读（Unix `0600`，Windows `icacls /inheritance:r`）；
   - **新建或切换数据目录时，若共享配置根已有合法 `ipc.key`，必须复用，绝不覆盖**（避免破坏同配置根下其他数据目录的密文）；
   - **若 `ipc.key` 文件存在但不可读/格式损坏，或目标 `keeper.db` 已存在但 `ipc.key` 缺失**：**一律停写并阻断启动，提示用户恢复原 `ipc.key`（或经明确二次确认重置全部加密凭据）**，绝不静默重建；
   - 仅当“共享配置根无 `ipc.key` **且** 目标 `keeper.db` 不存在”的全新初始化场景下，才自动创建新 `ipc.key`。
2. **HKDF 派生（IKM 为 Base64 文本本身）**：
   - 算法：`HKDF-SHA256`，输出 `32` 字节，`salt = b""`；
   - **`ikm`**：`ipc.key` 去空白后 **44 字符 Base64 原文的 UTF-8 字节**（**不是** Base64 解码后的 32 字节）；
   - `info` 域分离常量（共 2 组）：
     - 账号 `accessToken`：`b"keeper/account-access-token/v1"`（[accountPlans.js:6](file:///e:/GptAccount/src/persistence/accountPlans.js#L6)）
     - 接码邮箱与账号凭据：`b"keeper/mail-credentials/v1"`（[mailCredentials.js:49](file:///e:/GptAccount/src/persistence/mailCredentials.js#L49)）
3. **AES-256-GCM 密文字节布局（Tag 在中间）**：
   - 格式：`base64_standard( IV[12 bytes] || AuthTag[16 bytes] || Ciphertext[...] )`；
   - Rust `aes_gcm` 默认使用 `Ciphertext || Tag`，读写必须显式按 `iv = data[0..12]`、`tag = data[12..28]`、`ct = data[28..]` 拆装！
4. **AAD 绑定清单（共 4 种）**：
   - `account_plans.sealed_token`：`aad = account_id`
   - `mail_settings.imap_sealed_password`：`aad = "mail_settings:1"`
   - `account_credentials.sealed_password`：`aad = "{account_id}:password"`
   - `account_credentials.sealed_totp_secret`：`aad = "{account_id}:totp"`

### 2.3 SQLite `keeper.db` Schema v1..v19（含 `v14` 特例）与表精简
对照 [src/persistence/schema.js](file:///e:/GptAccount/src/persistence/schema.js) 与 [src/persistence/sqliteRepository.js:9,196-228](file:///e:/GptAccount/src/persistence/sqliteRepository.js#L196-L228)：
- 当前 Schema 版本为 **`19`**，启用 `foreign_keys = ON`、`journal_mode = WAL`、`synchronous = NORMAL`、`busy_timeout = 5000`；
- 保留 `v01..v19` 原始 SQL 文本及对应 SHA-256 校验和；
- **必须保留已知 `v14` 校验和特例**：
  - `V14_WITH_LINK_REVISION_CHECKSUM = "4656227ad00ca9ab85dede6012b8eb2f7cc0840bb5bd59f44d353f2cfd05918c"`；
  - 若旧库 `schema_migrations` 中 `version = 14` 命中该校验和，视为合法 v14；当从 v14 升级到 v15 时**跳过执行 v15 的 `ALTER TABLE` SQL**，但仍向 `schema_migrations` 登记 v15 并将 `user_version` 设为 15；
- **停写 `command_receipts`（保留旧表结构）**：单进程内存直调不再存在传输层断线重试，**停止读写 24h `command_receipts`**（保留 DDL 兼容存量库）；继续保留 **iCloud 提交前 durable intent 落盘** 与 **`operations` 表及重启中断收口**。

### 2.4 进程树纳管与跨平台诚实边界
对照 [app/src-tauri/src/agent/job_windows.rs](file:///e:/GptAccount/app/src-tauri/src/agent/job_windows.rs) 与 [tools/chrome-launcher/Win32.cs](file:///e:/GptAccount/tools/chrome-launcher/Win32.cs)：
- **Windows**：
  - 为每个 `BrowserRun`（以及 `mihomo`）创建独立 Job Object，**先**武装 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，**再**经 `PROC_THREAD_ATTRIBUTE_JOB_LIST` + `CreateProcessW(EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT)` **创建时**纳管并调用 `IsProcessInJob` 验证，任一步失败立即 `TerminateProcess`（fail-closed）；
  - **宿主独持 Job 句柄**（绝不复制泄漏给子进程），强杀宿主后验收 Chrome 孙进程与 `mihomo` 均自动退出；
  - 保留按 Job 枚举进程计数归零与本机回环监听端口探测（供 Headless `DevToolsActivePort` 兜底）。
- **macOS / Linux**：
  - 使用进程组（PGID）纳管；**诚实边界**：PGID 在宿主被 `SIGKILL` 强杀后无人发信号，**只承诺有序退出回收**，不宣称与 Windows Job Object 等价。
- **严禁按进程名强杀**（绝不误杀用户的 Chrome 或 Clash Verge）。

### 2.5 安全、合规与单进程稳定性（Workspace 根 `unwind`）
- **管理端三条安全约束不变**：发布包不监听任何管理端口；WebView CSP 不允许任何远端源；管理界面永不访问 `chatgpt.com`（维持 AGPL §13 边界）。
- **稳定错误码不变**：`ApiError { code, message, retryable }` 及稳定错误码（`CHROME_NOT_FOUND`、`EDGE_NOT_FOUND`、`VALIDATION_FAILED`、`BUSY`、`NOT_FOUND`、`CONFLICT`、`INTERNAL`、`TIMEOUT`、`CANCELLED` 等）原样保留。
- **Workspace 根 profile 与 panic 隔离**：
  - 根据 Cargo 规则，将 `[profile.release]` **移至 Workspace 根目录 `Cargo.toml`**（member `app/src-tauri/Cargo.toml` 不再定义 profile），设 **`panic = "unwind"`**；
  - 后台 `tokio::spawn` 任务统一观测 `JoinHandle`，收到 `JoinError`（含 panic/cancel）后记录错误日志并**自动收口对应的 `Operation` 与锁/槽位状态**，防止单任务异常拖垮整个进程或遗留悬挂运行态。

### 2.6 托盘行为（只做 `hide`，保住草稿）
- 窗口关闭到托盘**只做 `window.hide()`**，不做销毁/重建 WebView——彻底保住用户正在编辑的表单草稿、筛选与滚动位置，避免重建窗口带来的焦点与状态竞态；
- 调度运行态变更由 Rust 直接同步托盘菜单项与 tooltip（无需再经前端回调 `set_scheduler_tray_state` 绕一圈）。

---

## 3. 全仓库模块去留与技术选型矩阵

### 3.1 直接清理清单
- **P0 立刻删除**：`desktop/`（Avalonia，先将 `global.json` 临时移至 `tools/chrome-launcher/global.json` 供 P4 前 CI 使用）、`tools/network-isolation/`、`src/server.js`、`src/cli.js`、`public/`；
- **P4 切换完成后一并删除**：`src/`、`contracts/`、`tools/chrome-launcher/`、`test/`（`page-scripts` 单测移入 `app/` Vitest）、`app/src-tauri/src/ipc/`、`app/src-tauri/src/agent/`、`scripts/generate-ipc-types.mjs`、私有 Node 24 与 `.NET 10` CI/打包逻辑。

### 3.2 `crates/keeper-core` 与壳层推荐选型

| 能力域 | 推荐选型 | 选型理由与约束 |
| --- | --- | --- |
| 异步运行时 | `tokio` + `tokio-util` (`CancellationToken`) | 与 Tauri 2 共用运行时，任务 `JoinError` 统一收口 |
| 数据库 | `rusqlite` (`bundled`, `backup`, `modern_sqlite`) | 静态内嵌 SQLite，支持在线备份与 WAL checkpoint |
| 加密与 TOTP | `aes-gcm` + `hkdf` + `sha2` + `base64` + `hmac` + `data-encoding` | 严格对齐 `sealedBox.js` 与 `src/totp.js` |
| YAML 配置 | **`yaml-rust2`** | `serde_yml` 已归档（RUSTSEC-2025-0068），改用活跃维护的纯 Rust `yaml-rust2` |
| 原生 CDP | **自研薄封装**（`tokio-tungstenite` + `serde_json`） | 透明可控、支持 OOPIF `flatten` session 与 `(sessionId, requestId)` 精确配对（带 P0 3 天逃生阀） |
| HTTP / 查套餐 | `reqwest`（**不引入重型指纹库**） | 覆盖订阅、Geo、测速与 `accounts.checkPlans`/`checkPromos`（版本化 `ACCOUNTS_CHECK_PATH`）；批查遇 403 保上次可信值，Chrome 巡检匹配账号时回填套餐 |
| IMAP / 邮件解析 | `async-imap` + `mail-parser` | 替代手写 `imapClient.js`，原生解析复杂 MIME 验证码 |
| 系统纳管 | `windows`（已有 `0.62`）+ `libc` | 复用现有 Job Object + ToolHelp/端口枚举与 POSIX PGID |
| 前后端类型桥（方案 A） | `keeper-core` 可选 `feature = "specta"` + `app/src-tauri` 壳层 `tauri-specta` | **DTO 只在 `keeper-core` 定义一次**，避免壳层重复建模；`tauri-specta` 依赖与 TS 绑定导出严格留在壳层并锁定配套 RC；前端沿用 `bridge.ts` 逐步替换旧 `generated.ts` |

---

## 4. 原生薄 CDP + `page-scripts/*.js` 分层与逃生阀规范

### 4.1 Rust `cdp` 层职责
1. **启动与 UA-CH 身份屏障**（严格顺序不可交换）：
   - `ProcessContainment` 拉起真实 Chrome（唯一初始页 `about:blank`；临时窗口可选 Edge）→ 端点发现（Headless 读 `DevToolsActivePort` + Job 端口回落；交互模式等预留端口）→ 安装 `Target.setAutoAttach(flatten: true, waitForDebuggerOnStart: true)`，沿用 [src/browser.js:660-679](file:///e:/GptAccount/src/browser.js#L660-L679)：在首包与页面脚本执行前为所有 `page / iframe / worker / shared_worker / service_worker` 注入归一化 UA 与完整 high-entropy UA-CH；**仅对 `page / iframe`** 应用已配置的 `Emulation.setTimezoneOverride` 与 `Emulation.setLocaleOverride`（接受 `-32000 "Another locale override is already in effect"`），再 `Runtime.runIfWaitingForDebugger` → 业务导航。
2. **两种会话模式**：
   - **轻量手动模式**（账号“打开网页” + “临时窗口”）：仅监听 `Target.*`，不启用 `Runtime/Network/Log`，仅在 ChatGPT 域名按需临时 attach 做一次 `Runtime.evaluate` 后立即 detach；
   - **自动化模式**（巡检 / 登录 / 对话 / 自动重登 / iCloud）：支持 OOPIF 独立子帧 `sessionId`、原生键鼠输入（`Input.dispatchMouseEvent` / `Input.dispatchKeyEvent` / `Input.insertText`）、按 `(sessionId, requestId)` 配对 `Network.requestWillBeSent` + `Network.responseReceived` + `Network.loadingFinished` 后读取 `Network.getResponseBody`。
3. **OOPIF 核对与逃生阀规则（已拍板）**：
   - **硬验收线**：iCloud 提交后若丢回包，只通过列表同步核对，暂未查到则保留待核对状态，**绝不重发（零重发）**；
   - **响应读取逃生阀**：仅当 `Network.getResponseBody` 漏读确实妨碍核对时，才启用 `Fetch.enable` 并将 `urlPattern` 与 `requestStage: "Response"` 放在 `patterns` 的同一项（如 `patterns: [{ urlPattern: "*://*/v2/hme/*", requestStage: "Response" }]`），读完立即 `Fetch.continueResponse` 放行，避免拖慢全页网络；
   - **库替换逃生阀**：若 P0 阶段 3 天内自研薄 CDP 的基础传输或会话路由仍不稳定，再用**同一双源 OOPIF 夹具**评估替代 Rust CDP crate。

### 4.2 `page-scripts/*.js` 职责（纯浏览器内 JS）
统一约定：纯 IIFE 函数，无 Node/Playwright API，入参 JSON、返回 JSON，默认 `include_str!` 编进二进制并支持数据目录覆盖；由 Rust `Input.*` 执行真实点击与键入，JS 脚本只负责 DOM 查询、视口坐标计算、状态快照与页面内 `fetch`：
- `chatgpt-health.js`：`/api/auth/session` + `Authorization: Bearer` 调 `/backend-api/me` + Cloudflare 盾/登出检测；
- `chatgpt-promo.js`：Token 就绪校验 + 4 张优惠券并发查询 + `ACCOUNTS_CHECK_PATH` 套餐信息（巡检匹配当前账号时回填）；
- `chatgpt-chat.js`：单次同步 DOM 快照、输入框/按钮可见性与坐标、Memory NUX 弹窗检测、选择器自检；
- `chatgpt-relogin.js`：多语言按钮/输入/验证码框定位与风控信号采集；
- `icloud-hme.js`：iCloud+ 入口卡片、跨站管理 iframe 内控件/候选地址/详情核对/确认弹窗定位。

---

## 5. 既有 28,437 行测试资产的处置原则

- **A 类 — 移植到 `cargo test -p keeper-core`**：`ipc.key` 坏钥阻断与 `sealedBox` 跨 Node/Rust 互解、SQLite v1..v19（含 v14 特例）、Windows 强杀宿主收树与 Chrome 孙进程回收、队列/锁/BrowserRun/Operation 崩溃收口、`mihomo` 端口让路与三种网络模式、自定义代理多格式解析、iCloud 双源 OOPIF 零重发与 `-41015` 冷却、WAF `unknown` 保护、TOTP/IMAP OTP。
- **B 类 — 保留在 `app/` Vitest**：抽离出来的 `page-scripts/*.js` 纯函数与 DOM/Response fixture 测试。
- **C 类 — 随旧架构直接退役**：Named Pipe/UDS 帧协议、IPC 握手/凭据/重连/契约校验、Agent 实例锁、`chrome-launcher` stdin/stdout 协议、`command_receipts`、旧 Express 与旧 JSON 迁移测试。
