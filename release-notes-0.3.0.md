# ChatGPT Account Keeper 0.3.0

- **单进程 Rust + Tauri 架构全面重构**：彻底移除私有 Node.js 24 运行时、`playwright-core`、跨进程 Named Pipe/UDS IPC v1 与 C# `chrome-launcher`（以及 `.NET` 依赖），自有核心全部收敛至 `keeper-core` 单进程运行，分发资源体积由 ~160 MB 精简至 ~45 MB。
- **原生薄 CDP + 纯浏览器脚本**：改为 Rust 原生薄 CDP 驱动本机真实 Google Chrome（临时窗口可选本机 Microsoft Edge），完整支持账号登录、自动对话、状态与优惠巡检（含套餐自动回填）、自动重登（IMAP/TOTP）、选择器自检与 iCloud 隐私邮箱（OOPIF 零重发核对与 `-41015` 冷却）。
- **进程树纳管与更新安全增强**：Windows 原生创建时 Job Object 宿主独持句柄（强杀宿主自动回收全部受管 Chrome 孙进程与 `mihomo` 边车），POSIX 采用 PGID 有序退出回收；新增更新前数据库备份与在途任务排空保护、以及 `ipc.key` 坏钥/缺钥 Fail-Closed 阻断与 Windows 受保护 DACL 权限收紧。
- **体验与存量平滑升级**：完全兼容 `0.2.x` 存量 `keeper.db`（Schema v1..v19 含特例 v14）与 `ipc.key` 四类密文，支持覆盖升级无损迁移；窗口关闭到托盘改为纯隐藏（`hide`），保留编辑中的表单草稿与滚动位置；调度器状态由核心直推托盘同步。
