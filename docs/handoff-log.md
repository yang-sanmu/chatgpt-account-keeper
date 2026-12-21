# Handoff Log（`E:\GptAccount`）

## DO 节点池（DigitalOcean 多账号独立 Profile 管理与节点池原生集成）

- **状态**：已完成（用户确认在 R2 唯一 P0 `[B05-R2]` 修复并本地测试通过后直接收网）
- **开发日期**：2026-12-21
- **基线提交**：`f0c7d85`（`feat(vps): deploy and manage self-hosted VPN nodes from the Run sidebar`）
- **初版提交**：`27c1c4d`（`feat(do-pool): integrate DigitalOcean multi-account & node pool page`）
- **R1 修复提交**：`ed777fb`（`fix(do-pool): resolve R1 review blocking items B01-B15`）
- **R2 P0 定向修复提交**：`71e60db`（`fix(do-pool): guard JSON import with global lifecycle write lease (B05-R2)`）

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

### R1 跨模型复审分诊与修复记录

R1 全量复审（目标 `27c1c4d`）共提出 15 项阻断项（`[B01]`–`[B02]` 为 P0，`[B03]`–`[B15]` 为强 P1）与 10 项非阻断后续工单（`[F1]`–`[F10]`）。逐项按分级阻断标准核验后：
- **接受修复（15/15）**：`[B01]`–`[B15]` 全部确认为真实 P0 / 强 P1 缺陷，已在本轮一次性闭环修复并补齐自动化回归用例：
  - `[B01]`（P0）：`DoPoolDownInput` 新增显式 `mode`（`"by_tag" | "by_droplets"`），后端拒绝空目标精准销毁退化为全量；前端打开“销毁选中”确认框时冻结目标 ID 列表，确认前若目标变化/消失则拒绝提交。
  - `[B02]`（P0）：`proxy_manager/do_pool.rs` 遇到已存在的外部/VPS 同配置 `custom_*` 节点时仅统计 `skipped` 且不写入 `imported_*_node_id`，Down 自动清理绝不误删非 DO 创建节点。
  - `[B03]`（强 P1）：本期统一单受管池标签；Up 取消独立临时标签覆盖并校验不可偏离 `default_tag`；存在非临时母机受管实例时禁止修改 `default_tag`；构建快照完成刷新改用 `do_account_replace_snapshots`，不再清空 `do_droplets` 或将列表失败静默转空。
  - `[B04]`（强 P1）：Down 的 5 秒归零复核扩展覆盖精准销毁（`get_droplet_optional`）与 `vpn-mother-tmp` 临时母机，分别追踪 `still_present` / `verify_failed` / `failed_accounts`；仅全部确认消失且零失败/未取消时才宣告费用 `$0/小时` 并清理对应缓存与代理。
  - `[B05]`（强 P1）：`DoPoolManager::try_reserve` 改为任务入队前原子占位并按账号范围做写/同步互斥；构建快照期间前端隐藏“清理残留母机”警告并在后端拒绝清理临时母机，同时阻断占用账号的删除/关键凭据改动/删快照。
  - `[B06]`（强 P1）：`by_tag` Down 获取并发许可后及每次 DELETE 前检查 `CancellationToken`（且主标签已删除后中途取消仍纳入复核）；`by_droplets` 取消后仍复核清理已下发目标；`recreate` 新机创建响应即落库；构建快照取消时明确列出仍在计费的临时母机 ID。
  - `[B07]`（强 P1）：`build-snapshots` 拆分统计 `skipped_existing`、`create_failed`、`mother_cleanup_failed`；无成功任务且存在创建失败时返回失败；仅 `delete_droplet` 返回 `Ok` 时才打印“已销毁临时母机”；校验 `do_tag_snapshot_preset` 影响行数 `> 0`。
  - `[B08]`（强 P1）：`DoPoolUpInput` 新增显式 `count_mode`（`"per_account" | "total" | "uniform"`），前后端同步强校验正整数与上限（总台数 `1..=2000`、每号 `1..=500`），清空输入框或填 `0` 禁用提交且后端拒绝回落账号默认数量。
  - `[B09]`（强 P1）：`Up` 改用唯一批次标签 `batch-MMdd-HHmm-<6hex>`，记录每个账号本次 POST 返回的 `created_ids` 集合，轮询就绪统计、元数据更新与自动导入严格限定在本次 `created_ids` 内。
  - `[B10]`（强 P1）：`compute_preset_key_fingerprint` 纳入 `uuid` 与 `hy2_pass`；自动选快照优先匹配当前预设指纹并拒绝明确过期的快照；代理导入、交付物渲染与交付 JSON 按实例真实 `preset_id` 解析，混用多预设时明确拒绝；删除仍在被实例/快照引用的预设予以拦截。
  - `[B11]`（强 P1）：`recreate` 改为先按旧实例真实 `region`、`use_cloud_init` 与 `preset_id` 完成前置校验，通过后再销毁旧机；新机超时未就绪/无 IP 时返回 `TIMEOUT` 错误而不伪报完成。
  - `[B12]`（强 P1）：`recreate` 保留 `remove_do_droplet_proxies` 返回的已被分组/窗口引用的原代理节点 ID，新机就绪后通过 `existing_id_overrides` 原位更新连接配置并迁移绑定至新实例，同步导入失败直接报错不再吞错。
  - `[B13]`（强 P1）：`proxy_manager/do_pool.rs` 完整对齐 `vps.rs` 的 `attempt` 模式（`apply_vps_routes` + 取消检查 + 仓库乐观锁 + 事务统一失败回滚），强制校验每条 `UPDATE do_droplets` 影响行数 `== 1`，`remove_do_droplet_proxies` 统一纳入 `lifecycle_lock` 异步互斥。
  - `[B14]`（强 P1）：`DoApiClient::new` 显式调用 `.no_proxy()` 再按需挂载代理；`inherit` 模式复用 `ProxyManager::with_subscription_http_proxy` 完整支持直连旁路、系统代理 HTTP/SOCKS5 桥接、不可用报错与中转节点；`account_proxy` 绑定代理不可用时明确报错。
  - `[B15]`（强 P1）：`DoArtifactsDrawer` 接收源数据指纹 `dataVersion`，在源数据或筛选条件变化及渲染失败时立即失效旧结果、同步预览与已解锁完整 JSON 缓存，重新生成完成前禁用复制与导出入口。
