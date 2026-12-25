//! P4 编排闭环核心集成测试：
//! - `OperationRegistry::spawn_tracked` 与 `BackgroundQueue` 在任务 panic 时的 `JoinError` 自动收口与资源归还；
//! - `SchedulerService` 启停、持久化、逾期恢复与 `drain(preserve_enabled)`；
//! - `[F2]` `remove_account_with_action`（`detach` / `archive` / `purge` / 共享保护）与 `ProfileManager`；
//! - `[F8]` 接码邮箱变更主机/端口/TLS 时清除旧授权码，仅全量一致时复用；
//! - `prepare_update` 阻塞检测、预检与 `commit = true` 事务提交 + `drain_and_shutdown` 顺序收尾。

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use keeper_core::dto::{AccountPatch, CreateAccountInput, MailSettingsPatch, MailTestInput};
use keeper_core::paths::AppPaths;
use keeper_core::runtime::{
    format_epoch_ms_iso, now_epoch_ms, OperationDeclareOptions, TrackedOutcome,
};
use keeper_core::KeeperCore;
use uuid::Uuid;

struct IsolatedCoreEnv {
    root: PathBuf,
    paths: AppPaths,
}

impl IsolatedCoreEnv {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        let config = root.join("config");
        let data = root.join("data");
        let cache = root.join("cache");
        let state = root.join("state");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&state).unwrap();
        let paths = AppPaths::from_roots(config, data, cache, state, false, None);
        Self { root, paths }
    }
}

impl Drop for IsolatedCoreEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn p4_join_error_panic_auto_closes_operation_and_does_not_block_update() {
    let env = IsolatedCoreEnv::new("keeper-p4-panic");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();

    let op = core.operations().spawn_tracked(
        "profile-scan",
        OperationDeclareOptions {
            blocks_update: true,
            message: Some("模拟后台崩溃".into()),
            ..Default::default()
        },
        |_handle| async move {
            panic!("intentional test panic");
            #[allow(unreachable_code)]
            Ok(TrackedOutcome::succeeded(None))
        },
    );

    let terminal = tokio::time::timeout(
        Duration::from_secs(3),
        core.operations().wait_for_terminal(&op.id),
    )
    .await
    .expect("panic 必须被 JoinError 监督器收口")
    .unwrap();
    assert_eq!(terminal.state, "failed");
    assert!(!terminal.blocks_update);
    assert!(core.list_active_operations().is_empty());

    // 崩溃收口后不得残留更新阻塞项
    let preflight = core.prepare_update(false, Some("test")).await.unwrap();
    assert!(preflight.ready, "panic 收口后预检应就绪");
    assert!(preflight.blockers.is_empty());

    core.drain_and_shutdown(false, "test").await.unwrap();
    assert!(core.operations().is_sealed());
}

