//! P3a 核心业务集成测试：BrowserRun 登记与隔离、巡检套餐回填、环境版本控制、临时窗口与 Chrome Profile 导入。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use keeper_core::browser::chrome_profile_import::{
    build_sanitized_local_state, detect_proxy_extensions, detect_sync_state, gaia_id_hash_base64,
};
use keeper_core::browser::{
    merge_status_observation, should_backfill_plan, BrowserEngine, BrowserRunRegistry,
    RegisterRunInput, SESSION_OK,
};
use keeper_core::dto::{
    ChromeProfileImportItemInput, ChromeProfileImportParamsInput, CreateAccountInput,
    EnvironmentResetInput, EnvironmentUpdateInput, TemporaryWindowSaveInput,
};
use keeper_core::error::codes;
use keeper_core::events::CoreEvent;
use keeper_core::network::{NetworkConfig, StoredProxyNode};
use keeper_core::paths::AppPaths;
use keeper_core::storage::repository::{KeeperRepository, OpenOptions};
use keeper_core::storage::sealing::{load_or_init_master_key, SealingBox};
use keeper_core::KeeperCore;
use serde_json::json;
use tokio::sync::broadcast;
use uuid::Uuid;

fn make_isolated_core() -> (PathBuf, KeeperCore) {
    let root = std::env::temp_dir().join(format!("keeper-p3a-test-{}", Uuid::new_v4()));
    let paths = AppPaths::from_roots(
        root.join("config"),
        root.join("data"),
        root.join("cache"),
        root.join("state"),
        true,
        None,
    );
    let core = KeeperCore::open(&paths, Some("0.2.21".into())).expect("打开测试 KeeperCore 失败");
    (root, core)
}

fn seed_proxy_node(paths: &AppPaths, node_id: &str, name: &str) {
    let mut repo = KeeperRepository::open(&OpenOptions::new(paths.database_file.clone())).unwrap();
    let mut store = repo.read_proxy_store().unwrap();
    store.network = NetworkConfig::default();
    store.nodes.push(StoredProxyNode {
        id: node_id.into(),
        sort_order: 0,
        name: name.into(),
        custom_name: None,
        source_id: None,
        port_slot: Some(0),
        raw: json!({
            "name": name,
            "type": "http",
            "server": "127.0.0.1",
            "port": 18080,
        }),
        enabled: true,
        missing: false,
        direct_outbound: false,
    });
    repo.write_proxy_store(&store).unwrap();
}

fn make_jwt(account_id: &str) -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
        })
        .to_string(),
    );
    format!("{header}.{payload}.sig")
}

#[tokio::test]
async fn browser_run_registry_pre_register_forget_and_close() {
    let (tx, mut rx) = broadcast::channel::<CoreEvent>(32);
    let reg = Arc::new(BrowserRunRegistry::new(tx));

    // 1. 预登记未启动直接 forget_unstarted：不得进入隔离，也不留 active
    let unstarted = reg.register(RegisterRunInput {
        account_id: "acc-1".into(),
        operation_id: None,
        purpose: "status-check".into(),
        effective_source: Some("manual".into()),
        profile_path: None,
        headless: true,
        engine: BrowserEngine::Chrome,
        chrome_slot: None,
    });
    assert_eq!(reg.list().chrome_occupancy, 1);
    reg.forget_unstarted(&unstarted.browser_run_id, "launch-failed");
    assert_eq!(reg.list().chrome_occupancy, 0);
    assert!(reg.is_quarantined("acc-1").is_none());
    assert_eq!(reg.list().recent.len(), 1);
    assert_eq!(reg.list().recent[0].state, "closed");

    // 2. 启动一个短生命周期子进程并正常通过 BrowserRunRegistry::close 回收
    let run = reg.register(RegisterRunInput {
        account_id: "acc-2".into(),
        operation_id: Some("op-1".into()),
        purpose: "open-page".into(),
        effective_source: Some("manual".into()),
        profile_path: Some("profiles/acc-2".into()),
        headless: false,
        engine: BrowserEngine::Chrome,
        chrome_slot: None,
    });

    #[cfg(windows)]
    let req = {
        let mut r = keeper_core::process::LaunchRequest::new(std::path::Path::new("cmd.exe"));
        r.arguments = vec![
            "/C".into(),
            "ping".into(),
            "-n".into(),
            "6".into(),
            "127.0.0.1".into(),
        ];
        r
    };
    #[cfg(unix)]
    let req = {
        let mut r = keeper_core::process::LaunchRequest::new(std::path::Path::new("/bin/sleep"));
        r.arguments = vec!["5".into()];
        r
    };

    let proc = keeper_core::process::launch(req).expect("启动受管测试子进程失败");
    reg.attach_process(&run.browser_run_id, proc, None)
        .expect("attach_process 失败");
    assert_eq!(reg.list().chrome_occupancy, 1);

    let closed = reg.close(&run.browser_run_id, "test-close").await.unwrap();
    assert_eq!(closed.state, "closed");
    assert_eq!(reg.list().chrome_occupancy, 0);
    assert!(reg.is_quarantined("acc-2").is_none());

    // 确认已广播 browserRun.changed 事件
    let mut saw_closed = false;
    while let Ok(evt) = rx.try_recv() {
        if evt.name == "browserRun.changed"
            && evt.payload.get("browserRunId").and_then(|v| v.as_str())
                == Some(run.browser_run_id.as_str())
            && evt.payload.get("state").and_then(|v| v.as_str()) == Some("closed")
        {
            saw_closed = true;
        }
    }
    assert!(saw_closed, "必须广播 closed 状态的 browserRun.changed 事件");
}

