# Handoff Log（`E:\GptAccount`）

## DO 节点池（DigitalOcean 多账号独立 Profile 管理与节点池原生集成）

- **状态**：待 R1 跨模型复审
- **开发日期**：2026-12-21
- **基线提交**：`f0c7d85`（`feat(vps): deploy and manage self-hosted VPN nodes from the Run sidebar`）
- **初版提交**：（待下方提交后补全）

### 本阶段落地范围

1. **存储与安全（SQLite Schema `v23` + AES-256-GCM 密封）**
   - 新增迁移 [v23.sql](file:///E:/GptAccount/crates/keeper-core/migrations/v23.sql)：`do_pool_settings`、`do_pool_presets`、`do_accounts`、`do_snapshots`、`do_droplets`（含 `proxy_nodes` 删除联动触发器 `do_droplet_release_deleted_proxy`）、`do_pool_runs`。
   - [sealing.rs](file:///E:/GptAccount/crates/keeper-core/src/storage/sealing.rs) 新增独立 HKDF 域 `keeper/do-pool-secrets/v1`，对 DO 账号 `apiToken` 与 Preset 敏感凭据做行级 AAD 加密，并纳入主密钥重置清理事务。
   - [repository.rs](file:///E:/GptAccount/crates/keeper-core/src/storage/repository.rs) 将非注销 `do_accounts.proxy_id` 纳入代理节点引用保护与绑定标签展示。

2. **后端业务核心（`crates/keeper-core/src/do_pool/` + `proxy_manager/do_pool.rs`）**
   - **预设密钥三来源**：纯 Rust 本地一键生成（RFC 7748 X25519 Reality 密钥对 + `rcgen` ECDSA P-256 自签证书与 SHA-256 指纹）、一键从「VPS 自建节点」克隆、手动导入/兼容旧 `do-accounts.json`（缺失 `publicKey`/`certFingerprint` 自动推算补全）。
   - **每账号独立浏览器 Profile**：复用 `BrowserLauncher::launch_manual` 与 `BrowserRunRegistry`，按需懒创建 `do-profiles/<account_id>`，支持 Chrome/Edge 内核、独立出口代理与自动/固定时区语言，一键直达控制台 Droplets / API Tokens / Billing / 账号注销页；已开窗时点击快捷入口平滑导航聚焦；接入 `KeeperCore` 优雅停机与安全清理。
   - **纯 Rust DigitalOcean API v2 并发编排**：支持账号代理/跟随网络/直连三种 API 路由；并发同步配额/余额/快照/实例/残留临时母机；免 SSH 自动建母机快照（自动记录 Preset 密钥指纹，支持过期检测）；多账号并发分批拉起（>10 台自动 10 台/批间隔 2s，支持按号配置/总台数/统一台数，支持快照/指定快照/cloud-init 三模式）；一键销毁停费（单号失败不中断其余账号，5 秒后自动复核归零）；单台销毁并同区补开换 IP。
   - **本程序「分组与代理」原生联动**：批量原子导入 VLESS / 可选 Hy2 至自定义代理节点，销毁实例时自动清理未被分组/窗口/中转引用的关联代理节点。
   - **三大交付物与 Clash 同步**：IP 列表（纯文本 / Clash JS 数组 / CSV 明细）、JSON 账号列表（脱敏清单 / 节点交付 JSON / 完整迁移 JSON 二次确认）、完整自包含 Clash 扩展覆写脚本（不含服务端私钥，保留 `include-all` 防污染与可选独立策略组），支持 **整体覆盖** 与 **仅替换 IP 数组** 两种本机 Clash `Script.js` 同步模式（SHA-256 冲突检测、`.js.bak` 自动备份、`node --check` 语法检查与异常回滚）及完整目录打包导出。

3. **壳层桥接与独立前端页面**
   - [core_bridge.rs](file:///E:/GptAccount/app/src-tauri/src/core_bridge.rs) 注册 26 个 `tauri-specta` 强类型命令并生成 [coreBindings.ts](file:///E:/GptAccount/app/src/ipc/coreBindings.ts)。
   - 侧边栏「运行」分组新增「DO 节点池」（`app/src/pages/do-pool/`）：顶部 4 格概览与实时费用估算、DO 账号卡片（含快捷控制台菜单与安全注销向导）、节点池实例表（筛选/批量导入代理/批量销毁/单台换 IP）、实时脱敏日志与历史、交付抽屉。

### 自检 Review 修复记录

1. `browser.rs`：已开窗账号点击快捷控制台子页（API/Billing/注销页）时改为平滑导航聚焦已有窗口，避免误报 `ALREADY_OPEN`。
2. `manager.rs`（`up`）：单账号分批创建（>10 台）中后续分批失败时，保留已成功提交的前序批次并继续轮询其公网 IP，防止已计费实例失联。
3. `manager.rs`（`build-snapshots`）：目标区域存在多个快照时，只要存在任一未过期快照即跳过，避免被旧过期快照误触发重建。
4. `manager.rs`（`down`）：云端查询某账号同标签为 0 台时，同步清理本地陈旧缓存行，防止界面残留已外部删除的幽灵实例。
5. `do-pool-page.tsx`：编辑与安全注销弹窗改为按账号 ID 派生实时视图，避免清理实例/删除快照后弹窗内计数滞后。
6. `do-artifacts-drawer.tsx`：切换批次筛选时自动重置已解锁的完整明文 JSON 缓存。

### 自动化验证结果

- `cargo test -p keeper-core --lib -j 2`：145 passed, 0 failed（含 5 个 `do_pool` 单元测试与 6 个迁移测试）
- `cargo test -p keeper-app --lib -j 2`：47 passed, 0 failed（含 `exported_typescript_bindings_are_up_to_date`）
- `npm run typecheck` (`tsc --noEmit`)：0 errors
- `npm run test` (`vitest run`)：43 test files / 383 tests passed
- `npm run build` (`vite build`)：通过

### 后续工单登记

- （暂无，待 R1 复审后视分诊结果登记 `[F*]`）