#[tokio::test]
async fn p4_f2_remove_account_profile_actions_and_scan_operations() {
    let env = IsolatedCoreEnv::new("keeper-p4-f2");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();

    let a1 = core
        .create_account(&CreateAccountInput {
            note: Some("archive-me".into()),
            ..Default::default()
        })
        .unwrap();
    let a2 = core
        .create_account(&CreateAccountInput {
            note: Some("purge-me".into()),
            ..Default::default()
        })
        .unwrap();
    let a3 = core
        .create_account(&CreateAccountInput {
            note: Some("detach-me".into()),
            ..Default::default()
        })
        .unwrap();

    for acc in [&a1, &a2, &a3] {
        let dir = env.paths.data_directory.join(&acc.profile_dir);
        fs::create_dir_all(dir.join("Default/Cache")).unwrap();
        fs::write(dir.join("Default/Cache/blob"), vec![1u8; 4096]).unwrap();
        fs::write(dir.join("Default/Cookies"), b"cookie-data").unwrap();
    }

    // 异步扫描任务必须通过 OperationRegistry 落库并产出完整 ProfileScanResult
    let scan_op = core.profiles_scan_start().unwrap();
    let scan_done = tokio::time::timeout(
        Duration::from_secs(3),
        core.operations().wait_for_terminal(&scan_op.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(scan_done.state, "succeeded");
    assert!(scan_done.result.is_some());

    // archive：目录移至 profiles-archive 且原路径消失
    let arch_res = core.remove_account_with_action(&a1.id, "archive").unwrap();
    assert!(arch_res.ok);
    assert!(!env.paths.data_directory.join(&a1.profile_dir).exists());

    // purge：目录彻底删除
    let purge_res = core.remove_account_with_action(&a2.id, "purge").unwrap();
    assert!(purge_res.ok);
    assert!(!env.paths.data_directory.join(&a2.profile_dir).exists());

    // detach：数据库账号移除但磁盘 Profile 完整保留为孤儿目录
    let detach_res = core.remove_account_with_action(&a3.id, "detach").unwrap();
    assert!(detach_res.ok);
    assert!(env.paths.data_directory.join(&a3.profile_dir).exists());

    let scanned = core.profiles_scan_sync().unwrap();
    assert_eq!(scanned.totals.orphans, 1);
    assert_eq!(scanned.totals.archive_count, 1);

    core.drain_and_shutdown(false, "test").await.unwrap();
}

#[tokio::test]
async fn p4_scheduler_persistence_preserve_on_update_and_prepare_update_blockers() {
    let env = IsolatedCoreEnv::new("keeper-p4-sched");
    {
        let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();
        let acc = core
            .create_account(&CreateAccountInput {
                note: Some("sched-acc".into()),
                enabled: Some(true),
                ..Default::default()
            })
            .unwrap();

        let started = core.scheduler_start();
        assert!(started.running);
        assert!(started.enabled);
        assert!(
            started
                .accounts
                .get(&acc.id)
                .and_then(|s| s.next_at.as_ref())
                .is_some(),
            "启用账号必须有落库的 nextAt"
        );

        // 活跃 blocks_update Operation 必须阻断 prepare_update
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate_inner = std::sync::Arc::clone(&gate);
        let blocker_op = core.operations().spawn_tracked(
            "profile-cache-clean",
            OperationDeclareOptions {
                blocks_update: true,
                message: Some("清理中".into()),
                ..Default::default()
            },
            move |_h| async move {
                gate_inner.notified().await;
                Ok(TrackedOutcome::succeeded(None))
            },
        );

        let blocked = core.prepare_update(false, Some("test")).await.unwrap();
        assert!(!blocked.ready);
        assert!(blocked
            .blockers
            .iter()
            .any(|b| b.kind == "operation" && b.resource_id == blocker_op.id));

        // 放行阻塞操作后，prepare_update(commit = true) 应进入 draining、保留 scheduler.enabled 并生成备份
        gate.notify_one();
        let _ = core.operations().wait_for_terminal(&blocker_op.id).await;

        let committed = core.prepare_update(true, Some("update")).await.unwrap();
        assert!(committed.ready);
        assert!(committed.committed);
        assert!(committed.draining);
        assert!(!committed.scheduler.running);
        assert!(
            committed.scheduler.enabled,
            "更新准备必须保留持久化 scheduler.enabled 以供重启后恢复"
        );

        // 进入 draining 后所有写操作必须返回 AGENT_DRAINING 拒绝写入
        let write_err = core
            .create_account(&CreateAccountInput {
                note: Some("draining-blocked".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(write_err.code, keeper_core::error::codes::AGENT_DRAINING);

        // 模拟更新重启前的停机（preserve_scheduler = true）
        core.drain_and_shutdown(true, "update").await.unwrap();
    }

    // 重启后打开同一库：scheduler.enabled 仍为 true，start_background_services 自动恢复运行
    {
        let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();
        assert!(core.scheduler_state().enabled);
        core.start_background_services();
        assert!(core.scheduler_state().running);

        // 停用账号后应从调度时钟移除
        let accs = core.list_accounts().unwrap();
        assert_eq!(accs.len(), 1);
        let acc_id = accs[0].id.clone();
        core.update_account(
            &acc_id,
            &AccountPatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(core.scheduler().clock().due_at(&acc_id).is_none());

        // 普通退出（preserve_scheduler = false）应关闭持久化 enabled
        core.drain_and_shutdown(false, "user-exit").await.unwrap();
    }

    {
        let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();
        assert!(!core.scheduler_state().enabled);
        assert!(!core.scheduler_state().running);
        core.drain_and_shutdown(false, "cleanup").await.unwrap();
    }
}

#[tokio::test]
async fn p4_f8_imap_saved_password_requires_full_endpoint_match() {
    let env = IsolatedCoreEnv::new("keeper-p4-f8");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();

    // 1. 首次保存完整 IMAP 配置与授权码
    let saved = core
        .update_mail_settings(&MailSettingsPatch {
            imap_host: Some(Some("imap.example.com".into())),
            imap_port: Some(993),
            imap_tls: Some(true),
            imap_user: Some(Some("user@example.com".into())),
            imap_password: Some(Some("secret-auth-code".into())),
            ..Default::default()
        })
        .unwrap();
    assert!(saved.imap_password_configured);

    // 2. 仅调整无关开关（主机/端口/TLS/用户名均一致），未传新密码 -> 保留已保存授权码
    let kept = core
        .update_mail_settings(&MailSettingsPatch {
            auto_relogin_default: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(kept.imap_password_configured);

    // 3. 更改端口（目标端点变化）且未提供新密码 -> 必须清除旧授权码（不再静默复用）
    let port_changed = core
        .update_mail_settings(&MailSettingsPatch {
            imap_port: Some(143),
            ..Default::default()
        })
        .unwrap();
    assert!(
        !port_changed.imap_password_configured,
        "[F8] 更改 IMAP 端口未提供新授权码时不得复用旧密码"
    );

    // 4. 重设授权码后再更改主机测试连接（不提供新密码）-> 不复用旧密码，直接返回缺授权码错误
    core.update_mail_settings(&MailSettingsPatch {
        imap_host: Some(Some("imap.example.com".into())),
        imap_port: Some(993),
        imap_tls: Some(true),
        imap_user: Some(Some("user@example.com".into())),
        imap_password: Some(Some("secret-auth-code".into())),
        ..Default::default()
    })
    .unwrap();
    let test_res = core
        .test_mail_connection(&MailTestInput {
            imap_host: Some("imap.other-host.invalid".into()),
            imap_port: Some(993),
            imap_tls: Some(true),
            imap_user: Some("user@example.com".into()),
            imap_password: None,
        })
        .await
        .unwrap();
    assert!(!test_res.ok);
    let msg = test_res.message.as_str();
    assert!(
        msg.contains("授权码") || msg.contains("密码"),
        "[F8] 目标主机变更且未传密码时不得复用旧授权码去连新主机，实际：{msg}",
    );

    // 额外确认时间格式化工具往返无损
    let now = now_epoch_ms();
    assert!(!format_epoch_ms_iso(now).is_empty());

    core.drain_and_shutdown(false, "test").await.unwrap();
}

#[tokio::test]
async fn p4_isolated_0221_upgrade_smoke_if_fixture_provided() {
    let Ok(fixture_root) = std::env::var("GPT_ACCOUNT_0221_FIXTURE_ROOT") else {
        return;
    };
    let fixture = std::path::PathBuf::from(fixture_root);
    assert!(
        fixture.join("config").join("ipc.key").is_file()
            && fixture.join("data").join("keeper.db").is_file(),
        "fixture 必须包含 config/ipc.key 与 data/keeper.db"
    );

    // 拷贝到全新隔离目录，绝不修改原始 fixture
    let env = IsolatedCoreEnv::new("keeper-p4-0221-upgrade");
    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&src_path, &dst_path);
            } else {
                std::fs::copy(&src_path, &dst_path).unwrap();
            }
        }
    }
    copy_dir(
        &fixture.join("config"),
        env.paths.ipc_key_file.parent().unwrap(),
    );
    copy_dir(&fixture.join("data"), &env.paths.data_directory);

    let core = KeeperCore::open(&env.paths, Some("0.3.0-smoke".into())).unwrap();
    let boot = core.bootstrap().unwrap();

    // 1. 存量账号、分组、临时窗口、iCloud、会话与小数分钟设置全部无损加载
    assert_eq!(boot.groups.len(), 1);
    assert_eq!(boot.groups[0].id, "grp_smoke");
    assert_eq!(boot.accounts.len(), 1);
    assert_eq!(boot.accounts[0].id, "acc_smoke_1");
    assert!(boot.accounts[0].has_access_token);
    assert!(boot.accounts[0].has_password);
    assert!(boot.accounts[0].has_totp_secret);
    assert_eq!(boot.temporary_windows.len(), 1);
    assert_eq!(boot.temporary_windows[0].id, "tmp_smoke_1");
    assert!(boot.icloud.is_some());
    assert!(boot.conversations.contains_key("default_smoke"));
    assert!((boot.settings.interval_minutes - 120.5).abs() < 1e-6);
    assert!((boot.settings.jitter_minutes - 0.5).abs() < 1e-6);

    // 2. 四类加密凭据（accessToken、IMAP 密码、账号密码、TOTP）全部可解密，且代理节点完整加载
    assert!(boot.proxies.nodes.iter().any(|n| n.id == "node_smoke_1"));
    let tokens = core.read_access_tokens(&["acc_smoke_1".into()]).unwrap();
    assert_eq!(
        tokens.tokens,
        vec!["eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE4MzAyOTc2MDB9.smoke0221_sig"]
    );
    let mail = core.get_mail_settings().unwrap();
    assert!(mail.imap_password_configured);

    // 3. Profile 扫描与缓存清理验证（读取真实 0.2.21 profiles/acc_smoke_1/Default/Cache/data_0）
    let scan = core.profiles_scan_sync().unwrap();
    assert_eq!(scan.totals.linked, 1);
    assert!(scan.totals.cache_bytes > 0.0);
    let cleaned = core
        .profiles_clean_cache_sync(Some("linked"), None)
        .unwrap();
    assert_eq!(cleaned.profiles_cleaned, 1);
    assert!(cleaned.freed_bytes > 0.0);

    core.drain_and_shutdown(false, "upgrade-smoke-done")
        .await
        .unwrap();
}

#[tokio::test]
async fn p4_r1_remove_account_enforces_exclusive_lock_for_detach_archive_and_purge() {
    let env = IsolatedCoreEnv::new("keeper-p4-r1-5");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();

    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("busy-delete-guard".into()),
            ..Default::default()
        })
        .unwrap();
    let profile_dir = env.paths.data_directory.join(&acc.profile_dir);
    fs::create_dir_all(&profile_dir).unwrap();
    fs::write(profile_dir.join("Cookies"), b"keep").unwrap();

    // 1. 持有账号短锁时，detach / archive / purge 均须返回 RESOURCE_BUSY
    {
        let _guard = core.account_locks().try_acquire(&acc.id).unwrap();
        for action in ["detach", "archive", "purge"] {
            let err = core
                .remove_account_with_action(&acc.id, action)
                .unwrap_err();
            assert_eq!(
                err.code,
                keeper_core::error::codes::RESOURCE_BUSY,
                "持锁期间 {action} 必须被排他拒绝"
            );
        }
    }

    // 2. 持有长占锁（打开网页）时，detach 同样须被拒绝，账号与目录均完好
    core.account_locks().mark_held(&acc.id, "网页已打开");
    let held_err = core
        .remove_account_with_action(&acc.id, "detach")
        .unwrap_err();
    assert_eq!(held_err.code, keeper_core::error::codes::RESOURCE_BUSY);
    assert!(profile_dir.join("Cookies").exists());
    assert_eq!(core.list_accounts().unwrap().len(), 1);
    core.account_locks().release_held(&acc.id);

    // 3. 释放占锁后删除成功
    assert!(
        core.remove_account_with_action(&acc.id, "purge")
            .unwrap()
            .ok
    );
    assert!(!profile_dir.exists());

    core.drain_and_shutdown(false, "test").await.unwrap();
}

#[tokio::test]
async fn p4_r1_prepare_update_validates_backup_rolls_back_and_blocks_submanager_writes() {
    let env = IsolatedCoreEnv::new("keeper-p4-r1-6-8");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();
    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("backup-rollback-test".into()),
            enabled: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(core.scheduler_start().running);

    // 在 backups_directory 位置放置同名普通文件，令备份目录创建必然失败
    if env.paths.backups_directory.exists() {
        let _ = fs::remove_dir_all(&env.paths.backups_directory);
    }
    fs::write(&env.paths.backups_directory, b"not-a-directory").unwrap();

    let err = core.prepare_update(true, Some("update")).await.unwrap_err();
    assert!(
        err.message.contains("备份"),
        "备份失败必须报错并拒绝提交，实际：{}",
        err.message
    );
    assert!(!core.is_draining(), "备份失败回滚后必须退出 draining");
    assert!(
        core.scheduler_state().running,
        "备份失败回滚后必须恢复运行中的调度器"
    );

    // 回滚后各子管理器仍可正常写入
    let presets = core
        .temporary_windows()
        .add_homepage_preset(Some("RollbackOK"), "https://example.com/")
        .unwrap();
    assert_eq!(presets.len(), 1);

    // 移除障碍文件后重新提交，应成功生成 pre-update-*.db 并全面拦停所有子管理器写入
    fs::remove_file(&env.paths.backups_directory).unwrap();
    let committed = core.prepare_update(true, Some("update")).await.unwrap();
    assert!(committed.committed);
    assert!(committed.draining);
    let has_backup = fs::read_dir(&env.paths.backups_directory)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("pre-update-"));
    assert!(
        has_backup,
        "更新排空提交成功时必须存在 pre-update-*.db 备份文件"
    );

    assert_eq!(
        core.temporary_windows()
            .add_homepage_preset(Some("AfterDrain"), "https://example.org/")
            .unwrap_err()
            .code,
        keeper_core::error::codes::AGENT_DRAINING
    );
    assert_eq!(
        core.icloud()
            .acknowledge(keeper_core::browser::ICLOUD_RESOURCE_ID)
            .unwrap_err()
            .code,
        keeper_core::error::codes::AGENT_DRAINING
    );
    assert_eq!(
        core.update_account_environment(&keeper_core::dto::EnvironmentUpdateInput {
            account_id: acc.id.clone(),
            locale: "en-US".into(),
            timezone: "America/New_York".into(),
            expected_version: 0,
        })
        .unwrap_err()
        .code,
        keeper_core::error::codes::AGENT_DRAINING
    );

    core.drain_and_shutdown(true, "update").await.unwrap();
}

#[tokio::test]
async fn p4_r1_drain_and_shutdown_returns_error_when_active_operation_does_not_converge() {
    let env = IsolatedCoreEnv::new("keeper-p4-r1-7");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();

    // 启动一个拒绝快速结束的受管操作（超过 drain 5s 收敛超时）
    let _stuck = core.operations().spawn_tracked(
        "stuck-op",
        OperationDeclareOptions {
            blocks_update: false,
            ..Default::default()
        },
        |_h| async move {
            tokio::time::sleep(Duration::from_secs(12)).await;
            Ok(TrackedOutcome::succeeded(None))
        },
    );

    let err = core
        .drain_and_shutdown(true, "desktop-update")
        .await
        .unwrap_err();
    assert_eq!(err.code, keeper_core::error::codes::RESOURCE_BUSY);
    assert!(!core.operations().is_sealed(), "未收敛时不得假装封口操作表");
}

#[tokio::test]
async fn p4_r1_inspect_accounts_uses_queue_waits_for_lock_and_propagates_auto_relogin() {
    use std::sync::{Arc, Mutex};

    let env = IsolatedCoreEnv::new("keeper-p4-r1-15");
    let core = Arc::new(KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap());
    core.start_background_services();

    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("queue-inspect-acc".into()),
            ..Default::default()
        })
        .unwrap();
    let acc_out = core
        .create_account(&CreateAccountInput {
            note: Some("queue-inspect-logged-out".into()),
            ..Default::default()
        })
        .unwrap();
    let out_id = acc_out.id.clone();

    // 用可控测试处理器替换 StatusCheck，验证批量巡检经队列调度、等锁而非立败、透传 auto_relogin=true 且正确归类在线/掉线
    let captured: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_h = Arc::clone(&captured);
    let out_id_h = out_id.clone();
    core.queue().register_handler(
        keeper_core::runtime::WorkKind::StatusCheck,
        Arc::new(move |qctx| {
            let captured_h = Arc::clone(&captured_h);
            let out_id_h = out_id_h.clone();
            Box::pin(async move {
                captured_h
                    .lock()
                    .unwrap()
                    .push((qctx.account_id.clone(), qctx.dedupe_params.auto_relogin));
                let is_out = qctx.account_id == out_id_h;
                let session_state = if is_out {
                    keeper_core::browser::SESSION_OUT
                } else {
                    keeper_core::browser::SESSION_OK
                };
                let dto = keeper_core::dto::AccountStatusResultDto {
                    id: qctx.account_id.clone(),
                    state: Some(session_state.into()),
                    logged_in: !is_out,
                    email: Some("ok@example.com".into()),
                    detail: is_out.then(|| "会话已退出".into()),
                    checked_at: None,
                    stale: false,
                    last_check_state: Some(session_state.into()),
                    last_check_detail: is_out.then(|| "会话已退出".into()),
                    confirmed_state: Some(session_state.into()),
                    confirmed_at: None,
                    consecutive_unknowns: 0,
                    unknown_since: None,
                    promo_eligibility: (!is_out).then(|| "eligible".into()),
                    promo_checked_at: None,
                    promo_stale: false,
                    promo_check_detail: None,
                    plan_type: None,
                    plan_checked_at: None,
                    plan_check_detail: None,
                    has_access_token: Some(!is_out),
                    access_token_expires_at: None,
                    token_status: Some(if is_out { "skipped" } else { "saved" }.into()),
                    skipped: false,
                    skip_kind: None,
                    skip_reason: None,
                };
                let result = serde_json::to_value(&dto)
                    .ok()
                    .and_then(|v| serde_json::from_value::<keeper_core::dto::JsonValue>(v).ok());
                Ok(keeper_core::runtime::QueueHandlerOutcome {
                    ok: true,
                    state: Some("succeeded".into()),
                    message: Some("ok".into()),
                    result,
                    history_attempted: false,
                })
            })
        }),
    );

    // 先占住账号锁，触发批量巡检（勾选 auto_relogin = true）
    let held = core.account_locks().try_acquire(&acc.id).unwrap();
    let core_bg = Arc::clone(&core);
    let ids = vec![acc.id.clone(), out_id.clone()];
    let inspect_task = tokio::spawn(async move {
        core_bg
            .inspect_accounts(&ids, None, true, None, None, |_, _, _, _| {})
            .await
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !inspect_task.is_finished(),
        "账号被占用时，经队列调度的批量巡检必须排队等待而非立刻失败"
    );

    // 释放锁后队列事件唤醒并成功完成，且透传 auto_relogin = true，同时正确归类在线与掉线账号
    drop(held);
    let summary = tokio::time::timeout(Duration::from_secs(3), inspect_task)
        .await
        .expect("释放锁后批量巡检应在限时内完成")
        .unwrap()
        .unwrap();
    assert_eq!(summary.total, 2);
    assert_eq!(summary.succeeded, 1);
    assert_eq!(summary.success_ids, vec![acc.id.clone()]);
    assert_eq!(
        summary.promo_results.get(&acc.id).map(String::as_str),
        Some("eligible")
    );
    assert_eq!(summary.failures.len(), 1);
    assert_eq!(summary.failures[0].id, out_id);
    assert_eq!(summary.failures[0].detail, "会话已退出");
    {
        let got = captured.lock().unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|(_, auto_relogin)| *auto_relogin));
    }

    core.drain_and_shutdown(false, "test").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p4_f21_scheduler_start_runs_already_overdue_account_and_reschedules() {
    use std::sync::Arc;

    let env = IsolatedCoreEnv::new("keeper-p4-f21");
    let core = Arc::new(KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap());
    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("overdue-start-acc".into()),
            enabled: Some(true),
            ..Default::default()
        })
        .unwrap();

    // 1. 无 Tokio 运行时上下文时 start() 必须拒绝发布假运行态，且不得把数据库 enabled 写成 true
    let core_for_sync = Arc::clone(&core);
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let res = core_for_sync.scheduler_start();
        assert!(!res.running);
        assert!(!res.enabled);
    })
    .join()
    .unwrap();
    assert!(!core.scheduler_state().enabled);

    let (ran_tx, mut ran_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    core.queue().register_handler(
        keeper_core::runtime::WorkKind::AccountRun,
        Arc::new(move |qctx| {
            let ran_tx = ran_tx.clone();
            Box::pin(async move {
                let _ = ran_tx.send(qctx.account_id);
                Ok(keeper_core::runtime::QueueHandlerOutcome {
                    ok: true,
                    state: Some("succeeded".into()),
                    message: Some("ok".into()),
                    result: None,
                    history_attempted: true,
                })
            })
        }),
    );
    core.queue().start_event_listeners();

    // 2. 连续多轮在时钟已装入“立即可触发”到期账号时启动调度器，验证绝不因旧代次被误取消而丢排期
    for round in 0..5 {
        let overdue_ts = now_epoch_ms() - 60_000;
        core.scheduler().note_scheduled(&acc.id, Some(overdue_ts));
        core.scheduler().clock().schedule(&acc.id, overdue_ts);

        let started = core.scheduler_start();
        assert!(started.running, "第 {round} 轮启动后 running 必须为 true");

        let fired_id = tokio::time::timeout(Duration::from_secs(2), ran_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("第 {round} 轮已到期账号未能触发执行（疑似启动代次竞态）"))
            .unwrap();
        assert_eq!(fired_id, acc.id);

        // 等待结算完成并确认账号重新获得未来内存排期
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let next_due = loop {
            if let Some(ts) = core.scheduler().clock().due_at(&acc.id) {
                if ts > now_epoch_ms() {
                    break ts;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "第 {round} 轮已到期账号执行结束后缺失下一次内存排期"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(next_due > now_epoch_ms());

        let stopped = core.scheduler_stop();
        assert!(!stopped.running);
    }

    core.drain_and_shutdown(false, "test").await.unwrap();
}

#[tokio::test]
async fn p4_f22_try_spawn_tracked_blocks_update_and_rejects_after_commit() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let env = IsolatedCoreEnv::new("keeper-p4-f22");
    let core = Arc::new(KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap());

    // 1. 活跃的 try_spawn_tracked(blocks_update = true) 同时计入 active_task_count 与 blockers
    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_bg = Arc::clone(&gate);
    let op = core
        .operations()
        .try_spawn_tracked(
            "proxy-import",
            OperationDeclareOptions {
                stage: Some("running".into()),
                progress: Some(0.0),
                blocks_update: true,
                ..Default::default()
            },
            move |_h| async move {
                gate_bg.notified().await;
                Ok(TrackedOutcome::succeeded(None))
            },
        )
        .unwrap();
    assert_eq!(core.operations().active_task_count(), 1);

    let preflight = core.prepare_update(false, Some("test")).await.unwrap();
    assert!(!preflight.ready);
    assert!(preflight
        .blockers
        .iter()
        .any(|b| b.kind == "operation" && b.resource_id == op.id));

    gate.notify_one();
    let done = core.operations().wait_for_terminal(&op.id).await.unwrap();
    assert_eq!(done.state, "succeeded");
    assert!(
        core.operations()
            .wait_active_tasks(Duration::from_secs(2))
            .await
    );

    // 2. 提交进入 draining 后，新的 try_spawn_tracked 原子返回 AGENT_DRAINING 且不执行闭包
    let committed = core.prepare_update(true, Some("update")).await.unwrap();
    assert!(committed.committed);

    let executed = Arc::new(AtomicBool::new(false));
    let executed_bg = Arc::clone(&executed);
    let rejected_spawn = core
        .operations()
        .try_spawn_tracked(
            "proxy-import",
            OperationDeclareOptions {
                blocks_update: true,
                ..Default::default()
            },
            move |_h| async move {
                executed_bg.store(true, Ordering::SeqCst);
                Ok(TrackedOutcome::succeeded(None))
            },
        )
        .unwrap_err();
    assert_eq!(
        rejected_spawn.code,
        keeper_core::error::codes::AGENT_DRAINING
    );
    assert!(!executed.load(Ordering::SeqCst));

    core.drain_and_shutdown(true, "update").await.unwrap();
}

#[tokio::test]
async fn p4_multi_icloud_bootstrap_activity_blockers_and_draining_broadcast() {
    use keeper_core::browser::{BrowserEngine, RegisterRunInput};

    let env = IsolatedCoreEnv::new("keeper-p4-multi-icloud");
    let core = KeeperCore::open(&env.paths, Some("0.3.0-test".into())).unwrap();

    // 1. 添加两个 iCloud 账号并在 bootstrap 中返回聚合 IcloudOverviewDto
    let a1 = core.icloud().add_account("国区主力").unwrap();
    let a2 = core.icloud().add_account("美区备用").unwrap();
    let boot = core.bootstrap().unwrap();
    let overview = boot.icloud.expect("bootstrap 必须包含 icloud 总览");
    assert_eq!(overview.accounts.len(), 2);
    assert_eq!(overview.accounts[0].account_id, a1.account_id);
    assert_eq!(overview.accounts[0].display_name, "国区主力");
    assert_eq!(overview.accounts[1].account_id, a2.account_id);
    assert_eq!(overview.accounts[1].display_name, "美区备用");

    // 2. 为第二个账号登记运行中的 BrowserRun -> get_activity 必须精确上报该账号为 blocker
    let run = core.browser_runs().register(RegisterRunInput {
        account_id: a2.account_id.clone(),
        operation_id: None,
        purpose: "icloud".into(),
        effective_source: Some("manual".into()),
        profile_path: Some(
            env.paths
                .data_directory
                .join(&a2.profile_rel)
                .to_string_lossy()
                .to_string(),
        ),
        headless: false,
        engine: BrowserEngine::Chrome,
        chrome_slot: None,
    });
    let activity = core.get_activity().unwrap();
    assert!(activity
        .blockers
        .iter()
        .any(|b| b.kind == "icloud" && b.resource_id == a2.account_id));
    assert!(!activity
        .blockers
        .iter()
        .any(|b| b.kind == "icloud" && b.resource_id == a1.account_id));
    core.browser_runs()
        .forget_unstarted(&run.browser_run_id, "test-cleanup");

    // 3. prepare_update(true) 排空广播到所有 iCloud Worker，全部账号拒绝写入
    let committed = core.prepare_update(true, Some("update")).await.unwrap();
    assert!(committed.committed);
    assert_eq!(
        core.icloud().acknowledge(&a1.account_id).unwrap_err().code,
        keeper_core::error::codes::AGENT_DRAINING
    );
    assert_eq!(
        core.icloud().acknowledge(&a2.account_id).unwrap_err().code,
        keeper_core::error::codes::AGENT_DRAINING
    );
    assert_eq!(
        core.icloud().add_account("排空期新增").unwrap_err().code,
        keeper_core::error::codes::AGENT_DRAINING
    );

    core.drain_and_shutdown(true, "update").await.unwrap();
}

/// 桌面端在没有 Tokio runtime 的线程上打开核心，之后才在 runtime 内启动后台服务。
/// 浏览器关闭监听必须在启动后台服务时建立，否则在桌面端永远不会生效。
#[test]
fn p4_profile_close_listener_starts_when_core_opened_outside_runtime() {
    let env = IsolatedCoreEnv::new("keeper-p4-maint-watch");
    assert!(tokio::runtime::Handle::try_current().is_err());
    let core = KeeperCore::open(&env.paths, Some("0.4.1-test".into())).unwrap();
    assert!(!core.profile_maintenance().is_watching_browser_runs());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        core.start_background_services();
        assert!(core.profile_maintenance().is_watching_browser_runs());
        core.drain_and_shutdown(false, "test").await.unwrap();
    });
}