#[test]
fn chrome_inspection_plan_backfill_guards_identity_and_preserves_prior_plan() {
    let (root, core) = make_isolated_core();
    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("套餐回填测试".into()),
            ..Default::default()
        })
        .unwrap();

    let key =
        load_or_init_master_key(&core.paths().ipc_key_file, &core.paths().database_file).unwrap();
    let sealing = SealingBox::from_master_key(&key);
    let repo =
        KeeperRepository::open(&OpenOptions::new(core.paths().database_file.clone())).unwrap();

    // 同步账号邮箱并写入状态
    repo.update_account_profile_identity(&acc.id, Some("alice@example.com"), Some("Alice"))
        .unwrap();
    let status = merge_status_observation(
        None,
        SESSION_OK,
        Some("alice@example.com"),
        None,
        None,
        Some("2026-01-01T00:00:00Z"),
    );
    repo.save_account_status(&acc.id, &status).unwrap();

    let jwt = make_jwt("acct-alice");
    // 邮箱不匹配时 save_access_token_for_email 拒绝写入
    assert!(repo
        .save_access_token_for_email(&sealing, &acc.id, "other@example.com", &jwt)
        .unwrap()
        .is_none());

    // 身份校验函数：匹配放行，错邮箱或错 accountId 拒绝
    assert!(should_backfill_plan(
        "alice@example.com",
        &jwt,
        Some("ALICE@example.com"),
        Some("acct-alice")
    ));
    assert!(!should_backfill_plan(
        "alice@example.com",
        &jwt,
        Some("bob@example.com"),
        Some("acct-alice")
    ));
    assert!(!should_backfill_plan(
        "alice@example.com",
        &jwt,
        Some("alice@example.com"),
        Some("acct-other")
    ));

    // 匹配账号写入 token 并经 save_plan 回填套餐；重复写入相同明文须复用同一密文，避免打断并发 CAS
    let sealed = repo
        .save_access_token_for_email(&sealing, &acc.id, "alice@example.com", &jwt)
        .unwrap()
        .expect("应成功写入 accessToken");
    let sealed_same = repo
        .save_access_token_for_email(&sealing, &acc.id, "alice@example.com", &jwt)
        .unwrap()
        .expect("重复保存相同 token 应返回既有密文");
    assert_eq!(
        sealed_same, sealed,
        "相同明文 token 不可重新加密破坏并发 CAS"
    );
    assert!(repo
        .save_plan(&acc.id, &sealed, Some("plus"), None)
        .unwrap());
    let summary = repo.get_account_plan_summary(&acc.id).unwrap();
    assert_eq!(summary.plan_type.as_deref(), Some("plus"));
    assert!(summary.plan_checked_at.is_some());

    // 后续 403/None 回写不得覆盖上次可信 plan_type 与 checked_at
    assert!(repo
        .save_plan(&acc.id, &sealed, None, Some("HTTP 403"))
        .unwrap());
    let after_err = repo.get_account_plan_summary(&acc.id).unwrap();
    assert_eq!(after_err.plan_type.as_deref(), Some("plus"));
    assert_eq!(after_err.plan_checked_at, summary.plan_checked_at);
    assert_eq!(after_err.plan_check_detail.as_deref(), Some("HTTP 403"));

    // clear_access_token 清 token 但保留 plan_type 并提示重巡检
    repo.clear_access_token(&acc.id).unwrap();
    let after_clear = repo.get_account(&acc.id, &sealing).unwrap().unwrap();
    assert!(!after_clear.has_access_token);
    assert_eq!(after_clear.plan_type.as_deref(), Some("plus"));
    assert_eq!(
        after_clear.plan_check_detail.as_deref(),
        Some("会话已失效，请巡检后重新查询")
    );

    drop(repo);
    let _ = core.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn account_environments_optimistic_versioning_and_bootstrap_snapshot() {
    let (root, core) = make_isolated_core();
    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("环境测试".into()),
            ..Default::default()
        })
        .unwrap();

    let init = core.get_account_environment(&acc.id).unwrap();
    assert_eq!(init.configuration.mode, "inherit");
    assert_eq!(init.configuration.version, 0);

    // 拼写错误的 IANA 时区必须拒绝保存且保持原版本
    let typo_tz = core.update_account_environment(&EnvironmentUpdateInput {
        account_id: acc.id.clone(),
        expected_version: 0,
        locale: "en-US".into(),
        timezone: "Asia/Shangahi".into(),
    });
    assert_eq!(typo_tz.unwrap_err().code, codes::VALIDATION_FAILED);
    assert_eq!(
        core.get_account_environment(&acc.id)
            .unwrap()
            .configuration
            .version,
        0
    );

    // 乐观锁版本冲突必须报错 CONFLICT
    let conflict = core.update_account_environment(&EnvironmentUpdateInput {
        account_id: acc.id.clone(),
        expected_version: 99,
        locale: "en-US".into(),
        timezone: "America/Los_Angeles".into(),
    });
    assert_eq!(conflict.unwrap_err().code, codes::CONFLICT);

    let updated = core
        .update_account_environment(&EnvironmentUpdateInput {
            account_id: acc.id.clone(),
            expected_version: 0,
            locale: "en_us".into(),
            timezone: "America/Los_Angeles".into(),
        })
        .unwrap();
    assert_eq!(updated.configuration.mode, "fixed");
    assert_eq!(updated.configuration.version, 1);
    assert_eq!(updated.configuration.locale.as_deref(), Some("en-US"));
    assert_eq!(updated.next.locale, "en-US");
    assert_eq!(
        updated.next.timezone_id.as_deref(),
        Some("America/Los_Angeles")
    );

    let reset = core
        .reset_account_environment(&EnvironmentResetInput {
            account_id: acc.id.clone(),
            expected_version: 1,
        })
        .unwrap();
    assert_eq!(reset.configuration.mode, "inherit");
    assert_eq!(reset.configuration.version, 2);

    let snap = core.bootstrap().unwrap();
    assert_eq!(snap.accounts.len(), 1);
    assert!(snap.temporary_windows.is_empty());
    assert!(snap.temporary_window_groups.is_empty());
    assert!(snap.temporary_windows_trash.is_empty());
    assert!(snap.temporary_window_homepage_presets.is_empty());

    let _ = core.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn temporary_windows_crud_recycle_bin_presets_and_chrome_profile_import() {
    let (root, core) = make_isolated_core();
    seed_proxy_node(core.paths(), "node-us", "美西节点");

    let mgr = core.temporary_windows();

    // 1. 创建、禁止修改浏览器内核、更新备注与主页
    let created = mgr
        .save(&TemporaryWindowSaveInput {
            name: "测试临时窗".into(),
            note: Some("备注1".into()),
            homepage: Some("https://example.com".into()),
            browser_engine: Some("edge".into()),
            proxy_id: "node-us".into(),
            timezone_mode: Some("fixed".into()),
            locale_mode: Some("fixed".into()),
            timezone: Some("America/New_York".into()),
            locale: Some("en-US".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(created.browser_engine.as_deref(), Some("edge"));
    assert_eq!(created.proxy_name.as_deref(), Some("美西节点"));

    let engine_change = mgr.save(&TemporaryWindowSaveInput {
        id: Some(created.id.clone()),
        name: "测试临时窗".into(),
        browser_engine: Some("chrome".into()),
        proxy_id: "node-us".into(),
        ..Default::default()
    });
    assert_eq!(engine_change.unwrap_err().code, codes::VALIDATION_FAILED);

    // 建一个模拟 Profile 文件，测试移入回收站 → 恢复 → 再移入 → 清空回收站
    let profile_dir = core
        .paths()
        .data_directory
        .join("temporary-windows")
        .join(&created.id);
    fs::create_dir_all(&profile_dir).unwrap();
    fs::write(profile_dir.join("marker.txt"), "keep-me").unwrap();

    mgr.remove(&created.id).await.unwrap();
    assert!(mgr.list().unwrap().is_empty());
    assert_eq!(mgr.list_trash().unwrap().len(), 1);
    assert!(!profile_dir.exists());

    let restored = mgr.restore(&created.id, None).await.unwrap();
    assert_eq!(restored.id, created.id);
    assert!(profile_dir.join("marker.txt").is_file());
    assert!(mgr.list_trash().unwrap().is_empty());

    mgr.remove(&created.id).await.unwrap();
    let emptied = mgr.empty_trash().await.unwrap();
    assert_eq!(emptied.purged_count, 1);
    assert!(mgr.list_trash().unwrap().is_empty());

    // 2. 自定义主页预设增删查与去重
    let presets = mgr
        .add_homepage_preset(Some("文档"), "https://docs.example.com")
        .unwrap();
    assert_eq!(presets.len(), 1);
    assert!(mgr
        .add_homepage_preset(Some("重复"), "https://docs.example.com/")
        .is_err());
    let after_del = mgr.remove_homepage_preset(&presets[0].id).unwrap();
    assert!(after_del.is_empty());

    // 3. Chrome Profile 扫描 + 分阶段导入（含代理扩展识别、同步态识别、Local State 裁剪与 WebRTC 策略）
    let fake_chrome_root = root.join("fake-chrome-user-data");
    let default_profile = fake_chrome_root.join("Default");
    let ext_dir = default_profile
        .join("Extensions")
        .join("padekgcemlokbadohgkifijomclgjgif")
        .join("2.5.20_0");
    fs::create_dir_all(ext_dir.join("_locales").join("zh_CN")).unwrap();
    fs::write(
        ext_dir.join("manifest.json"),
        json!({ "name": "__MSG_extName__", "permissions": ["proxy"] }).to_string(),
    )
    .unwrap();
    fs::write(
        ext_dir.join("_locales").join("zh_CN").join("messages.json"),
        json!({ "extName": { "message": "SwitchyOmega 本地化" } }).to_string(),
    )
    .unwrap();
    fs::create_dir_all(default_profile.join("Cache")).unwrap();
    fs::write(
        default_profile.join("Cache").join("big.bin"),
        vec![1u8; 4096],
    )
    .unwrap();
    fs::create_dir_all(default_profile.join("Network")).unwrap();
    fs::write(
        default_profile.join("Network").join("Cookies"),
        "cookie-bytes",
    )
    .unwrap();

    let gaia_hash = gaia_id_hash_base64("1234567890");
    let prefs = json!({
        "profile": { "name": "工作资料" },
        "google": { "services": { "account_id": "1234567890" } },
        "account_info": [{ "gaia": "1234567890", "email": "work@example.com", "full_name": "Work User" }],
        "sync": { "selected_types_per_account": { (gaia_hash): { "passwords": true } } },
        "extensions": {
            "settings": {
                "padekgcemlokbadohgkifijomclgjgif": { "state": 1 }
            }
        }
    });
    fs::write(default_profile.join("Preferences"), prefs.to_string()).unwrap();
    let local_state = json!({
        "os_crypt": { "encrypted_key": "RFBBUEk=" },
        "profile": {
            "info_cache": {
                "Default": { "name": "工作资料", "user_name": "work@example.com", "gaia_id": "1234567890" },
                "Profile 9": { "name": "不应泄漏的其它资料" }
            }
        }
    });
    fs::write(
        fake_chrome_root.join("Local State"),
        local_state.to_string(),
    )
    .unwrap();

    // 验证单元助手
    let prefs_map = prefs.as_object().unwrap();
    assert_eq!(
        detect_sync_state(
            Some(prefs_map),
            Some("work@example.com"),
            Some("1234567890")
        ),
        "enabled"
    );
    let exts = detect_proxy_extensions(&default_profile, Some(prefs_map), None);
    assert_eq!(exts.len(), 1);
    assert_eq!(exts[0].name, "SwitchyOmega 本地化");
    let sanitized = build_sanitized_local_state(local_state.as_object(), "Default", None);
    assert!(sanitized["profile"]["info_cache"]["Profile 9"].is_null());
    assert_eq!(sanitized["os_crypt"]["encrypted_key"], "RFBBUEk=");

    // 执行扫描
    let scan = mgr
        .scan_chrome_profiles(Some(fake_chrome_root.to_string_lossy().into_owned()))
        .await
        .unwrap();
    assert!(scan.exists);
    assert!(scan.has_dpapi_key);
    assert!(!scan.chrome_running);
    assert_eq!(scan.profiles.len(), 1);
    assert_eq!(scan.profiles[0].directory, "Default");
    assert_eq!(scan.profiles[0].sync_state, "enabled");
    assert_eq!(scan.profiles[0].proxy_extensions.len(), 1);
    assert_eq!(scan.profiles[0].cache_bytes, 4096.0);

    // 执行导入（skip_cache=true）
    let imported = mgr
        .import_chrome_profiles(
            ChromeProfileImportParamsInput {
                user_data_dir: Some(fake_chrome_root.to_string_lossy().into_owned()),
                skip_cache: Some(true),
                clear_sessions: Some(true),
                items: vec![ChromeProfileImportItemInput {
                    directory: "Default".into(),
                    name: "导入工作窗".into(),
                    group_id: None,
                    note: None,
                    homepage: Some("https://chatgpt.com/".into()),
                    proxy_id: "node-us".into(),
                    timezone_mode: Some("auto".into()),
                    locale_mode: Some("auto".into()),
                    timezone: None,
                    locale: None,
                    linked_accounts: None,
                }],
            },
            "op-import-1".into(),
            |_, _, _| {},
        )
        .await
        .unwrap();
    assert_eq!(imported.succeeded_count, 1);
    assert_eq!(imported.failed_count, 0);
    let win_id = &imported.imported[0].window_id;
    let imported_dir = core
        .paths()
        .data_directory
        .join("temporary-windows")
        .join(win_id);
    assert!(imported_dir.join("Local State").is_file());
    assert!(imported_dir
        .join("Default")
        .join("Network")
        .join("Cookies")
        .is_file());
    assert!(!imported_dir.join("Default").join("Cache").exists());
    // 确认已写入 WebRTC 防漏策略
    let imported_prefs: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(imported_dir.join("Default").join("Preferences")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        imported_prefs["webrtc"]["ip_handling_policy"],
        "disable_non_proxied_udp"
    );

    // 确认 pendingProxyExtensionCheck 为 true（因导入了代理扩展）
    let listed = mgr.list().unwrap();
    let imported_win = listed.iter().find(|w| &w.id == win_id).unwrap();
    assert_eq!(imported_win.pending_proxy_extension_check, Some(true));

    // 等待可能的后台清理结束并关库
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = core.shutdown_async().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn temporary_window_groups_crud_move_and_trash_fallback() {
    let (root, core) = make_isolated_core();
    seed_proxy_node(core.paths(), "node-us", "美西节点");

    let mgr = core.temporary_windows();

    // 保留名称校验
    assert_eq!(
        mgr.create_group("未分组").unwrap_err().code,
        codes::VALIDATION_FAILED
    );
    assert_eq!(
        mgr.create_group("全部分组").unwrap_err().code,
        codes::VALIDATION_FAILED
    );
    assert_eq!(
        mgr.create_group("   ").unwrap_err().code,
        codes::VALIDATION_FAILED
    );

    // 创建、重复名拦截（忽略大小写）、重命名
    let g_work = mgr.create_group("Work").unwrap();
    assert_eq!(
        mgr.create_group("work").unwrap_err().code,
        codes::VALIDATION_FAILED
    );
    let g_shop = mgr.create_group("电商").unwrap();
    let g_work_renamed = mgr.rename_group(&g_work.id, "工作主力").unwrap();
    assert_eq!(g_work_renamed.name, "工作主力");

    // 创建未分组窗口与指定分组窗口
    let w_ungrouped = mgr
        .save(&TemporaryWindowSaveInput {
            name: "默认未分组窗".into(),
            proxy_id: "node-us".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(w_ungrouped.group_id, None);

    let w_grouped = mgr
        .save(&TemporaryWindowSaveInput {
            name: "工作窗".into(),
            group_id: Some(Some(g_work.id.clone())),
            proxy_id: "node-us".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(w_grouped.group_id.as_deref(), Some(g_work.id.as_str()));

    // 编辑时不传 group_id 应保持原分组；显式传 Some(None) 应移回未分组
    let w_kept = mgr
        .save(&TemporaryWindowSaveInput {
            id: Some(w_grouped.id.clone()),
            name: "工作窗-改名".into(),
            proxy_id: "node-us".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(w_kept.group_id.as_deref(), Some(g_work.id.as_str()));

    // 批量移动到指定分组
    let moved = mgr
        .move_to_group(
            &[w_ungrouped.id.clone(), w_grouped.id.clone()],
            Some(&g_shop.id),
        )
        .unwrap();
    assert!(moved
        .iter()
        .all(|w| w.group_id.as_deref() == Some(g_shop.id.as_str())));

    // 将一个窗口移入回收站，再删除该分组：
    // - 活跃窗口自动回落至未分组
    // - 回收站窗口恢复时因原分组已删，也安全回落至未分组而非外键报错
    mgr.remove(&w_grouped.id).await.unwrap();
    let trash_before = mgr.list_trash().unwrap();
    assert_eq!(
        trash_before[0].group_id.as_deref(),
        Some(g_shop.id.as_str())
    );
    assert_eq!(trash_before[0].group_name.as_deref(), Some("电商"));

    let remaining_groups = mgr.remove_group(&g_shop.id).unwrap();
    assert_eq!(remaining_groups.len(), 1);
    assert_eq!(remaining_groups[0].id, g_work.id);

    let active_after_del = mgr.list().unwrap();
    assert_eq!(active_after_del.len(), 1);
    assert_eq!(active_after_del[0].id, w_ungrouped.id);
    assert_eq!(active_after_del[0].group_id, None);

    let trash_after_del = mgr.list_trash().unwrap();
    assert_eq!(trash_after_del[0].group_id, None);
    assert_eq!(trash_after_del[0].group_name, None);

    let restored = mgr.restore(&w_grouped.id, None).await.unwrap();
    assert_eq!(restored.group_id, None);

    let _ = core.shutdown_async().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn browser_run_concurrent_close_never_hangs() {
    let (tx, _) = broadcast::channel::<CoreEvent>(64);
    let reg = Arc::new(BrowserRunRegistry::new(tx));

    for idx in 0..200 {
        let run = reg.register(RegisterRunInput {
            account_id: format!("acc-race-{idx}"),
            operation_id: None,
            purpose: "open-page".into(),
            effective_source: Some("manual".into()),
            profile_path: None,
            headless: false,
            engine: BrowserEngine::Chrome,
            chrome_slot: None,
        });
        let r1 = Arc::clone(&reg);
        let r2 = Arc::clone(&reg);
        let id1 = run.browser_run_id.clone();
        let id2 = run.browser_run_id.clone();
        let (a, b) = tokio::time::timeout(Duration::from_secs(3), async move {
            tokio::join!(
                tokio::spawn(async move { r1.close(&id1, "c1").await }),
                tokio::spawn(async move { r2.close(&id2, "c2").await }),
            )
        })
        .await
        .expect("并发关闭 BrowserRun 不得挂起");
        assert_eq!(a.unwrap().unwrap().state, "closed");
        assert_eq!(b.unwrap().unwrap().state, "closed");
    }
}

#[tokio::test]
async fn cdp_barrier_orders_resume_propagates_failure_and_navigate_aborts_on_ws_close() {
    use futures_util::{SinkExt, StreamExt};
    use keeper_core::cdp::{
        CdpClient, CdpError, IdentityBarrier, IdentityBarrierConfig, WaitUntil,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_util::sync::CancellationToken;

    // 场景 A：IdentityBarrier 不得在 setTimezoneOverride 失败前发送 runIfWaitingForDebugger，
    // 且后续挂载失败须让 wait_for_target 返回错误而非 ready=true。
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let saw_premature_resume = Arc::new(AtomicBool::new(false));
    let saw_resume_srv = Arc::clone(&saw_premature_resume);

    let srv = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut sent_iframe = false;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let val: serde_json::Value = serde_json::from_str(&text).unwrap();
            let id = val["id"].as_u64().unwrap();
            let method = val["method"].as_str().unwrap_or("");
            let sid = val.get("sessionId").and_then(|v| v.as_str());
            if method == "Runtime.runIfWaitingForDebugger" && sid == Some("sess-iframe") {
                saw_resume_srv.store(true, Ordering::SeqCst);
            }
            if method == "Emulation.setTimezoneOverride" && sid == Some("sess-iframe") {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let err = json!({
                    "id": id,
                    "error": { "code": -32000, "message": "Invalid timezone" }
                });
                let _ = ws.send(Message::Text(err.to_string().into())).await;
                continue;
            }
            let ok = json!({ "id": id, "result": {} });
            let _ = ws.send(Message::Text(ok.to_string().into())).await;

            if method == "Target.getTargets" && !sent_iframe {
                sent_iframe = true;
                // 模拟 install() 完成后动态挂载 OOPIF iframe
                tokio::time::sleep(Duration::from_millis(120)).await;
                let evt = json!({
                    "method": "Target.attachedToTarget",
                    "params": {
                        "sessionId": "sess-iframe",
                        "waitingForDebugger": true,
                        "targetInfo": {
                            "targetId": "tid-iframe",
                            "type": "iframe",
                            "url": "https://example.test/oopif"
                        }
                    }
                });
                let _ = ws.send(Message::Text(evt.to_string().into())).await;
            }
        }
    });

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/test");
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let barrier = IdentityBarrier::install(
        &client,
        IdentityBarrierConfig {
            identity: None,
            timezone_id: Some("Invalid/Zone".into()),
            locale: None,
            strip_webdriver: false,
            enable_network: false,
        },
        &cancel,
    )
    .await
    .unwrap();

    let wait_res = barrier
        .registry()
        .wait_for_target("iframe", "oopif", Duration::from_secs(3), &cancel)
        .await;
    assert!(
        wait_res.is_err(),
        "初始化失败的 OOPIF 不得返回 ready=true，必须向等待方传播错误"
    );
    assert!(
        !saw_premature_resume.load(Ordering::SeqCst),
        "时区初始化失败前不得发送 Runtime.runIfWaitingForDebugger"
    );
    drop(barrier);
    client.close();
    srv.abort();

    // 场景 B：导航等待 DOMContentLoaded 期间 WS 断开，必须立即返回 Transport 错误而非等到硬超时
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    let srv2 = tokio::spawn(async move {
        let (stream, _) = listener2.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let val: serde_json::Value = serde_json::from_str(&text).unwrap();
            let id = val["id"].as_u64().unwrap();
            let method = val["method"].as_str().unwrap_or("");
            if method == "Page.navigate" {
                let ok = json!({
                    "id": id,
                    "result": { "frameId": "f1", "loaderId": "l1" }
                });
                let _ = ws.send(Message::Text(ok.to_string().into())).await;
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = ws.close(None).await;
                break;
            }
            let ok = json!({ "id": id, "result": {} });
            let _ = ws.send(Message::Text(ok.to_string().into())).await;
        }
    });

    let ws_url2 = format!("ws://127.0.0.1:{port2}/devtools/browser/test2");
    let client2 = CdpClient::connect(&ws_url2, Duration::from_secs(3))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let nav_res = client2
        .navigate_and_wait(
            "sess-1",
            "https://example.test/",
            WaitUntil::DomContentLoaded,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
    assert!(
        matches!(nav_res, Err(CdpError::Transport(_))),
        "WS 断线应返回 Transport 错误，实际：{nav_res:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "WS 断线应立即唤醒而非等待 5s 硬超时，耗时 {:?}",
        started.elapsed()
    );
    srv2.abort();
}

#[test]
fn status_refresh_failure_and_unconfirmed_promo_stale_contract() {
    use keeper_core::browser::health::{SESSION_OUT, SESSION_UNKNOWN};
    use keeper_core::browser::inspection::status_refresh_failure;
    use keeper_core::dto::AccountStatusResultDto;
    use keeper_core::mail::PromoCheckOutcome;

    // 1. WAF 迟滞下 state 仍为 ok，但 lastCheckState=unknown，单账号刷新必须判定失败
    let waf_dto = AccountStatusResultDto {
        id: "acc-1".into(),
        state: Some(SESSION_OK.into()),
        logged_in: true,
        email: Some("a@example.com".into()),
        detail: Some("Cloudflare WAF\nsecond line".into()),
        checked_at: None,
        stale: true,
        last_check_state: Some(SESSION_UNKNOWN.into()),
        last_check_detail: Some("Cloudflare WAF\nsecond line".into()),
        confirmed_state: Some(SESSION_OK.into()),
        confirmed_at: None,
        consecutive_unknowns: 1,
        unknown_since: None,
        promo_eligibility: None,
        promo_checked_at: None,
        promo_stale: false,
        promo_check_detail: None,
        plan_type: None,
        plan_checked_at: None,
        plan_check_detail: None,
        has_access_token: Some(true),
        access_token_expires_at: None,
        token_status: None,
        skipped: false,
        skip_kind: None,
        skip_reason: None,
    };
    assert_eq!(
        status_refresh_failure(&waf_dto).as_deref(),
        Some("Cloudflare WAF")
    );

    // 2. tokenStatus = unavailable / failed 亦须判定失败；saved 则成功
    let mut no_tok = waf_dto.clone();
    no_tok.last_check_state = Some(SESSION_OK.into());
    no_tok.last_check_detail = None;
    no_tok.detail = None;
    no_tok.token_status = Some("unavailable".into());
    assert_eq!(
        status_refresh_failure(&no_tok).as_deref(),
        Some("未获取到 accessToken")
    );
    no_tok.token_status = Some("saved".into());
    assert!(status_refresh_failure(&no_tok).is_none());

    // 3. 开启优惠检查后遇到未登录/WAF，保留旧资格但必须标记 promo_stale=true
    let confirmed = merge_status_observation(
        None,
        SESSION_OK,
        Some("a@example.com"),
        None,
        Some(&PromoCheckOutcome {
            ok: true,
            eligibility: Some("free_trial".into()),
            detail: None,
        }),
        Some("2026-01-01T00:00:00Z"),
    );
    assert!(!confirmed.promo_stale);
    assert_eq!(confirmed.promo_eligibility.as_deref(), Some("free_trial"));

    let after_out = merge_status_observation(
        Some(&confirmed),
        SESSION_OUT,
        None,
        Some("未登录"),
        Some(&PromoCheckOutcome {
            ok: false,
            eligibility: None,
            detail: Some("账号会话未确认，本次未检查优惠资格".into()),
        }),
        Some("2026-01-02T00:00:00Z"),
    );
    assert_eq!(after_out.promo_eligibility.as_deref(), Some("free_trial"));
    assert!(after_out.promo_stale);
    assert_eq!(
        after_out.promo_check_detail.as_deref(),
        Some("账号会话未确认，本次未检查优惠资格")
    );
}

#[tokio::test]
async fn cdp_navigate_shares_single_timeout_budget_and_identity_cache_rejects_after_shutdown() {
    use futures_util::{SinkExt, StreamExt};
    use keeper_core::cdp::{CdpClient, CdpError, HeadlessIdentityCache, WaitUntil};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_util::sync::CancellationToken;

    // 1. M6: Page.navigate 耗时 400ms + DOMContentLoaded 耗时 400ms，总预算 600ms 必须超时
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let val: serde_json::Value = serde_json::from_str(&text).unwrap();
            let id = val["id"].as_u64().unwrap();
            let method = val["method"].as_str().unwrap_or("");
            if method == "Page.navigate" {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let ok = json!({
                    "id": id,
                    "result": { "frameId": "f1", "loaderId": "l1" }
                });
                let _ = ws.send(Message::Text(ok.to_string().into())).await;
                tokio::time::sleep(Duration::from_millis(400)).await;
                let evt = json!({
                    "sessionId": "sess-1",
                    "method": "Page.lifecycleEvent",
                    "params": { "frameId": "f1", "loaderId": "l1", "name": "DOMContentLoaded" }
                });
                let _ = ws.send(Message::Text(evt.to_string().into())).await;
                continue;
            }
            let ok = json!({ "id": id, "result": {} });
            let _ = ws.send(Message::Text(ok.to_string().into())).await;
        }
    });

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/budget");
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let started = std::time::Instant::now();
    let res = client
        .navigate_and_wait(
            "sess-1",
            "https://example.test/slow",
            WaitUntil::DomContentLoaded,
            Duration::from_millis(600),
            &cancel,
        )
        .await;
    assert!(
        matches!(res, Err(CdpError::Timeout(_))),
        "单次导航不得重置超时预算，800ms 总耗时在 600ms 预算下必须超时，实际：{res:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(750),
        "超时应按入口总预算生效，实际耗时 {:?}",
        started.elapsed()
    );
    client.close();
    srv.abort();

    // 2. M2: 停机后拒绝新的身份探测并能正常排空
    let cache = HeadlessIdentityCache::default();
    cache.drain().await;
    let err = cache
        .get_or_probe(std::path::Path::new("nonexistent-chrome"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::AGENT_DRAINING);
}

#[tokio::test]
async fn open_page_returns_resource_busy_immediately_when_short_lock_is_held_without_run() {
    let (root, core) = make_isolated_core();
    let acc = core
        .create_account(&CreateAccountInput {
            note: Some("短任务未登记Run竞态测试".into()),
            ..Default::default()
        })
        .unwrap();

    // 模拟巡检已占用短任务账号锁但尚未登记 BrowserRun（如正在探测身份）
    let guard = core.account_locks().try_acquire(&acc.id).unwrap();
    let started = std::time::Instant::now();
    let err = core
        .open_page(&acc.id, Some("https://example.test/"), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::RESOURCE_BUSY);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "未抢占到 Run 时不得排在短任务后面阻塞，实际耗时 {:?}",
        started.elapsed()
    );
    // 失败后必须已清理 held 占位，避免污染后续巡检
    assert!(!core.account_locks().is_held(&acc.id));
    drop(guard);

    let _ = core.shutdown_async().await;
    let _ = fs::remove_dir_all(&root);
}
