# 单进程重构分阶段落地计划与跨窗口交接清单

> 本文是可执行施工计划与进度账本，专门设计用于**在 6 个独立对话窗口中分阶段推进而不失忆**（已与多轮评审达成共识）。  
> 顶层架构、字节级兼容规范与选型约定见：[docs/SINGLE_PROCESS_ARCHITECTURE.md](./SINGLE_PROCESS_ARCHITECTURE.md)。

---

## 0. 跨窗口协作协议（每个新窗口必读）

### 开启一个新窗口时
1. 直接复制本阶段末尾的「开新窗口 Prompt」发给助手，要求其先读两份文档与本阶段「必读参考文件」。
2. 核对「全局进度表」确认前置阶段为 `DONE`，严格遵守「禁止越界范围」——**一次窗口只做当前一个单元**。

### 结束一个窗口（收尾交接）前必须完成
1. 跑通本阶段全部「验收门禁命令」（仅通过 `cargo check` 不算完成）。
2. 更新「全局进度表」状态（`DONE` / `PARTIAL` / `BLOCKED`）。
3. 在文末「阶段交接记录与 ADR 日志」追加 5~10 行记录：改动范围、实际偏差/踩坑、下一窗口直接入口。

---

## 1. 全局进度总览表（5 大阶段 · 6 个窗口交付单元）

状态取值：`NOT_STARTED` | `IN_PROGRESS` | `PARTIAL` | `BLOCKED` | `DONE`

| 阶段 | 窗口交付目标 | 前置依赖 | 预估工作量 | 状态 | 核心里程碑 |
| --- | --- | --- | --- | --- | --- |
| **P0** | 清理死代码 + 两大隔离验证（OOPIF 薄 CDP & 套餐 TLS） | 无 | 3~5 天 | `DONE` | 删 `desktop/`、`network-isolation/`、旧 Express；双源 OOPIF 零重发 + UA-CH/重登/chat 夹具通过；记录 TLS 对照结论 |
| **P1** | **垂直打通首条链路（旧库副本 → `keeper-core` → Tauri → UI）** | P0 | 5~7 天 | `DONE` | Workspace 根 `unwind`、共享配置根 `ipc.key` 坏钥停写 + `sealedBox`、全量 SQLite v1..v19 含 v14 特例、`tauri-specta` 壳层、UI 用隔离副本跑通账号/分组/设置读写与托盘 `hide` |
| **P2** | 系统与网络层（进程树纳管 + `mihomo`/代理/Geo + 邮件/查套餐） | P1 | 5~7 天 | `DONE` | Windows 强杀宿主验 Chrome 孙进程与 `mihomo` 退出；`yaml-rust2` 代理/订阅/网络模式；IMAP/OTP/TOTP；`reqwest` 查套餐 |
| **P3a** | 薄 CDP 生产层 + `BrowserRun` 接入 + 轻量浏览器功能 | P0, P2 | 5~7 天 | `DONE` | 首次启动 Chrome 即接 `BrowserRun` 登记/回收；`chatgpt-health/promo.js`；打开网页、临时窗口、巡检（匹配账号时回填套餐） |
| **P3b** | 核心重自动化流（登录 / 对话 / 自检 / 重登 / iCloud） | P3a | 7~10 天 | `DONE` | `chatgpt-chat/relogin.js`、`icloud-hme.js`；登录、对话、自动重登、iCloud 双源 OOPIF 集成测试与零重发全绿 |
| **P4** | 编排闭环 + 全量切壳拆桥 + 发布与存量升级验收 | P3b | 5~7 天 | `DONE` | 队列/调度/锁/Profile/任务 `JoinError` 收口；删 `src/`、`contracts/`、`chrome-launcher`、私有 Node 与 .NET CI；包体 ~45 MB；0.2.x 副本升级全绿 |

---

## 1.5 后续阶段开新窗口提示词（直接整块复制，无需另拟）

> 全部阶段（P0、P1、P2、P3a、P3b、P4）均已 `DONE`，单进程重构已正式收网。以下历史开窗提示词仅作过程留档。

### 启动 `P3a`（复制以下整块）

```markdown
请先阅读 `docs/SINGLE_PROCESS_ARCHITECTURE.md`（重点 §4）和 `docs/SINGLE_PROCESS_ROADMAP.md`（重点 P3a 施工单，以及文末 P0~P2 交接记录中的「P3a 必看」与「下一窗口（P3a）注意」），执行阶段 `P3a`（生产级薄 CDP 层、首次启动 Chrome 即接入 `BrowserRun` 登记/回收、`chatgpt-health.js` 与 `chatgpt-promo.js` 抽离，以及打开网页、临时窗口、健康与优惠/巡检套餐回填）。

执行约束：
1. 直接承接 P0 `app/src-tauri/examples/cdp_oopif_spike.rs` 已验证的薄 CDP 方案与 `Target.targetInfoChanged` 父会话竞态处理；
2. 直接复用 P2 已落地的 `process::launch`、`ProxyManager`（`ensure_running` / `proxy_for_node` / `resolve_region_for_group` / `get_mihomo_info`）与 `save_plan` 回填套餐；
3. 严禁重新接入旧 Node Agent，新增命令统一走 `crates/keeper-core` + `core_bridge.rs`（`tauri-specta`）并同步更新 `app/src/ipc/coreBindings.ts`。

完成后跑通 P3a 全部验收门禁（`cargo fmt`/`clippy`/`cargo test --workspace`、`app/` Vitest `page-scripts` 单测与 build、以及本机真实 Chrome 冒烟），更新 `docs/SINGLE_PROCESS_ROADMAP.md` 进度表并在文末追加 P3a 交接日志（含「下一窗口（P3b）注意」）。
```

### 启动 `P3b`（复制以下整块）

```markdown
请先阅读 `docs/SINGLE_PROCESS_ARCHITECTURE.md`（重点 §4）和 `docs/SINGLE_PROCESS_ROADMAP.md`（重点 P3b 施工单，以及文末 P0~P3a 交接记录中的「下一窗口（P3b）注意」与新增工单），执行阶段 `P3b`（重自动化流：`chatgpt-chat.js`、`chatgpt-relogin.js`、`icloud-hme.js` 抽离，以及登录、自动对话、选择器自检、自动重登、iCloud 隐私邮箱全功能）。

执行约束：
1. 直接复用 P3a 建成的生产级 `cdp/` 层（OOPIF 独立 `sessionId`、`(sessionId, requestId)` 响应读取、按需 `Fetch` 逃生阀）、`BrowserRunRegistry` 与 P2 的 `SharedInboxRegistry` / `totp` / `ProxyManager`；
2. 严格守住硬验收线：iCloud 提交前落盘 durable intent、丢回包仅查列表核对且零重发、`-41015` 冷却与批量“停用→永久删除”；`chat` 延迟回显仅单次提交；`autoRelogin` 跨页跳转可可靠取消；
3. 严禁重新接入旧 Node Agent，新增命令统一走 `core_bridge.rs`（`tauri-specta`）并同步更新 `app/src/ipc/coreBindings.ts`。

完成后跑通 P3b 全部验收门禁（`cargo fmt`/`clippy`/`cargo test --workspace`、`app/` Vitest 与 build、以及双源 OOPIF iCloud 本地拦截与 ChatGPT DOM 真实受控 Chrome 集成测试），更新 `docs/SINGLE_PROCESS_ROADMAP.md` 进度表并在文末追加 P3b 交接日志（含「下一窗口（P4）注意」）。
```

### 启动 `P4`（复制以下整块）

```markdown
请先阅读 `docs/SINGLE_PROCESS_ARCHITECTURE.md` 和 `docs/SINGLE_PROCESS_ROADMAP.md`（重点 P4 施工单、文末全部 P0~P3b 交接记录及所有未闭环的后续工单 `[F1]`~`[F*]`），执行最终阶段 `P4`（编排闭环 + 全量单进程切壳 + 彻底拆桥删除 Node/IPC/C# `chrome-launcher` 与私有 Node/.NET CI 打包链 + 发布验收）。

执行约束：
1. 完成 `KeeperCore` 编排闭环（`locks`、`resourceSlots`、`backgroundQueue`、`operations` 含后台任务 `JoinError` 自动收口、`scheduler`、`statusMonitor`、`profileManager`、进程内 `prepare_update` 与有序 `drain_and_shutdown`），并逐一核销或收口前序交接记录里的 `[F1]`~`[F*]` 工单（含 `accounts.remove` Profile 清理、CI 根 `target/` 路径、依赖次版本对齐等）；
2. `app/src-tauri` 全量接入 `Arc<KeeperCore>`，由 Rust 直接同步托盘调度状态；清理 `app/src/store/keeperStore.ts` 的 Agent 断线/重连分支与旧 `app/src/ipc/generated.ts`；
3. 彻底删除 `src/`、`contracts/`、`tools/chrome-launcher/`、`test/`（保留并确认 `page-scripts` 单测已在 `app/` Vitest 中）、`app/src-tauri/src/{ipc,agent}/`、旧 Node 脚本与私有 Node 24 / `.NET 10` CI 打包链路，更新 `README.md` / `THIRD_PARTY_NOTICES.md` / `SOURCE.md`。

完成后跑通 P4 全部发布门禁（四项编译/lint/全量测试/前端构建、`release-resources` ~45-50 MB 与 `verify-package`、隔离数据根+隔离配置根 0.2.x 存量升级冒烟、Windows 强杀宿主验全树退出），将全部阶段标为 `DONE` 并追加最终 P4 交接日志。
```

---

## 2. 分阶段详细施工单

---

### P0：清理废弃代码 + 两大隔离验证（OOPIF 薄 CDP & 套餐 TLS）

**目标**：先清除已确认废弃的 C# 与 Express 死代码，同时在隔离环境中跑通两个核心技术验证，拿到实测 Go/No-Go 结论再动主干架构。