- **不阻断转后续工单（10/10）**：`[F1]`–`[F10]` 均按收敛规则登记如下，不作为本阶段封口阻断项。

### R2 复审定向修复（唯一 P0：`[B05-R2]`）

R2 复审确认 `[B01]`–`[B15]` 中 14 项已关闭，仅 `[B05]` 存在一处 P0 阻断（`[B05-R2]`：`do_pool_import_json` 同名覆盖绕过任务互斥，导致 7 账号并发排队 Down 期间可切换排队账号 Token 引发跨账号误删），并新增 5 项非阻断工单 `[F11]`–`[F15]`。本轮仅针对唯一 P0 完成最小必要修复：
- **`[B05-R2]`（P0）**：
  - `crates/keeper-core/src/do_pool/manager.rs`：`KeeperCore::do_pool_import_json` 在进入任何仓库写入前，复用 `DoPoolManager::try_reserve` 申请全局短时写占位（`action = "import-json"`, `is_write = true`, `account_ids = None`），通过 RAII `ScopedDoLease` 确保正常返回或异常返回均自动释放；任意 DO 活跃任务期间直接冲突拒绝，`settings` / `preset` / `accounts` 均不会被提前写入。
  - `app/src/pages/do-pool/do-pool-page.tsx`：`activeActions.length > 0` 期间禁用页面「导入 JSON」入口（后端互斥仍独立生效）。
  - `crates/keeper-core/src/do_pool/tests.rs` & `app/src/pages/do-pool/do-pool-page.test.tsx`：新增 7 账号并发排队 Down + 同名 JSON 覆盖阻断真实编排 Mock 回归用例（验证活跃期间覆盖被拒、原始凭据与默认标签保持不变、7 次 DELETE 均未使用替换凭据、任务结束及异常 JSON 失败后均正常释放占位并恢复导入）及前端禁用断言。