**必读参考文件**：
- [scripts/generate-app-icon.mjs](file:///e:/GptAccount/scripts/generate-app-icon.mjs)、[.github/workflows/ci.yml](file:///e:/GptAccount/.github/workflows/ci.yml)、[.github/workflows/windows-release.yml](file:///e:/GptAccount/.github/workflows/windows-release.yml)
- [src/manualBrowser.js](file:///e:/GptAccount/src/manualBrowser.js)、[src/browser.js](file:///e:/GptAccount/src/browser.js)、[src/icloud/browser.js](file:///e:/GptAccount/src/icloud/browser.js)、[test/icloudBrowser.integration.test.js](file:///e:/GptAccount/test/icloudBrowser.integration.test.js)
- [src/autoRelogin.js](file:///e:/GptAccount/src/autoRelogin.js)、[src/chat.js](file:///e:/GptAccount/src/chat.js)、[src/accountPlan.js](file:///e:/GptAccount/src/accountPlan.js)、[src/accountPlanResponse.js](file:///e:/GptAccount/src/accountPlanResponse.js)

**具体任务**：
1. **仓库大扫除**：
   - 将 `desktop/global.json` 临时移至 `tools/chrome-launcher/global.json` 并更新两处 workflow 的 `global-json-file`（P4 再连同 `chrome-launcher` 一起彻底移除 .NET）；
   - 删除 `desktop/`、`tools/network-isolation/`、`public/`、`src/server.js`、`src/cli.js`，同步从 `package.json` 移除 `start`、`start:legacy`、`login`、`run`、`once`、`bin` 与 `express`，并清理 `generate-app-icon.mjs` 中的 `desktop/` 路径；
   - 更新 `README.md` 删除 Avalonia 与旧 Express 过渡段。
2. **验证 A — 自研薄 CDP 本地双源 OOPIF 夹具**（隔离 cargo example/test，不改主干业务）：
   - 起两个不同站点（如 `http://127.0.0.1:<portA>` 嵌入 `http://localhost:<portB>` 子帧）并**断言子帧拥有独立 CDP `sessionId`**；
   - 验证子帧内定位并填写标签/备注、提交 POST、按 `(sessionId, requestId)` 配对 `requestWillBeSent` + `responseReceived` + `loadingFinished` 再调 `Network.getResponseBody`；
   - **硬验收线**：模拟提交成功但丢回包，验证仅通过列表同步核对，暂未查到则保留待核对状态，**零重发**；
   - **逃生阀**：仅当漏读确实妨碍核对时，才启用 `Fetch.enable`（将目标 `/v2/hme/*` 的 `urlPattern` 与 `requestStage: "Response"` 放在 `patterns` 同一项），读完立即放行；若 3 天内基础传输或会话路由仍不稳，用**同一夹具**评估替代 Rust CDP crate；
   - **同一夹具顺带验证三项**：① Headless 首请求头与页面内 `navigator.userAgentData` 的 UA-CH 一致且不含 `HeadlessChrome`；② 重登页面发生跨页跳转后可可靠取消；③ `chat` 提交后回复延迟回显时仍只提交一次。
3. **验证 B — 套餐查接口 TLS 功能实验（不阻塞主线重构）**：
   - 同账号、同代理对照 Node 24 与 Rust `reqwest` 请求版本化路径 `ACCOUNTS_CHECK_PATH`（`/backend-api/accounts/check/v4-2023-04-27`），以返回已认证套餐为准；
   - 遇 403 不引入重型指纹库，记录实测结果并写入 ADR（策略已定：批查 403 只更新本次查询状态、保留上次可信值，Chrome 巡检匹配当前账号时回填）。

**禁止越界范围**：
- 不删 `tools/chrome-launcher/`，不改动现有 `src/` 运行时行为与 IPC v1 契约。

**验收门禁**：
- 现有 `npm test`（去除仅测旧 Express 路由的测试）、`cd app && npm run typecheck && npm test && npm run build`、`cd app/src-tauri && cargo test` 全绿；
- 验证 A 全部断言通过并记录逃生阀是否触发；验证 B 实测结论写入 ADR 日志。

**开新窗口 Prompt**：
> 请先阅读 `docs/SINGLE_PROCESS_ARCHITECTURE.md` 和 `docs/SINGLE_PROCESS_ROADMAP.md`，执行阶段 `P0`（清理废弃 C#/Express 死代码 + 跑通双源 OOPIF 薄 CDP 夹具与 `reqwest` 查套餐 TLS 对照实验）。完成后跑通验收门禁，将实测结果写入 `docs/SINGLE_PROCESS_ROADMAP.md` 的进度表与 ADR 交接日志。

---

### P1：垂直打通首条链路（旧库副本 → `keeper-core` → Tauri 壳 → React UI）

**目标**：尽早打通端到端单进程技术栈（Workspace + 根 `unwind` + 加密存储 + SQLite v1..v19 + `tauri-specta` + React UI），用**旧库副本**跑通首个可交互垂直切片，避免后期集中大集成翻车。

**必读参考文件**：
- [src/persistence/schema.js](file:///e:/GptAccount/src/persistence/schema.js)、[sqliteRepository.js](file:///e:/GptAccount/src/persistence/sqliteRepository.js)（重点 L9、L196-228）、[sealedBox.js](file:///e:/GptAccount/src/persistence/sealedBox.js)、[accountPlans.js](file:///e:/GptAccount/src/persistence/accountPlans.js)、[mailCredentials.js](file:///e:/GptAccount/src/persistence/mailCredentials.js)
- [app/src-tauri/src/paths.rs](file:///e:/GptAccount/app/src-tauri/src/paths.rs)、[ipc/credential.rs](file:///e:/GptAccount/app/src-tauri/src/ipc/credential.rs)、[Cargo.toml](file:///e:/GptAccount/app/src-tauri/Cargo.toml)、[tray.rs](file:///e:/GptAccount/app/src-tauri/src/tray.rs)
- [app/src/ipc/bridge.ts](file:///e:/GptAccount/app/src/ipc/bridge.ts)、[app/src/pages/first-run/first-run-wizard.tsx](file:///e:/GptAccount/app/src/pages/first-run/first-run-wizard.tsx)

**具体任务**：
1. **建立根 Cargo Workspace**：
   - 根 `Cargo.toml` 托管 `crates/keeper-core` 与 `app/src-tauri`；
   - 将 `[profile.release]` 移至根 `Cargo.toml` 并设 `panic = "unwind"`，从 `app/src-tauri/Cargo.toml` 移除重复 profile。
2. **实现 `keeper-core` 存储与密钥底座**：
   - `paths.rs`（四目录根与数据目录本地固定盘校验）与 `error.rs`（稳定错误码）；
   - `storage/sealing.rs`：**复用共享配置根 `ipc.key`**（新建数据目录须复用已有合法 `ipc.key`；**坏钥或不可读一律 fail-closed 停写并提示恢复，缺钥时仅在 `keeper.db` 已存在时阻断、全新环境才新建**）；实现 Base64 原文 IKM 的 HKDF-SHA256 + `IV[12] || Tag[16] || Ciphertext` + 4 种 AAD；
   - `storage/migrations.rs` + `migrations/v01..v19.sql`：保留全量 v1..v19 迁移并逐字节对齐校验和，**保留 `V14_WITH_LINK_REVISION_CHECKSUM` 特例**（命中则跳过 v15 加列 DDL、照常登记 v15）；
   - `storage/repository.rs`：实现在线 `backup_to`、`wal_checkpoint(TRUNCATE)`、**停写 24h `command_receipts`**（保留表结构），保留 `operations` 与重启中断收口；**P1 业务读写限定为账号、分组、设置**（其余表 CRUD 在 P2~P4 随对应业务模块补齐）。
3. **垂直打通 UI 首条链路（在独立分支用旧库副本验证，严禁与 Node 同写生产库）**：
   - `keeper-core` 定义对外 DTO 并加可选 `feature = "specta"`；
   - `app/src-tauri` 开启 `keeper-core/specta`，锁定配套 `tauri-specta` RC 版本导出 TS 绑定，沿用 `app/src/ipc/bridge.ts` 收口；
   - 打通首条垂直链路：启动读取旧 `keeper.db` 副本 → **账号、分组、设置**展示与编辑保存 → 托盘只做 `hide` 保住草稿；
   - 精简 `FirstRunWizard`：移除旧 JSON 导入流程，仅保留“新建空库 / 选择已有数据目录”与一行 `v0.2.21` 中转提示。

**禁止越界范围**：
- 开发验证必须将旧 `keeper.db` 放入**隔离数据根**、旧 `ipc.key` 放入**隔离配置根**，**绝不让 Node Agent 与 Rust 并发写同一生产库**；
- 不在本阶段实现 `mihomo`、CDP、其余表 CRUD 或自动化。

**验收门禁**：
- **跨实现互操作测试（必过，分两套夹具库）**：
  1. 用 **特例 `v14` 旧库**（命中 `V14_WITH_LINK_REVISION_CHECKSUM`）验证 Rust 升级至 v19 时跳过 v15 加列 DDL 且照常登记 v15 账本；
  2. 用 **`v19` 库**（Node 写出含全部 4 种加密字段：`accessToken`、IMAP 密码、账号密码、TOTP）配隔离配置根 `ipc.key`，验证 Rust 打开后 4 字段均准确解密，且 Rust 重加密后 Node 亦可解密；
  3. 另验证坏钥/不可读一律停写不覆写 `ipc.key`，以及缺钥时“有库阻断、无库新建”两种分支；
- `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p keeper-core` 全绿；
- 前端 `typecheck` / `build` 通过，Tauri 开发模式用隔离数据根/配置根副本实测编辑账号备注、分组、设置并隐藏到托盘再唤起，草稿不丢、落库生效。

**开新窗口 Prompt**：
> 请先阅读 `docs/SINGLE_PROCESS_ARCHITECTURE.md`（重点 §2.1~§2.3、§2.5、§2.6）和 `docs/SINGLE_PROCESS_ROADMAP.md`（含 P0 交接记录），执行阶段 `P1`（Workspace 根 `unwind`、共享配置根 `ipc.key` 复用与坏钥停写 + `sealedBox`、全量 SQLite v1..v19 迁移含 v14 特例、`keeper-core/specta` + 壳层 `tauri-specta`，用隔离数据根旧库副本 + 隔离配置根密钥副本垂直打通账号/分组/设置读写链路与托盘 `hide`）。完成后跑通特例 v14 + v19 四字段互操作测试与验收门禁并更新交接记录。

---

### P2：系统与网络层（进程树纳管 + `mihomo` / 代理 / Geo + 邮件 / TOTP / 查套餐）

**目标**：完成全部非浏览器自动化相关的系统、代理与网络模块，落地宿主原生进程树纳管器。

**必读参考文件**：
- [app/src-tauri/src/agent/job_windows.rs](file:///e:/GptAccount/app/src-tauri/src/agent/job_windows.rs)、[group_unix.rs](file:///e:/GptAccount/app/src-tauri/src/agent/group_unix.rs)、[tools/chrome-launcher/Win32.cs](file:///e:/GptAccount/tools/chrome-launcher/Win32.cs)
- [src/proxyManager.js](file:///e:/GptAccount/src/proxyManager.js)、[customProxyConfig.js](file:///e:/GptAccount/src/customProxyConfig.js)、[customProxyInput.js](file:///e:/GptAccount/src/customProxyInput.js)、[proxySubscriptions.js](file:///e:/GptAccount/src/proxySubscriptions.js)
- [src/network/](file:///e:/GptAccount/src/network/)、[src/geo.js](file:///e:/GptAccount/src/geo.js)、[src/mihomoLocator.js](file:///e:/GptAccount/src/mihomoLocator.js)
- [src/mail/imapClient.js](file:///e:/GptAccount/src/mail/imapClient.js)、[otpParser.js](file:///e:/GptAccount/src/mail/otpParser.js)、[sharedInbox.js](file:///e:/GptAccount/src/mail/sharedInbox.js)、[src/totp.js](file:///e:/GptAccount/src/totp.js)、[src/accountPlan.js](file:///e:/GptAccount/src/accountPlan.js)

**具体任务**：
1. **`process/` 通用进程树纳管**：
   - Windows：创建时 `PROC_THREAD_ATTRIBUTE_JOB_LIST` + `KILL_ON_JOB_CLOSE` + `IsProcessInJob` + fail-closed，**宿主独持句柄**，支持进程树成员枚举与本机回环监听端口探测；
   - macOS/Linux：PGID 纳管，只承诺有序退出回收。
2. **`network/` 与 `mihomo` 编排**：
   - 使用 **`yaml-rust2`** 生成/校验配置；
   - `mihomo` 定位、端口冲突自动让路（绝不杀第三方 Clash Verge）、逐端口就绪等待、进程早退即时失败；
   - 三种网络模式（直连 / 系统代理读取与手动覆盖 / 指定中转）+ `groupPathPlan` + 纯 UDP 协议直连出站冲突检测；
   - 多订阅管理、自定义代理批量导入（`IP:PORT:USER:PWD`、`host:port@user:pass`、URL、`curl`）、测速、Geo IP/时区探测。
3. **`mail/`、`totp` 与 `reqwest` 套餐批查**：
   - TOTP Base32 规范化与 6 位码生成；
   - `async-imap` + `mail-parser` 替换手写 IMAP 客户端，保留共享收件箱轮询与多语言 OTP 提取；
   - `reqwest` 实现 `accounts.checkPlans` / `accounts.checkPromos`（调版本化 `ACCOUNTS_CHECK_PATH`，遇 403 只更新本次查询状态并保留上次可信值）。

**验收门禁**：
- **Windows 强杀宿主实测测试（必过）**：子测试进程作为宿主经创建时 Job 拉起带孙进程的测试目标及 `mihomo` 替身，强杀宿主进程后验证所有孙进程与 `mihomo` 全部自动退出；
- 移植自定义代理、网络模式、端口就绪、TOTP/OTP、查套餐 403 保护等核心测试到 `cargo test -p keeper-core` 并全绿。

**开新窗口 Prompt**：
> 请先阅读 `docs/SINGLE_PROCESS_ARCHITECTURE.md` 和 `docs/SINGLE_PROCESS_ROADMAP.md`（含 P0~P1 交接记录），执行阶段 `P2`（`keeper-core` 进程树纳管、基于 `yaml-rust2` 的 `mihomo`/代理/网络模式/Geo、IMAP/OTP/TOTP 与 `reqwest` 查套餐）。Windows 下必须包含“强杀宿主验孙进程和 mihomo 均退出”的自动化测试。完成后更新交接记录。

---

### P3a：薄 CDP 生产层 + `BrowserRun` 接入 + 轻量浏览器功能

**目标**：把 P0 验证过的薄 CDP 引擎产品化，并**随首次启动 Chrome 同步接入 `BrowserRun` 登记与回收**（减轻 P4 总装负担），先落地所有单次/轻量浏览器场景。

**必读参考文件**：
- [src/browser.js](file:///e:/GptAccount/src/browser.js)、[src/chromeProcessLauncher.js](file:///e:/GptAccount/src/chromeProcessLauncher.js)、[src/application/browserRuns.js](file:///e:/GptAccount/src/application/browserRuns.js)
- [src/openPage.js](file:///e:/GptAccount/src/openPage.js)、[src/temporaryWindows.js](file:///e:/GptAccount/src/temporaryWindows.js)、[src/chromeProfileImport.js](file:///e:/GptAccount/src/chromeProfileImport.js)
- [src/health.js](file:///e:/GptAccount/src/health.js)、[src/promoEligibility.js](file:///e:/GptAccount/src/promoEligibility.js)、[src/sessionPolicy.js](file:///e:/GptAccount/src/sessionPolicy.js)

**具体任务**：
1. **`cdp/` 生产模块**：连接多路复用、OOPIF 独立子帧 `sessionId`、取消与硬超时、UA-CH 身份屏障（含 5 分钟缓存）、轻量手动模式（不启用 `Runtime/Network/Log`）与自动化模式（含 `(sessionId, requestId)` 响应体读取及按需 `Fetch` 逃生阀）。
2. **Chrome/Edge 启动器 + `BrowserRun` 同步接入**：
   - 只用本机真实 Chrome（缺失返回 `CHROME_NOT_FOUND`），临时窗口可选 Edge（`EDGE_NOT_FOUND`）；
   - **首次启动 Chrome 即纳入 `BrowserRunRegistry`**：先登记 `runToken` → 经 `ProcessContainment` 纳管启动 → 关闭时先 CDP `Browser.close` 落盘，随后按平台回收验证（**Windows 验 Job 进程计数归零、超时关句柄强杀兜底；macOS/Linux 按 PGID 验有序退出回收**），回收未确认则进 quarantine。
3. **抽离纯 JS 脚本并挂载 Vitest 单测**：
   - `crates/keeper-core/page-scripts/chatgpt-health.js`
   - `crates/keeper-core/page-scripts/chatgpt-promo.js`
4. **轻量浏览器业务迁移**：
   - `openPage`（打开/关闭网页、空闲超时关闭、登录后自动同步邮箱/昵称/状态）；
   - `temporaryWindows`（CRUD、IP/时区探测、打开/关闭、清浏览数据、回收站软删/恢复/清空、主页预设、Chrome Profile 扫描与导入）；
   - `health`（四态与 WAF `unknown` 滞后保护）与 `promoEligibility`（四券维度并集收敛、Token 就绪校验，以及**Chrome 巡检拿到与当前账号匹配的套餐结果时回填 `account_plans`**）。

**验收门禁**：
- `cargo test -p keeper-core` 全绿（含 `BrowserRun` 登记/回收/quarantine、手动模式、临时窗口、健康与优惠并集/套餐回填测试）；
- `app/` Vitest 中 `chatgpt-health.js` / `chatgpt-promo.js` 单测全绿；
- 本机真实 Chrome 冒烟：Headless 身份探测 + 打开临时窗口，**Windows 验正常关闭与 Job 异常强杀回收均零残留，POSIX 验有序退出回收零残留**。

**开新窗口 Prompt**：直接复制上方 `§1.5` 中的「启动 `P3a`」整块提示词。

---

### P3b：核心重自动化流（登录 / 对话 / 自检 / 自动重登 / iCloud 隐私邮箱）

**目标**：迁移所有复杂多步浏览器自动化，彻底摆脱 `playwright-core` 依赖。

**必读参考文件**：
- [src/loginProvider.js](file:///e:/GptAccount/src/loginProvider.js)、[src/login.js](file:///e:/GptAccount/src/login.js)
- [src/chat.js](file:///e:/GptAccount/src/chat.js)、[src/humanize.js](file:///e:/GptAccount/src/humanize.js)、[src/selectorCheck.js](file:///e:/GptAccount/src/selectorCheck.js)
- [src/autoRelogin.js](file:///e:/GptAccount/src/autoRelogin.js)
- [src/icloud/browser.js](file:///e:/GptAccount/src/icloud/browser.js)、[manager.js](file:///e:/GptAccount/src/icloud/manager.js)、[model.js](file:///e:/GptAccount/src/icloud/model.js)

**具体任务**：
1. 抽离并测试 3 个页面内纯 JS 脚本（Vitest 覆盖 DOM/fixture）：
   - `crates/keeper-core/page-scripts/chatgpt-chat.js`
   - `crates/keeper-core/page-scripts/chatgpt-relogin.js`
   - `crates/keeper-core/page-scripts/icloud-hme.js`
2. **`login`**：交互登录任务、`waiting_user` 阶段上报、普通登录留会话 vs `force=true` 清会话、首次登录成功后按配置复用页面查一次优惠与自动/手动关闭窗口。
3. **`chat` + `humanize` + `selectorCheck`**：拟人输入停顿、提交确认防重复发送（延迟回显仍只提交一次）、流式稳定等待、结构化历史落库。
4. **`autoRelogin`**：邮箱 → 密码/一次性验证码 → IMAP 收码 / TOTP 2FA → 会话验证，跨页跳转全程响应 `CancellationToken`。
5. **`icloud`**：Apple 账号哈希防混号、三种申请模式、滚动 1 小时限额与 `-41015` 冷却、提交前 durable intent 落盘、丢回包仅查列表核对（零重发）、批量“停用 → 停用列表 → 永久删除”（去重上限 1000）、三种网络模式。

**验收门禁**：
- `cargo test -p keeper-core` 全绿（移植 `icloud`、`autoRelogin`、`chat`、`selectorCheck`、`login` 核心状态机测试）；
- **真实受控 Chrome 本地拦截集成测试全绿**：双源 OOPIF iCloud 全流程（正常创建、丢回包核对零重发、`-41015` 限额与冷却、批量删除）+ ChatGPT DOM 对话集成测试。

**开新窗口 Prompt**：直接复制上方 `§1.5` 中的「启动 `P3b`」整块提示词。

---

### P4：编排闭环 + 全量切壳拆桥 + 发布与存量升级验收

**目标**：补齐 `KeeperCore` 调度与维护编排，全量切换到单进程 Tauri，彻底删除 Node Agent、IPC v1、C# `chrome-launcher` 与私有 Node 打包链，完成发布级验收。

**必读参考文件**：
- [src/agent/composition.js](file:///e:/GptAccount/src/agent/composition.js)、[src/application/backgroundQueue.js](file:///e:/GptAccount/src/application/backgroundQueue.js)、[resourceSlots.js](file:///e:/GptAccount/src/application/resourceSlots.js)、[operations.js](file:///e:/GptAccount/src/application/operations.js)
- [src/scheduler.js](file:///e:/GptAccount/src/scheduler.js)、[scheduleClock.js](file:///e:/GptAccount/src/scheduleClock.js)、[rotation.js](file:///e:/GptAccount/src/rotation.js)、[statusMonitor.js](file:///e:/GptAccount/src/statusMonitor.js)、[locks.js](file:///e:/GptAccount/src/locks.js)
- [src/profileManager.js](file:///e:/GptAccount/src/profileManager.js)、[profileMaintenance.js](file:///e:/GptAccount/src/profileMaintenance.js)
- [scripts/stage-release.mjs](file:///e:/GptAccount/scripts/stage-release.mjs)、[verify-package.mjs](file:///e:/GptAccount/scripts/verify-package.mjs)、[download-release-runtime.mjs](file:///e:/GptAccount/scripts/download-release-runtime.mjs)、[app/src-tauri/tauri.release.conf.json](file:///e:/GptAccount/app/src-tauri/tauri.release.conf.json)
- [.github/workflows/ci.yml](file:///e:/GptAccount/.github/workflows/ci.yml)、[.github/workflows/windows-release.yml](file:///e:/GptAccount/.github/workflows/windows-release.yml)

**具体任务**：
1. **完成 `KeeperCore` 编排闭环**：
   - 迁移 `locks`（账号锁 + 交互抢占后台 Headless）、`resourceSlots`（Chrome 并发槽与错峰启动）、`backgroundQueue`、`operations`（**后台 `tokio::spawn` 收到 `JoinError` 自动收口对应 Operation 与资源**）；
   - 迁移 `scheduler` / `scheduleClock` / `rotation` / `statusMonitor`（持久化恢复、错过任务每账号最多补跑一次加抖动、自动巡检与自动重登联动）；
   - 迁移 `profileManager` / `profileMaintenance`（`spawn_blocking` 扫描/清缓存/归档/恢复/永久删除）；
   - 实现进程内 `prepare_update(commit)` 与有序 `drain_and_shutdown(preserve_scheduler)`（停接收 → 停定时器 → 取消排队 → 通知活动任务 → 关全部 Chrome → 停 `mihomo` → SQLite checkpoint + 备份）。
2. **全量切壳与前端收口**：
   - `app/src-tauri` 全量接入 `Arc<KeeperCore>`，全部业务命令经 `tauri-specta` 导出，事件直推 `app.emit(...)`，调度状态由 Rust 直接同步托盘菜单与 tooltip；
   - 清理前端 [keeperStore.ts](file:///e:/GptAccount/app/src/store/keeperStore.ts) 中“Agent 未连接/重连/启动”分支与 `app/src/ipc/generated.ts`。
3. **拆桥清理 & 改造四平台 CI / 打包**：
   - 删除根目录 `src/`、`contracts/`、`tools/chrome-launcher/`、`test/`（确认有价值的 `page-scripts` 测试已归入 `app/` Vitest）、`app/src-tauri/src/ipc/`、`app/src-tauri/src/agent/`、`app/src-tauri/examples/agent_handshake.rs`、`scripts/generate-ipc-types.mjs`、`smoke-staged-agent.mjs`、`stamp-agent-version.mjs`；
   - 清理根目录 `package.json` 中的 `playwright-core`、`better-sqlite3`、`ajv*`、`ws`、`yaml`、`json-schema-to-typescript`；
   - 更新 `build/runtime-versions.json`、`download-release-runtime.mjs`、`stage-release.mjs`、`verify-package.mjs`、`tauri.release.conf.json`：仅打包 **`mihomo` + `config/selectors.json` + `licenses/` + `SHA256SUMS`**，断言产物中**无** `node.exe`/`node`、`node_modules`、`chrome-launcher.exe`、`Chromium`、`public/index.html`；
   - 改造 `.github/workflows/ci.yml` 与 `windows-release.yml`：移除 `.NET 10 SDK`、移除 `chrome-launcher` 编译、移除四平台 Node Agent 矩阵，改为四平台 Rust `cargo test --workspace` + 前端构建测试；
   - 更新 `README.md`、`THIRD_PARTY_NOTICES.md`、`SOURCE.md`。

**验收门禁（最终发布标准）**：
1. **编译与测试全绿**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cd app && npm run typecheck && npm test && npm run build` 全部通过；
2. **体积与安全门禁**：Windows `release-resources` 从 160 MB 降至 ~45–50 MB；`verify-package` 通过，不监听管理端口，无远端 CSP，无自带 Chromium；
3. **存量 0.2.x 升级与强杀验收**：将真实 `0.2.x` 数据目录放入隔离数据根、共享配置根 `ipc.key` 放入隔离配置根，用新发布包打开验证：
   - 全部账号/分组/代理/临时窗口/iCloud 正常加载，既有加密 `accessToken`/IMAP 密码/账号密码/TOTP 正常解密；
   - 打开网页、状态巡检（含套餐回填）、对话、iCloud 同步、托盘 `hide`（保草稿）与后台调度全部正常；
   - Windows 上直接强杀 `keeper-app` 进程，验证活动 Chrome（含孙进程）与 `mihomo` 全部自动退出，零孤儿进程（POSIX 验有序退出零残留）。

**开新窗口 Prompt**：直接复制上方 `§1.5` 中的「启动 `P4`」整块提示词。

---

## 3. 阶段交接记录与 ADR 日志（每次窗口收尾在此追加）

### ADR-000（架构与评审共识基线 · 2026-12-03）
经多轮源码核实与双架构师（Gemini × GPT）评审，达成无分歧共识并锁定以下设计决策：
1. **单进程三层分工**：Tauri 2 + `crates/keeper-core`（Rust）+ 现有 React/TS UI + Chrome 内纯 JS `page-scripts/*.js`（自研薄 CDP 驱动）；外部黑盒仅留 `mihomo` 与本机真实 Chrome（临时窗口可选本机 Edge）；彻底移除 Node 24、IPC v1、Playwright 与全部 C#/.NET。
2. **密钥与存储硬兼容**：
   - `ipc.key` 位于共享配置根，新建数据目录复用已有合法密钥；**坏钥或不可读一律 fail-closed 停写并提示恢复，缺钥时仅在 `keeper.db` 已存在时阻断、全新环境才新建**，修复旧 `credential.rs:20` 覆写隐患；
   - 严格沿用 Base64 文本作 HKDF IKM、`IV[12] || Tag[16] || Ciphertext` 字节序与 4 种 AAD；
   - SQLite 保留 Schema v1..v19 校验和及 `V14_WITH_LINK_REVISION_CHECKSUM` 特例（升级跳过 v15 加列 DDL、照常登记 v15）；
   - **减法**：停写 24h `command_receipts`（保留旧表）；砍掉 Rust `legacyMigration`（极早期旧 JSON 经 `v0.2.21` 中转）；托盘只做 `hide` 保住草稿。
3. **CDP 验收与逃生阀**：P0 采用真实双源 OOPIF 夹具断言子帧独立 `sessionId`；硬验收线为“提交成功但丢回包，列表核对后零重发”；仅当漏读妨碍核对时启用 `Fetch.enable`（`urlPattern` 与 `requestStage: "Response"` 放在 `patterns` 同一项），读完即放行；3 天内传输/路由不稳则用同一夹具评估替代库。
4. **套餐 TLS 策略**：降为功能实验，不阻塞重构、不引入指纹库；同账号同代理用版本化 `ACCOUNTS_CHECK_PATH` 对照 Node 与 `reqwest`；批查遇 403 只更新本次状态、保留上次可信值，Chrome 巡检匹配当前账号时回填套餐。
5. **选型与工程细节**：YAML 改 `yaml-rust2`（避开归档的 `serde_yml`）；`[profile.release]` 移至 Workspace 根 `Cargo.toml` 设 `panic = "unwind"`，后台任务捕获 `JoinError` 收口 Operation；DTO 仅在 `keeper-core` 定义一次并加可选 `specta` feature，`tauri-specta` 留在壳层锁定配套 RC；P3a 首次启动 Chrome 即接入 `BrowserRun` 登记与回收；Windows 宿主独持创建时 Job 句柄（强杀验全树退出），POSIX PGID 仅承诺有序退出。

### P0 交接与 ADR-001（2026-12-03）
- **状态**：`DONE`
- **改动摘要**：
  - 将 `desktop/global.json` 迁至 `tools/chrome-launcher/global.json`，同步更新 `.github/workflows/ci.yml`、`.github/workflows/windows-release.yml`、`README.md`、`SOURCE.md`；
  - 删除废弃的 `desktop/`、`tools/network-isolation/`、`public/`、`src/server.js`、`src/cli.js` 及 4 个仅调用已删除 `network-isolation-lab.exe` 的集成测试（`test/runtimeAcl.integration.test.js`、`test/runtimeInventory.integration.test.js`、`test/v4Lab.integration.test.js`、`test/wfpResourceEncoding.integration.test.js`）；
  - 从 `package.json`（及 `package-lock.json`）移除 `bin`、`start`、`start:legacy`、`login`、`run`、`once` 与 `express`，清理 `scripts/generate-app-icon.mjs` 中的 `desktop/` 输出并校验 Tauri 图标零差异；
  - 新增隔离验证夹具 `app/src-tauri/examples/cdp_oopif_spike.rs`（验证 A）与 `app/src-tauri/examples/plan_tls_spike.rs`（验证 B），仅向 `app/src-tauri/Cargo.toml` 的 `[dev-dependencies]` 增加 `tokio-tungstenite` / `futures-util` / `reqwest` / `tokio-util`，不触碰主干运行时与 IPC v1 契约。
- **实测证据 / ADR-001 结论**：
  - **验证 A（自研薄 CDP + 双源 OOPIF，真实本机 Chrome `158.0.0.0`）**：`cargo run --example cdp_oopif_spike` 全 5 组断言通过；`http://127.0.0.1:<portA>` 嵌入 `http://localhost:<portB>` 确认为独立 `sessionId` 的 OOPIF 子帧；子帧内原生 `Input.*` 填写提交与 `(sessionId, requestId)` 配对 `Network.getResponseBody` 全程可靠，**`Fetch.enable` 逃生阀未触发（`false`）**，**不需替换 Rust CDP crate**；模拟服务端提交成功但断开连接丢回包后，两次列表核对均校验 HTTP 200 / `success == true` / `hmeEmails` 数组，暂缺候选保留 `pending_verify`、二次同步查到收敛，且服务端 `reserve` POST 总数与候选地址计数均严格仅增 1（零重发）；首轮导航主页面/OOPIF 首请求头的 `User-Agent`、`Sec-CH-UA`（品牌与版本）、`Sec-CH-UA-Platform`、`Sec-CH-UA-Mobile` 及协商后 `Sec-CH-UA-Full-Version-List`/高熵头均与对应页面 `navigator.userAgentData` 逐项一致且无 `HeadlessChrome`；重登跨源跳转并提交第二页文档（脚本就绪且在途等待）后，`CancellationToken` 在 `<1ms`（实测 `117.8µs`）内可靠取消；`chat` 延迟回显流式收敛且严格单次提交。
  - **验证 A 关键踩坑（P3a 必看）**：Chrome 发射 `Target.targetInfoChanged` 时外层 `sessionId` 是**父页面会话**而非子帧会话，必须按 `params.targetInfo.targetId` 匹配更新子帧 URL，并在收到 `Target.attachedToTarget` 时先入表（`ready=false`）再并发执行初始化，避免 `runIfWaitingForDebugger` 后到来的 `targetInfoChanged` 竞态丢失。
  - **验证 B（套餐查接口 TLS 对照）**：使用本机只读库副本中同一未过期账号 Token 与同一 Windows 固定代理直连 `https://chatgpt.com/backend-api/accounts/check/v4-2023-04-27`（后端 `server: cloudflare`）对照实测：Node `24.11.1`（OpenSSL `3.5.4`，HTTP/1.1）、Rust `reqwest 0.13.4`（`rustls` 自动 HTTP/2.0）与 `reqwest 0.13.4`（`rustls` `http1_only` HTTP/1.1）**三者均首包返回 `200 OK`、`authenticated: true`、`plan_type: "free"`，零 403、零重试**。锁定 P2 直接采用标准 `reqwest`（`rustls`），不引入重型 TLS 指纹库，仍保留既定 403 降级与 Chrome 巡检回填策略。
  - **验收门禁**：`npm run ipc:check` 通过；`npm test` 1040 项（1022 pass / 0 fail / 18 env-gated skip）；`app/` `typecheck`、`vitest`（33 文件 / 310 pass，本地并发受限时用 `--maxWorkers=4`）、`vite build` 全绿；`app/src-tauri/` `cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --all-targets --all-features`（141 pass）全绿。
- **后续工单（不阻塞 P0）**：
  - **[F1]** `.github/workflows/ci.yml:97` 与 `.github/workflows/windows-release.yml:334` 的 `dotnet publish` 从仓库根执行（历史如此；CI 上 `setup-dotnet` 已指向 `tools/chrome-launcher/global.json` 固定 SDK），随 P4 清退 `chrome-launcher` 与 `.NET` 打包链一并移除。
- **下一窗口（P1）注意**：
  - 建立根 `Cargo.toml` Workspace 并将 `[profile.release]`（设 `panic = "unwind"`）移至根目录，同时按需将 P0 新增的两个 `examples/` 保留在壳层或迁至 `crates/keeper-core/examples/`；
  - 本机环境测试发现 `dotnet publish` 若连不通私有 NuGet 源会触发 `NU1900`/`NU1903` 审计告警（属本机环境配置，不影响 GitHub Actions CI）；P1 起严格用隔离数据根旧库副本与隔离配置根 `ipc.key` 副本验证。

### P1 交接与 ADR-002（2026-12-03）
- **状态**：`DONE`（已通过双轮评审共识与本机交互桌面隔离副本冒烟验收并正式收网）
- **改动摘要**：
  - 建立根 `Cargo.toml` Workspace 托管 `crates/keeper-core` 与 `app/src-tauri`，将 `[profile.release]`（设 `panic = "unwind"`）移至根目录并移除 `app/src-tauri/Cargo.lock` 与重复 profile；新增 `.gitattributes` 锁定 `crates/keeper-core/migrations/*.sql` 为 LF（确保 SQLite 迁移 SHA-256 与 Node 逐字节一致）；
  - 实现纯 Rust、零 Tauri 依赖的 `crates/keeper-core`（可选 `feature = "specta"`）：`paths.rs`（四目录根、Windows `GetDriveTypeW` 本地固定盘与安装目录重叠校验、`GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT`/`GPTACCOUNTKEEPER_CONFIG_ROOT` 隔离覆盖）、`error.rs`（稳定错误码与 `ApiError`）、`storage/sealing.rs`（共享配置根 `ipc.key` 复用 + 坏钥/不可读 fail-closed 停写 + 缺钥有库阻断无库新建 + 显式二次确认重置 + Base64 原文 IKM HKDF-SHA256 / `IV[12]||Tag[16]||Ciphertext` / 4 AAD）、`storage/migrations.rs` + `migrations/v01.sql..v19.sql`（19 份校验和逐字节对齐 Node，保留 `V14_WITH_LINK_REVISION_CHECKSUM` 特例跳过 v15 加列 DDL 且照常登记 v15）、`storage/repository.rs`（在线 `backup_to`、`wal_checkpoint(TRUNCATE)`、停写 `command_receipts`、保留 `operations` 与重启中断收口、P1 账号/分组/设置 CRUD 与 4 字段加解密辅助）、`dto.rs` 与 `KeeperCore`；
  - 壳层 `app/src-tauri` 接入 `keeper-core/specta` + 锁定 `specta =2.0.0-rc.28` / `tauri-specta =2.0.0-rc.29` / `specta-typescript 0.0.15`，新增 `app/src-tauri/src/core_bridge.rs` 托管单进程 `CoreState` 与全部强类型命令并导出 `app/src/ipc/coreBindings.ts`（含防漂移测试），`lib.rs` 切换为单进程核心（绝不拉起 Node Agent、不调用旧 `ipc::credential::load_or_create`）；托盘 `hide_to_tray` 严格只做 `window.hide()`；
  - 前端 `app/src/ipc/bridge.ts` 将 `accounts.*` / `groups.*` / `settings.*` 与壳层命令收口至 `coreBindings.ts`，`App.tsx` 新增坏钥/缺钥阻断恢复页与二次确认重置弹窗，精简 `FirstRunWizard` 移除旧 JSON 导入仅留“新建空库 / 选择已有数据目录”与一行 `v0.2.21` 中转提示；
  - 自检与一轮评审共识修复：Windows `icacls.exe` 补充 `CREATE_NO_WINDOW` 避免 GUI 启动闪黑窗；`use_data_root` 补齐安装目录重叠校验；`CoreState::shutdown` 退出前取出并 `Drop` `KeeperCore` 确保 WAL/SHM 干净关闭；修正 `App.tsx` 重置弹窗文案并补明对共享配置根其他数据目录的影响；删除 `repository.rs` 冗余 `journal_mode` 空读；`app_settings` 4 个分钟字段改为 `f64` 兼容旧库小数分钟（如 `0.5`）；`reset_key_and_open` 调整为先暂存受限临时密钥、先完成数据库版本/迁移账本/完整性校验、先提交清空事务再原子发布 `ipc.key`；`CoreState::reset_key_and_open` 执行前复核密钥阻断态与磁盘密钥（若已放回合法密钥则直接正常打开而不清空凭据）；`.gitattributes` 锁定 `app/src/ipc/coreBindings.ts` 为 LF。
- **实测证据 / 关键踩坑**：
  - **跨实现互操作测试（`cargo test -p keeper-core`）**：14 项单测 + 3 项真实 Node (`better-sqlite3` + `schema.js`/`accountPlans.js`/`mailCredentials.js`) 双向互操作测试全绿：① 特例 v14 库升级至 v19 跳过 v15 加列 DDL、保留 `link_revision = 7` 并登记 v15 账本且 Node 复开通过；② v19 四类加密字段（`accessToken`、IMAP 密码、账号密码、TOTP）Node 写→Rust 解→Rust 重加密→Node 解双向全过，含旧库小数分钟（`0.5`/`120.5`）互操作，且 `command_receipts` 写入数为 0；③ 坏钥/不可读停写不覆写、缺钥“有库阻断/无库新建”、共享配置根新建数据目录复用已有密钥、忙库回滚不换钥、账本不匹配先中止不清密文、明确二次确认重置恢复全过；
  - **验收门禁**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（`keeper-app` 143/143 含 `exported_typescript_bindings_are_up_to_date` 与隔离根 `CoreState` 垂直切片/放回合法密钥恢复测试 + `keeper-core` 17/17）及 `cargo test -p keeper-core --features specta --lib`（14/14）全绿；`npm run ipc:check` 通过，Node 套件 `npm test` 现有逻辑无回归；前端 `app/` `typecheck`、Vitest（34 文件 / 313 项含新增 `first-run-wizard.test.tsx` 3 项）、`vite build` 全绿；`cargo build -p keeper-app --no-default-features` 开发态二进制构建通过；
  - **环境边界说明**：当前终端运行于隔离 Windows 桌面 `Desktop=exebox-*`，WebView2 在非 `Default` 桌面下创建宿主窗口会触发已知系统限制 `HRESULT 0x80070578`（`无效的窗口句柄`），因此无法在当前受限桌面直接渲染 GUI 窗口；已通过 `CoreState` 隔离根端到端 Rust 测试 + React/Vitest 垂直切片测试覆盖完整链路，用户可在交互桌面以隔离环境变量 `GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT` + `GPTACCOUNTKEEPER_CONFIG_ROOT` 启动 `npm run tauri dev` 做最终目视冒烟；
  - **Specta 选型踩坑（ADR-002）**：`specta 2.0.0-rc.28` 禁止导出 64 位整型（含 `serde_json::Value` 内部 `i64`），`keeper-core` 定义无 BigInt 的 `JsonValue`（数值用 `f64`）并在三态可空 patch 字段标注 `#[specta(optional, type = Option<String>)]`，壳层 `Builder` 启用 `.disable_serde_phases()` 避免生成冗余 `*_Serialize`/`*_Deserialize` 重复类型。
- **后续工单（不阻塞 P1）**：
  - **[F2]** P1 中 `accounts.remove` 目前仅删除 SQLite 账号行，未清理磁盘 Profile 目录；在 P3 实现 `ProfileManager` 时将 `profileAction`（`detach`/`archive`/`purge`）接入 `core_remove_account`。
  - **[F3]** Workspace 根化后构建产物位于根 `target/`，P4 改造发布链路时一并更新 `.github/workflows/windows-release.yml`（及 macOS 签名复核与 `ci.yml` 缓存/测试路径）中的旧 `app/src-tauri/target` 路径。
  - **[F4]** 当 `GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT` 环境变量生效时，在首次向导/目录选择处显示实际覆盖路径并提示修改该变量后重启（沿用 0.2.x 行为）。
  - **[F5]** `app/src/lib/__tests__/format.test.ts:80` 历史相对时间测试在实时时钟跨毫秒边界时偶发抖动，后续固定该用例时钟。
  - **[F6]** Windows `ipc.key` 权限收紧安全加固（目前沿用 0.2.x `icacls /inheritance:r /grant:r {identity}:(F)`）：后续以受保护 DACL 替换 `icacls` 子进程，验收条件为——恢复带显式 `BUILTIN\Users:(R)` ACE 的 `ipc.key` 后，其他本机用户的读权限必须被移除，或启动受阻。
  - **[F7]** Workspace 根化重解 `Cargo.lock` 后 Rust 侧 `tauri` / `tauri-plugin-*` 升至 `2.13` / `2.9` 等次版本，与 `app/package-lock.json` 中 `@tauri-apps/*`（`2.11` / `2.7`）存在次版本告警；统一留至 P4 升级/打包收尾时一并对齐。
- **下一窗口（P2）注意**：
  - `app/src-tauri` 中旧 `src/ipc/`、`src/agent/`、`src/commands.rs` 暂留树内至 P4 拆桥以维持存量单测全绿，P2 新增的系统/网络/邮件/套餐能力均直接落入 `crates/keeper-core` 并通过 `core_bridge.rs` 暴露 `tauri-specta` 命令；
  - P1 仅开启账号/分组/设置单进程读写，其余方法经 `agent_call` 显式返回 `NOT_IMPLEMENTED`，切勿重新接入旧 Node Agent 进程。

### P2 交接与 ADR-003（2026-12-04）
- **状态**：`DONE`（已通过四轮双边复审达成完全共识、全量门禁及 Windows 强杀 / Linux PGID 实测并正式收网）
- **改动摘要**：
  - **`process/` 进程树纳管**（`crates/keeper-core/src/process/{mod.rs,windows.rs,unix.rs}`）：Windows 落地创建时 `PROC_THREAD_ATTRIBUTE_JOB_LIST` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `IsProcessInJob` + fail-closed + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 宿主独持句柄模型，支持 Job 成员 PID 枚举、本机回环监听 TCP 端口探测（`GetExtendedTcpTable`）与隐藏控制台窗（`CREATE_NO_WINDOW`）；macOS/Linux 提供 PGID 纳管（明确边界：仅承诺有序退出回收；R1/R2 修复组长早退时按 `kill(-pgid, 0)` 持续回收残余孙进程并修正 Unix 用例 `Path::new("/bin/sh")` 类型，已在 WSL Linux 实跑通过）；
  - **`network/` 与 `mihomo` 编排**（`crates/keeper-core/src/network/` 共 11 个模块）：全程采用 **`yaml-rust2`**（零 `serde_yml`）生成与解析 Clash 配置并输出稳定确定性 JSON（R1 补齐 `Parser` 事件流展开前规模/深度/字节上限防护，防止小体积别名炸弹 OOM）；实现 `mihomo` 定位（含显式路径 → 数据目录 `data_root` 覆盖优先 → 只读资源根 `resource_root` → Clash Verge 目录）、端口冲突自动让路（主边车与测速/查套餐辅助控制口均自动让路，绝不按进程名强杀第三方 Clash Verge）、逐端口 TCP 就绪等待 + `PUT /configs` 204 就绪等待 + 进程早退即时失败；实现三种网络模式（直连 / 系统代理读取与手动覆盖 / 指定中转）、`groupPathPlan` 路径编译与纯 UDP 协议直连出站冲突检测、宿主机网络快照冷启动自动单飞刷新及 Unix `getifaddrs` 枚举；实现多订阅管理与提交前同一仓库锁内快照/引用并发校验（防覆盖并发导入节点）、无填充 Base64 订阅解码、`fetch_subscription_text` 传输错误脱敏（`e.without_url()` 避免暴露订阅令牌）、自定义代理批量导入/YAML/分享链接、节点独立测速按完成顺序流式回填（`FuturesUnordered` + 并发上限 5）、以及 Geo IP/时区/语言探测与代际缓存（`save_group_detected_region` 绑定 `WHERE id = ?3 AND proxy_id = ?4` 防换绑后在途结果污染、`preview_group_region` 与 `resolve_region_for_group` 均优先保留用户已保存语言且在缺语言时自动按本地时区映射回填落库）；
  - **`mail/`、TOTP 与 `reqwest` 查套餐/优惠**（`crates/keeper-core/src/mail/{totp.rs,otp_parser.rs,imap.rs,account_plan.rs}`）：实现 TOTP Base32 规范化（UTF-8 安全前缀判断）与 RFC 6238 6 位码；以 `async-imap` + `mail-parser` 替换手写 IMAP 客户端，落地连接测试与 `SharedInboxCoordinator` / `SharedInboxRegistry` 单飞共享轮询（支持 `INBOX` + `\Junk` 发现、多语言 OTP 与 iCloud/Cloudflare VERP 匹配、逐文件夹原子落盘消息与 UID 进度防跨文件夹断开丢码）；以 `reqwest`（`rustls`）实现 `PlanClient` 强制走指定代理、访问版本化路径 `ACCOUNTS_CHECK_PATH`（`/backend-api/accounts/check/v4-2023-04-27`）、空 `accounts` 安全返回 `None`、区分“明确无 Plus 活动”与“存在无法识别 Plus 活动回落查四券”、403 预热重试与 429 数字/HTTP-date `Retry-After` 共享限流短路，落库 `save_plan` 遇 403 保留上次可信 `plan_type`/`checked_at`（账号身份变更时清空），`set_cached_promo` 保留局部可判定四券并集语义；
  - **存储、核心、壳层与前端接线**：在 `storage/repository.rs`、`dto.rs`、`lib.rs`、`app/src-tauri/src/{lib.rs,core_bridge.rs}` 中补齐代理/订阅/分组区域/邮件设置/凭证/套餐表 CRUD 与 30 个 `tauri-specta` 命令，重生成 `app/src/ipc/coreBindings.ts` 并收口 `app/src/ipc/bridge.ts` 与 `app/src/test/harness.ts`；在分组创建/更新/删除后统一经 `tauri::async_runtime::spawn` 调度代理 `reconcile` 与自动地区探测并发布 `group.changed`，代理节点/订阅变更后向受影响绑定账号补发 `account.changed`，账号批查单飞槽配备 `Drop` 守卫。
- **实测证据 / ADR-003 补充**：
  - **Windows 强杀宿主自动化测试（必过项）**：`crates/keeper-core/tests/process_containment_windows.rs::hard_killing_host_reclaims_grandchildren_and_mihomo_standin` 通过——子测试进程作为宿主经创建时 Job 拉起带孙进程的测试目标与 `mihomo` 替身并验证 Job PID 集合与本机监听端口探测；测试进程以 `TerminateProcess` 强杀宿主（绕过 Drop）后，验证目标子进程、孙进程与 `mihomo` 替身全部自动退出；
  - **Linux PGID 实跑测试**：WSL Ubuntu 原生 Linux 工具链编译 `keeper-core` 并实跑 `leader_exiting_early_still_reclaims_grandchild_in_same_pgid` 及全量 51 项 Linux 库测试通过；
  - **核心移植单测全绿**：`cargo test --workspace` 与 `cargo test -p keeper-core --features specta --lib` 全过（`keeper-core` 53 lib 单测覆盖 TOTP UTF-8 非法输入、YAML 别名炸弹、无填充 Base64、订阅传输错误 URL 脱敏、Unix 网卡接口解析、`data_root` 覆盖优先、辅助控制口冲突让路、并发导入提交前校验、手工时区保留、换绑在途 Geo 拦截、自动时区本地语言回填、仅填语言首次/落库/重读二次解析三者一致、流式测速快节点先行、IMAP `EXAMINE Junk` 断开保留 INBOX 验证码、空工作区与未知 Plus 活动回落四券及 HTTP-date 429 短路、403 保留上次可信套餐等 + 3 `node_interop` 互操作测试 + 2 `process_containment_windows` 测试；`keeper-app` 143 单测含 `exported_typescript_bindings_are_up_to_date`）；
  - **全量门禁**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`npm run ipc:check`、`cd app && npm run typecheck && npx vitest run --maxWorkers=2 && npm run build`（34 文件 / 313 项全绿）均通过；
  - **ADR-003 选型与取舍备注**：`async-imap 0.11` 启用 `runtime-tokio` 原生兼容 Tokio `AsyncRead`/`AsyncWrite`（无需 `tokio-util` compat 包装）；直连模式 `reqwest::Client` 强制 `.no_proxy()` 防止宿主环境变量劫持直连与本机回环流量；HTTP-date `Retry-After` 直接复用现有 `time::format_description::well_known::Rfc2822`，不引入额外日期库；现有表结构未记录 `locale` 的来源，P2 保留已保存的非空语言，仅在缺失时自动补齐；直接恢复早期备份时，`Asia/Kolkata / en-US` 等历史组合也按此规则保留。
- **后续工单（不阻塞 P2）**：
  - **[F8]** 接码邮箱测试连接与设置保存复用已保存授权码时（历史逻辑见 `src/application/services.js:2217`，P2 沿用于 `crates/keeper-core/src/lib.rs:354`），目前仅核对用户名一致即复用；后续改为同时核对主机、端口、TLS 与用户名均一致才复用，目标端变化时要求重新输入授权码。
  - **[F9]** 分组编辑页会把自动探测的时区随每次保存一起提交（`app/src/pages/proxies/group-dialog.tsx:59`）。仅修改名称也会使分组变成手工时区，之后换绑节点会保留旧地区。编辑已有分组时仅提交用户改过的时区与语言字段，显式清空时仍传 `null` 以恢复自动探测。
- **下一窗口（P3a）注意**：
  - `KeeperCore` 已持有 `ProxyManager` 与 `SharedInboxRegistry`，P3a 落地 `cdp/` 与 `BrowserRun` 时直接复用 `process::launch`（返回 `ManagedProcess`）与 `ProxyManager` 实际入口：先调用 `ensure_running` 确保边车就绪，再调用 `proxy_for_node` 取节点本地代理地址，按需调用 `resolve_region_for_group` 获取时区/语言、调用 `get_mihomo_info` 查内核信息；
  - `accounts.checkPlans` 在 403 场景下仅更新 `check_detail` 并保留上次可信值，P3a Chrome 巡检拿到匹配当前账号的套餐结果时继续复用 `save_plan` 回填。

### P3a 交接与 ADR-004（2026-12-07）
- **状态**：`DONE`（已完成首轮自检修复及四轮双边复审达成 `READY_TO_CLOSE` 共识、全量 Rust/前端门禁与真实本机 Chrome 冒烟并正式收网）
- **改动摘要**：
  - **生产级薄 CDP 层**（`crates/keeper-core/src/cdp/{mod,client,endpoint,target,identity,network,manual}.rs`）：承接 P0 OOPIF 与 `Target.targetInfoChanged` 按 `targetInfo.targetId` 更新的竞态处理；`CdpClient` 实现单连接多路复用、`Target.detachedFromTarget` 即时拒绝在途命令、单入口总预算 `navigate_and_wait` 与基于 `watch::Receiver<bool>` 的 `wait_closed()` 断线速退；`HeadlessIdentityCache` 实现本机真实 Chrome 本地回环 UA-CH 探测、5 分钟 single-flight 缓存、`ProbeCleanup` RAII 清理与停机 `drain()` 排空；`IdentityBarrier` 先并发执行 5 项环境初始化并校验结果，全通过后再 `Runtime.runIfWaitingForDebugger` 并 `mark_ready`，任一失败写入 `AttachedTarget.error` 经 `wait_for_target` 向等待方传播；`ManualBrowser` 仅订阅 `Target.*`（零常驻 `Runtime`/`Network`/`Log`），采样与导航按需 attach→执行→detach；`network.rs` 提供 `(sessionId, requestId)` 响应体读取与按需 `Fetch` 逃生阀辅助；
  - **浏览器启动器、`BrowserRunRegistry` 与进程树归零**（`crates/keeper-core/src/browser/{mod,executable,profile_prefs,locks,environment,runs,launcher}.rs` + `process/{mod,windows,unix}.rs`）：新增 `ManagedProcess::is_tree_empty()`，Windows 强杀仅在确认 Job 成员归零时关闭句柄（超时或查询失败保留句柄交给 `close_failed` 指数退避复检）；`BrowserRunRegistry` 严格执行“先登记再启动 → CDP `Browser.close` 优雅落盘 → 等待树归零 → 超时强杀核验 → 未证归零隔离”，并以 `watch::channel(false)` 消除并发 `close()` 丢失唤醒，`attach_process` / `mark_running` 禁止回写已进入关闭流程的 Run；`launch_automation_with_close_reason` 在启动失败收尾时保留 `close_reason` 供上层区分抢占/主动关闭与真实启动故障；复用 `jiff = "0.2"` IANA TZDB 校验固定时区名称；
  - **纯浏览器脚本抽离与轻量业务迁移**（`crates/keeper-core/page-scripts/{chatgpt-health.js,chatgpt-promo.js}` + `browser/{page_scripts,health,promo,inspection,open_page,chrome_profile_import,temporary_windows}.rs`）：实现四态健康采样与 WAF 迟滞合并、`status_refresh_failure` 单账号终态判定、开启优惠检查遇未登录/WAF 标 `promo_stale=true`、`save_access_token_for_email` 相同明文复用原密文（不破坏并发 `save_plan` CAS）及 `should_backfill_plan` 身份核验后复用 `save_plan` 回填套餐；批量巡检按批次单次复用 `with_plan_proxy` 隧道；`OpenPageManager` 在同一 `sessions` 临界区内原子配对 `insert+mark_held` 与 `release_held+remove`、保持占位直至 `handle.close()` 完成、未抢占到已登记 Run 时非阻塞 `try_acquire_short` 立即返回 `RESOURCE_BUSY`、主动中止巡检不污染持久化观测；临时窗口完整落地 CRUD / Chrome & Edge 内核锁定 / 回收站 / 清理数据 / 出口探测 / 主页预设 / 本机 Chrome Profile 扫描与导入，`shutdown()` 经 `watch::Sender<usize>` 等待在途文件与导入任务收尾；
  - **存储、事件、壳层与前端桥接**：新增 `crates/keeper-core/src/events.rs`（`CoreEvent` 广播）与 `AGENT_DRAINING` 错误码，补齐 `account_status` / `account_environments`（乐观版本）/ `temporary_windows*` SQLite CRUD（同步修复 P2 遗留的 `binding_labels_for_proxy` 查询不存在的 `temporary_windows.name` 列的 SQLite bug）；所有对外返回或广播的完整 `AccountView` 统一回填 `page_open`；`app/src-tauri/src/core_bridge.rs` 新增 27 个 P3a `tauri-specta` 命令、核内事件转发（含 `tmp_*` Run 联动刷新 `temporaryWindows.changed`）、对齐全部前端 `OperationDto.kind` 字符串，并在 `CoreState::exit_all` 增加 `exiting: AtomicBool` 防止重复普通退出绕过首次 `shutdown_async()` 排空；同步更新 `app/src/ipc/coreBindings.ts`、`app/src/ipc/bridge.ts`、`app/src/test/harness.ts` 及 2 个历史前端测试断言，全程零回接旧 Node Agent。
- **实测证据 / ADR-004 口径**：
  - **本机真实 Chrome 冒烟与抢占回归**（`crates/keeper-core/tests/browser_chrome_smoke.rs`，2/2 全绿）：① Headless UA-CH 探测与 5 分钟缓存命中 + `IdentityBarrier`（UA / `navigator.webdriver === undefined` / `America/New_York`）+ 真实 Chrome 执行 `chatgpt-health.js` 与 `chatgpt-promo.js` 对接本地回环 Mock + 正常 CDP 关闭零残留 + `ManualBrowser` 有头启动/导航/关闭 + Windows Job Object 强杀回收归零；② 真实 Chrome 巡检触发 `browserRun.changed(state="launching")` 后分别执行 `open_page` 抢占与 `browserRuns.close` 主动关闭，验证返回 `skipped(held)` / `CANCELLED` 且保留原有健康与优惠观测；
  - **P3a 核心集成测试**（`crates/keeper-core/tests/p3a_browser_core.rs`，9/9 全绿）：覆盖 `BrowserRun` 预登记/并发关闭无挂起、`save_access_token_for_email` 同明文密文复用与 `save_plan` 身份回填、乐观锁与 IANA 时区拼写校验、临时窗口全生命周期与 Chrome Profile 导入、`IdentityBarrier` 初始化顺序与失败传播、WS 断线导航速退、单预算导航超时、停机拒绝身份探测、短任务占锁未登记 Run 时 `open_page` 立即返回 `RESOURCE_BUSY`、`status_refresh_failure` 与未确认优惠标 `promo_stale`；
  - **全量验收门禁**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（`keeper-app` 143 含 `exported_typescript_bindings_are_up_to_date`、`keeper-core` 60、`browser_chrome_smoke` 2、`p3a_browser_core` 9、`node_interop` 3、`process_containment_windows` 2）、`cargo test -p keeper-core --features specta --lib`（60/60）全绿；`app/` `npm run typecheck`、`npx vitest run --maxWorkers=2`（36 文件 / 324 用例，含 `chatgpt-health.test.ts` 6 项与 `chatgpt-promo.test.ts` 5 项）与 `npm run build` 全绿；
  - **ADR-004（一次性身份探测 Chrome 纳管口径）**：`probe_headless_identity` 仅使用一次性临时目录且无业务账号/临时窗口 Profile，已受 `process::launch`（Windows Job `KILL_ON_JOB_CLOSE`）托管、失败/取消由 `ProbeCleanup` 即时清理且停机由 `HeadlessIdentityCache::drain()` 等待退出与删目录；与原 Node 实现一致，不登记入业务 `BrowserRunRegistry`（避免向 UI `browserRuns.list` 注入无账号占位行与误触发隔离）。
- **后续工单（不阻塞 P3a）**：
  - 沿用既有 **`[F2]`**（`accounts.remove` 删除账号后的磁盘 Profile 清理，留待 P4 `ProfileManager` 收口）；
  - **[F10]** 关闭账号已打开网页的首个标签页后，若同一窗口仍有其他标签页存活，`is_page_open` 保持为真，但重复调用 `open_page` 因仅激活初始 `primary_target_id` 会返回“窗口正在关闭”（与旧 `src/openPage.js:126` 行为一致；位于 `crates/keeper-core/src/browser/open_page.rs:618`）。后续可在初始 target 消失时改选窗口内仍存活的页面 target 置前。
- **下一窗口（P3b）注意**：
  - 直接复用 P3a 已建成的生产级组件：`cdp/`（`CdpClient`、`IdentityBarrier`、`TargetRegistry` 含 `mark_failed` 错误传播、`network.rs` 的 `(sessionId, requestId)` 响应体读取与按需 `Fetch` 逃生阀）、`BrowserLauncher`（`prepare_account_spec`、`launch_automation` / `launch_automation_with_close_reason`、`launch_manual`）、`BrowserRunRegistry`、`AccountLockRegistry`（`core.account_locks()`）、`OpenPageManager`、以及 P2 的 `ProxyManager` / `SharedInboxRegistry` / `totp`；
  - `KeeperCore` 已具备 `events_tx`（`CoreEvent`）广播与 `shutdown_cancel`，新增业务事件在 `app/src-tauri/src/core_bridge.rs::ensure_event_forwarder` 会自动转发至前端；新增异步操作的 `OperationDto.kind` 务必逐字核对 `app/src/lib/operation-labels.ts` 与前端页面过滤常量，避免再次出现 `kind` 命名偏差；
  - 若 P3b 新增或修改 `dto.rs` / `core_bridge.rs` 导出类型，务必运行 `UPDATE_SPECTA_BINDINGS=1 cargo test -p keeper-app exported_typescript_bindings_are_up_to_date` 同步 `app/src/ipc/coreBindings.ts` 并保持 LF 换行。

### P3b 交接与 ADR-005（2026-12-08）
- **状态**：`DONE`（已完成多轮双边真实 Chrome 复审与最终封口确认，裁定 `可收网`，零 P0 阻断项）
- **改动摘要**：
  - **纯浏览器脚本抽离与前端单测**（`crates/keeper-core/page-scripts/{chatgpt-chat.js,chatgpt-relogin.js,icloud-hme.js}` + `app/src/page-scripts/__tests__/{chatgpt-chat.test.ts,chatgpt-relogin.test.ts,icloud-hme.test.ts}`）：抽离对话发送/流式状态/选择器可见计数、自动重登 DOM 信号读取与交互、以及 iCloud 隐藏邮件表单/弹窗操作脚本（`findFormFields` 支持 `field: "label" | "note"` 单字段居中，解决可滚动弹窗二次居中导致前字段坐标偏移）；
  - **交互登录、会话策略、自动对话与选择器自检**（`crates/keeper-core/src/browser/{session_policy.rs,login.rs,humanize.rs,chat.rs,selector_check.rs}`）：完成交互登录（`waiting_user` 阶段上报、普通留会话 vs `force=true` 清会话、首次登录成功后按配置复用页查优惠与关窗选项、防未完成误报）；完成拟人输入与自动对话（提交前 `baseline.generating` → `CHAT_BUSY` 防重入、延迟回显单次提交、排除本轮用户节点之前的历史回复、`generating` 观察/未观察双档流式稳定等待、`extract_next_question` 兼容无括号与方括号追问格式、关窗或会话断线即时 `PAGE_CLOSED` 释放账号锁、结构化历史落库）；完成选择器自检（`page` 只读降级与 `conversation` 增量回复检测、纳入 `loginIndicators` 探测、单事务 `persist_selector_health_observation` 持久化健康态并按需清 Token 与发事件）；
  - **自动重登**（`crates/keeper-core/src/browser/auto_relogin.rs`）：完成邮箱 → 密码/一次性验证码 → IMAP 共享收码 / TOTP 2FA → 会话验证全流程；非强制预检遇首页人机验证立即返回人工处理且绝不清除原 Cookie 与本地 Token；跨页跳转全程响应 `CancellationToken`；等待 IMAP 收码期间同步监听 `Target.detachedFromTarget` 与 `client.wait_closed()`，关单标签或整窗即时撤回当前 waiter（保留兄弟 waiter）并释放账号锁；邮件 OTP 提交后保留慢跳转等待窗，显式处理 Token 落库失败（计入 `failures` 同时保留已验证会话状态）；
  - **iCloud 隐私邮箱全功能与流式网络采集**（`crates/keeper-core/src/browser/icloud/{mod.rs,model.rs,browser.rs,manager.rs}` + `cdp/network.rs`）：完成 Apple 账号哈希防混号、三种申请模式、UTF-16 长度校验（label 100 / note 1000）、滚动 1 小时限额与 `-41015` / `/v2/hme/generate` 429 冷却（按服务端 `Retry-After` 下限 1 分钟，普通 503 仅报服务错误不记冷却）、提交前 durable intent 落盘、可滚动 OOPIF 表单逐字段居中填写、批量“停用 → 停用列表 → 永久删除”（去重上限 1000、支持取消与预订阅确认），并新增 `NetworkCollector::start_streaming` 流式模式避免常驻会话持续累积完整列表响应体；
  - **存储、壳层与前端接线**：在 `storage/repository.rs`、`dto.rs`、`lib.rs` 补齐对话/历史/iCloud SQLite CRUD 与业务入口，在 `app/src-tauri/src/core_bridge.rs` 新增 22 个 `tauri-specta` 命令并同步 `app/src/ipc/coreBindings.ts`、`app/src/ipc/bridge.ts`、`app/src/test/harness.ts`，全程零回接旧 Node Agent。
- **实测证据 / ADR-005（iCloud 丢回包核对方案 A）**：
  - **ADR-005（iCloud 方案 A 共识）**：`create()` 提交后丢回包进入 `reconcile_created` 时，若云端列表暂缺候选地址，保留 `pendingCreate` 与 `uncertain`（重启后再调 `create()` 仅查列表不重发，确保零重发）；独立 `sync()` 与定时 `tick() -> sync()` 在成功验收当前绑定账号完整云端列表后，对列表中不存在的 `pendingCreate` 清理未决状态、写入 `reconcile` 历史并重新排程，读取/校验/落盘失败则继续保留未决意图；`sync()` 释放忙锁后必发 `busy=false` 终态 `icloud.changed` 事件；
  - **真实受控 Chrome 集成测试全绿**（`crates/keeper-core/tests/p3b_chrome_automation.rs`，11/11 全绿）：覆盖双源 OOPIF（含可滚动弹窗）与同源 iCloud 全生命周期、丢回包核对零重发、`-41015` 与 `/v2/hme/generate` 429 冷却、批量删除、交互登录、自动对话（延迟回显单次提交、历史回复隔离、流式稳定等待、追问提取、关标签速退）、选择器自检（`page`/`conversation` 双深度与健康落库）及自动重登（跨页取消、IMAP 关窗/关单标签速退、慢跳转、Token 落库失败、非强制首页人机验证保留原 Cookie 与 Token）；
  - **最终门禁全绿**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --test-threads=1`（253/253，含 `keeper-app` 144、`keeper-core` 82、`p3b_chrome_automation` 11、`p3a_browser_core` 9、`node_interop` 3、`browser_chrome_smoke` 2、`process_containment_windows` 2）、`cargo test -p keeper-core --features specta --lib`（82/82）、`app/` `npm run typecheck`、`npx vitest run --maxWorkers=2`（39 文件 / 334 用例，含 3 个新增 P3b `page-scripts` 套件）与 `npm run build` 全部通过。
- **后续工单（不阻塞 P3b）**：
  - **[F11]** `app/src/pages/temporary-windows/temporary-windows-page.test.tsx` 在高并发负载下偶发默认 5 秒超时（单跑与独立重跑均通过）；
  - **[F12]** `app/src/pages/icloud/icloud-page.test.tsx` 批量删除用例在全量高负载下偶发默认 5 秒超时（单跑与独立重跑均通过）；
  - **[F13]** 手工将 `config/selectors.json` 配置为 `"sendButton": []` 时，选择器自检在启动 Chrome 前即返回明确指向 `selectors.sendButton` 的 `VALIDATION_FAILED`，不继续输出其余分组结果。
- **下一窗口（P4）注意**：
  - P4 直接基于 `KeeperCore` 已就绪的全部业务能力收口编排闭环：`locks`（已有 `AccountLockRegistry`，补齐交互抢占后台策略）、`resourceSlots`、`backgroundQueue`、`operations`（含后台 `tokio::spawn` `JoinError` 自动收口）、`scheduler` / `scheduleClock` / `rotation` / `statusMonitor`、`profileManager` / `profileMaintenance`、以及进程内 `prepare_update` 与有序 `drain_and_shutdown`；
  - P4 同步完成全量单进程切壳与拆桥（清理 `keeperStore.ts` 旧 Agent 断线/重连分支与 `app/src/ipc/generated.ts`，删除 `src/`、`contracts/`、`tools/chrome-launcher/`、`app/src-tauri/src/{ipc,agent}/` 与私有 Node/`.NET` CI 打包链），并逐一核销或归档历次交接记录中的 `[F1]`~`[F13]`（重点：`[F1]` 移除 `.NET`、`[F2]` `accounts.remove` Profile 清理、`[F3]` CI 根 `target/` 路径、`[F6]` Windows `ipc.key` DACL 加固、`[F7]` Tauri 前后端次版本对齐）。

### P4 交接与 ADR-006（2026-12-08 · 最终收网）
- **状态**：`DONE`（已完成自检、GPT 双边复审 R1 全量扫尾与三处分歧共识对齐、12.5 项阻断修复与回归测试补齐，以及 R2 封口复验——GPT 正式裁定 **`READY_TO_CLOSE`**，零 P0 阻断项，全部发布门禁绿灯）
- **改动摘要**：
  - **`KeeperCore` 编排闭环**（`crates/keeper-core/src/runtime/{mod,slots,operations,queue,scheduler,status_monitor}.rs` + `crates/keeper-core/src/profile/{mod,manager,maintenance}.rs` + `lib.rs`）：
    - `SlotManager`：工作槽 / Chrome 槽并发上限与启动间隔节流，交互优先，等待队列经 `oneshot::channel<ChromeSlotGuard>` 直接交付 RAII permit（被丢弃/取消自动归还零泄漏）；
    - `OperationRegistry`：持久化操作台账 + `spawn_tracked` 外层 `JoinError` 监督器（panic/abort 自动收口为 `failed` 并置 `blocks_update=false`）+ `wait_for_terminal` + 停机前 `flush()` / `seal()`；
    - `BackgroundQueue`：严格偏序（工作槽 → 账号锁 try-lock 失败立刻退还工作槽 → Chrome 槽）、`submit_mu` 原子去重与 `effective_source` 提升、事件驱动账号锁释放唤醒、`config_epoch`/`scheduler_epoch` 语义复验，注册 `AccountRun` / `StatusCheck` / `SelectorCheck` / `AccountRelogin` 四类处理器，并将批量 `inspect_accounts`（透传 `auto_relogin`）与 `relogin_accounts` 全量接入队列调度；
    - `SchedulerService` / `ScheduleClock` / `StatusMonitorService`：持久化恢复、逾期账号每账号最多补跑一次、定时巡检；无 Tokio 运行时上下文时不发布假运行态也不破坏已有巡检任务；
    - `ProfileManager` / `ProfileMaintenanceService`：全盘边界校验（`is_reparse_or_symlink` 覆盖 Windows junction、`canonicalize` 校验 `profiles` / `profiles-archive` / `profile-trash` 真实工作区边界）、`create_new` 临时文件安全替换 `.keeper-archive.json` 与失败回滚、`accounts.remove` 全三态（`detach`/`archive`/`purge`）账号排他锁保护 + `spawn_blocking` 异步卸载；
    - 进程内 `prepare_update(commit)` 与有序 `drain_and_shutdown(preserve_scheduler)`：停准入（含维护暂停、临时窗口与 iCloud `set_draining`）→ 等队列/操作/维护收敛 → 复检 `blockers.is_empty()` → 严格校验更新前数据库备份（保留最近 3 份 `pre-update-*.db`）与 `checkpoint_truncate().busy == 0`（任一步失败事务回滚）；`drain_and_shutdown` 未收敛时返回 `RESOURCE_BUSY` 且不封口操作表。
  - **全量单进程切壳与前端收口**（`app/src-tauri/src/{core_bridge,lib,instance,paths,update}.rs` + `app/src/{ipc,store,lib,pages}/`）：
    - `CoreState` 全量托管 `Arc<KeeperCore>`，核内事件转发协程仅持 `Weak<KeeperCore>` 并由 Rust 直接同步托盘调度菜单与 tooltip；
    - 全部会启动 Tokio 任务/定时器或阻塞磁盘 I/O 的命令改为 `pub async fn`，全部写入口统一前置 `core.ensure_not_draining()`；
    - 更新与退出改用单一 `AtomicU8` 生命周期状态机（`IDLE` / `UPDATING_CANCELLABLE` / `UPDATING_COMMITTED` / `EXITING`），下载期允许取消退出、提交后拒绝普通退出并保留 `force=true` 强退逃生通道；排空或安装失败后经 `reopen_core_after_failed_update` 自动重开核心并广播连接与 bootstrap；
    - 删除 `app/src/ipc/generated.ts`、`app/src-tauri/src/{ipc,agent,commands.rs,state.rs}` 与 `app/src-tauri/examples/`；`app/src/ipc/{bridge,types}.ts` 全量直连 `coreBindings.ts`（零 `agent_call`、零 `setSchedulerTrayState`），清理 `keeperStore.ts` 旧 Agent 断线/重连分支，将 `customProxyInput.js` 迁入 `app/src/lib/custom-proxy-input.ts` 并解除前端测试对根目录 `contracts/` 与 `ajv` 的依赖。
  - **彻底拆桥与四平台打包/CI 改造**：
    - 删除根目录 `src/`、`contracts/`、`tools/chrome-launcher/`、`test/`（`page-scripts` 单测已在 `app/src/page-scripts/__tests__/` Vitest 全覆盖）、根目录 `package-lock.json`、`crates/keeper-core/tests/node_interop.rs`（替换为纯 Rust `storage_compat.rs`）及 5 个旧 Node 辅助脚本；
    - 更新根 `package.json`、`build/runtime-versions.json`、`app/src-tauri/tauri.release.conf.json`、`scripts/{download-release-runtime,stage-release,verify-package,collect-tauri-artifacts,verify-release-version}.mjs`、`scripts/{stage-windows-release,build-local-release,publish-windows-release}.ps1`：仅打包 `mihomo` + `config/selectors.json` + `licenses/` + `SHA256SUMS`，`verify-package.mjs` 强制浏览器黑名单（含 `bin/chromium`/`bin/chrome.exe`）与按 RID 精确 8 文件白名单；
    - 更新 `.github/workflows/{ci,windows-release}.yml`：移除 `.NET 10 SDK`、`chrome-launcher` 与私有 Node 24 矩阵，`ci.yml` 增加 `frontend-dist` 产物传递、`linux-x64` 安装 `xvfb`，`windows-release.yml` 全面切至根 `target/`；
    - 更新 `README.md`、`THIRD_PARTY_NOTICES.md`、`SOURCE.md`。
- **前序工单 `[F1]`–`[F13]` 最终核销台账**：
  - **`[F1]` 已核销**：彻底移除 `tools/chrome-launcher/` 与两处 workflow 的 `.NET 10 SDK` / `dotnet publish`。
  - **`[F2]` 已核销**：`accounts.remove`（`core_remove_account` → `KeeperCore::remove_account_with_action` → `ProfileManager`）完整实现 `detach`/`archive`/`purge`、共享 Profile 保护、账号级排他锁与 `spawn_blocking`。
  - **`[F3]` 已核销**：`.github/workflows/{ci,windows-release}.yml`、`scripts/collect-tauri-artifacts.mjs` 等全量切换至根 `target/`。
  - **`[F4]` 已核销**：`FirstRunWizard` 在 `GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT` 生效时展示实际覆盖路径与重启说明。
  - **`[F5]` 已核销**：`app/src/lib/__tests__/format.test.ts` 固定测试时钟，消除毫秒边界抖动。
  - **`[F6]` 已核销**：`crates/keeper-core/src/storage/sealing.rs` Windows 受保护 DACL 原生收紧，并通过 `windows_protected_dacl_strips_explicit_builtin_users_read_ace` 实测移除显式 `BUILTIN\Users:(R)` ACE。
  - **`[F7]` 已核销**：`app/package.json` & `app/package-lock.json` 中 `@tauri-apps/*` 与 Rust `Cargo.lock` 次版本全面对齐（`2.13.0`/`2.9.0`/`2.7.3`/`2.4.0`）。
  - **`[F8]` 已核销**：接码邮箱配置保存与连接测试要求主机/端口/TLS/用户名全匹配才复用旧授权码，回归用例 `p4_f8_imap_saved_password_requires_full_endpoint_match` 通过。
  - **`[F9]` 已核销**：`GroupDialog` 仅提交用户改动的时区/语言增量字段，新增 `app/src/pages/proxies/group-dialog.test.tsx` 通过。
  - **`[F10]` 已核销**：`OpenPageManager` 在初始 `primary_target_id` 关闭时自动回退激活窗口内仍存活页面 target。
  - **`[F11]` 已核销**：`temporary-windows-page.test.tsx` 补齐显式超时裕量，稳定通过。
  - **`[F12]` 已核销**：`icloud-page.test.tsx` 批量删除用例补齐显式超时裕量，稳定通过。
  - **`[F13]` 按设计保留**：手工将 `config/selectors.json` 置为空数组时启动 Chrome 前即 fail-fast 返回明确字段级 `VALIDATION_FAILED`，属预期校验行为。
- **最终发布门禁实测证据**：
  1. **编译、Lint 与全量测试全绿**：
     - `cargo fmt --all -- --check`：PASS；`cargo clippy --workspace --all-targets -- -D warnings`：PASS（0 warnings）；
     - `cargo test --workspace -- --test-threads=1` 全绿：`keeper-core` lib **97/97**、`keeper-core --features specta --lib` **97/97**、`keeper-app` lib **44/44**（含 `exported_typescript_bindings_are_up_to_date`）、`p4_runtime_orchestration` **9/9**、`storage_compat` **3/3**、`process_containment_windows` **2/2**、`browser_chrome_smoke` **2/2**、`p3a_browser_core` **9/9**、`p3b_chrome_automation` **11/11**；
     - 前端：`cd app && npm run typecheck && npx vitest run --maxWorkers=2 && npm run build` 全绿（**40/40 文件、337/337 用例**）。
  2. **体积与包安全门禁**：`verify-release-version.mjs 0.2.21` 通过；`stage-release.mjs` 产出 `release-resources` 共 **8 个文件 + `SHA256SUMS`，总大小 45.37 MB**（原 160 MB → 45.37 MB）；`verify-package.mjs` 正向通过，且分别注入 `bin/chromium` 与白名单外 `extra.txt` 均以退出码 1 拒绝；零管理端口监听、零 Node/Chromium/C# 残留。
  3. **存量 0.2.21 隔离升级冒烟与 Windows 强杀宿主验收**：
     - 隔离数据根 + 隔离配置根 0.2.21 真实 Node 密文夹具（`p4_isolated_0221_upgrade_smoke_if_fixture_provided`）全绿：账号/分组/代理/临时窗口/iCloud/会话集/小数分钟设置（`120.5`/`0.5`）完整无损加载，4 类密文均正常解密，Profile 扫描与缓存清理正常；
     - `process_containment_windows::hard_killing_host_reclaims_grandchildren_and_mihomo_standin` 通过：`TerminateProcess` 强杀宿主进程后，全部受管子/孙进程与 `mihomo` 替身均自动退出，零残留。
- **ADR-006（P4 双边复审收网口径）与后续非阻断优化工单 `[F14]`–`[F23]`**：
  - **`[F14]`**（原 `[R1-16]` / `[R1-6]` 后半）：普通有序退出维持 WAL `checkpoint_truncate` 关闭数据库（与 0.2.21 `main.js` 一致）；如需退出前额外备份 DB 可作为后续独立增强。
  - **`[F15]` 已核销**（原 `[R1-17]`）：8 处残留“后台服务”前端提示文案已统一更新为“本地核心”单进程表述。
  - **`[F16]` 已核销**（原 `[R1-18]`）：`docs/RELEASE_LOCAL.md` 已同步为单进程 Rust/Tauri、`mihomo` 与 `verify-package.mjs` 检查流程（移除旧 `.NET`/`Node` Agent 步骤）。
  - **`[F17]`**（原 `[R1-19]`）：`app/src/store/keeperStore.ts` 中少量为旧测试桩兼容保留的冗余字段/注释可按需精简。
  - **`[F18]` 已核销**（原 `[R1-20]`）：路线图状态更新与 `[F1]`–`[F13]` 台账核销（已于本次收网归档闭环）。
  - **`[F19]`**（原 `[R1-13]`）：逾期恢复维持 0.2.21 行为（每账号最多补跑一次、FIFO 入队由槽位与启动间隔消化，补跑完成后下一周期使用 `interval ± jitter`）；若后续需要额外启动期交错抖动可单独规划。
  - **`[F20]`**（原 `[R1-14]`）：定时 `StatusMonitor` 巡检维持 0.2.21 行为（仅用户在“一键巡检”明确勾选自动重登时经队列透传 `auto_relogin=true`）；后台定时自动重登作为独立产品需求留待后续评估。
  - **`[F21]` 已核销**（R2 补充）：`SchedulerService::start`（`crates/keeper-core/src/runtime/scheduler.rs`）已改为先校验 Tokio 运行时上下文并加 `lifecycle_mu` 序列化、先就绪 `running` / 持久化开关与 `queue.bump_scheduler_epoch()` 再调用 `clock.start()`，回归测试 `p4_f21_scheduler_start_runs_already_overdue_account_and_reschedules` 多轮验证通过。
  - **`[F22]` 已核销**（R2 补充）：`OperationRegistry` 新增与 `stop_admission()` 共锁的原子 `try_spawn_tracked`，`app/src-tauri/src/core_bridge.rs` 的 `run_proxy_operation`（`spawn_proxy_operation_inner`）与 `core_proxies_test_all` 均纳入 `operations.wait_active_tasks` 与 `blocks_update`（代理写操作），回归测试 `p4_f22_try_spawn_tracked_blocks_update_and_rejects_after_commit` 与 `f22_proxy_operation_blocks_update_and_rejects_after_commit` 通过。
  - **`[F23]` 已核销**（R2 补充）：`.github/workflows/ci.yml` 中 `linux-x64` 第二条 `cargo test -p keeper-core --features specta --lib` 已补齐 `xvfb-run -a`。
  - **`[F24]` 已核销**：`docs/RELEASE_LOCAL.md` 已将旧“五处 Tauri 版本”修正为与 `verify-release-version.mjs` 对齐的六处版本（含 `crates/keeper-core/Cargo.toml`）。
  - **`[F25]`**：其余历史 `operations.spawn_tracked` 调用点（Profile 维护、账号查询、`spawn_tracked_json` 等）仍采用“外部 `ensure_not_draining()` + 非原子 `spawn_tracked`”，均已受 `wait_active_tasks` / `blocks_update` 保护，后续按需统一迁至 `try_spawn_tracked`。

<!-- 后续阶段按如下格式追加：
### P0 交接（YYYY-MM-DD）
- **状态**：DONE
- **改动摘要**：...
- **实测证据 / ADR 补充**：...
- **下一窗口（P1）注意**：...
-->