- **自动化验证结果（最新）**
  - `cargo test -p keeper-core --lib -j 2`：151 passed, 0 failed（含 11 个 `do_pool` 单元/编排回归测试与 6 个迁移测试）
  - `cargo test -p keeper-app --lib -j 2 exported_typescript_bindings_are_up_to_date`：通过（[coreBindings.ts](file:///E:/GptAccount/app/src/ipc/coreBindings.ts) 已同步）
  - `npm run typecheck` (`tsc --noEmit`)：0 errors
  - `vitest run src/pages/do-pool/do-pool-page.test.tsx`：7 passed, 0 failed
  - `npm run build` (`tsc --noEmit && vite build`)：通过

### 后续增强与遗留项收口（Debian 13 + 免快照默认 + 临时统一区域 + F1/F4/F7/F11/F12 + DO warning 透传）

1. **Debian 13 镜像与数字快照 ID 修复（沿用本地未提交修复）**：`debian-12-x64` 映射升级为 `debian-13-x64`，数字快照 ID 以 JSON 整数发送至 `/v2/droplets`，补充无效镜像错误提示。
2. **免快照（`cloud_init`）设为默认与推荐**：新增账号、后端缺省及 JSON 导入缺省 `snapshotId` 均默认 `cloud_init`，弹窗下拉将免快照置顶并标为推荐。
3. **批量拉起支持「临时统一区域」**：`DoPoolUpInput` 新增 `region_override: Option<String>`，拉起弹窗新增「临时统一区域」下拉（仅本次生效，留空跟随各账号自身区域）。
4. **DO `warning` 状态解析与提示优化**：`DoApiAccount` 解析 `status_message`，同步云端状态日志直接透传 DigitalOcean 官方原因；UI 将 `DO warning` 由红色降级为琥珀色提醒徽章并与锁号区分。
5. **已修复高优工单**：`[F1]`、`[F4]`、`[F7]`、`[F11]`、`[F12]` 均已修复并补齐自动化回归用例。

### 后续工单登记

- `[F1]` ~~总台数模式在账号创建失败后向后续有余量账号动态补位或展示缺额说明（`manager.rs`）~~（已修复）
- `[F2]` 兼容旧 `do-accounts.json` 中数字型 `snapshotId` 导入（`store.rs`）
- `[F3]` JSON 导入前先校验根对象与 `accounts` 数组结构再落盘设置/预设（`store.rs`）
- `[F4]` ~~统一账号普通编辑设为 `closed` 与安全注销向导的清空 Token 归档语义（`do-account-dialog.tsx` / `store.rs`）~~（已修复）
- `[F5]` 账号删除后 Profile 清理失败重试入口及浏览器 `close_failed` 状态交互完善（`manager.rs` / `browser.rs` / `do-pool-page.tsx`）
- `[F6]` 切换出口或自动环境策略时清理旧探测时区/语言/出口缓存（`store.rs` / `browser.rs`）
- `[F7]` ~~统一实例状态统计、筛选空结果文案与交付过滤语义（`manager.rs` / `artifacts.rs` / `do-pool-page.tsx`）~~（已修复）
- `[F8]` Clash 异常回滚磁盘错误反馈及 `ips_only` 模式新增 IP 区域显示优化（`artifacts.rs`）
- `[F9]` 完整迁移 JSON 导出区分未配置 Token 与读取失败并明示导出范围（`store.rs` / `do-artifacts-drawer.tsx`）
- `[F10]` 持续补齐端到端编排测试、修正迁移模块历史 v21/v22 注释及维护交接文档（`do_pool/tests.rs` / `migrations.rs` / `docs/handoff-log.md`）
- `[F11]` ~~Down 空目标反馈及复核 GET 期间收到取消时的最终取消状态合并（`manager.rs`）~~（已修复）
- `[F12]` ~~活动任务表保留真实 `run_id` 并兼容按 `OperationDto.id` 或 `action` 取消（`manager.rs`）~~（已修复）
- `[F13]` 统一拒绝空白 `countMode`，保持 IPC 与页面枚举校验一致（`manager.rs`）
- `[F14]` 交付物与交付 JSON 先为每台实例解析有效预设再判断是否允许单模板交付（`artifacts.rs` / `store.rs`）
- `[F15]` 将交付抽屉数据版本过期响应保护扩展至 `clashSyncPreview` 与完整 JSON 导出请求（`do-artifacts-drawer.tsx`）
