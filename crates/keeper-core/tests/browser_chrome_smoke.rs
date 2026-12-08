//! 本机真实 Google Chrome 冒烟测试（P3a 验收门禁）：
//! 1. Headless UA-CH 身份探测 + 5 分钟单飞缓存（无 `HeadlessChrome` 痕迹）；
//! 2. Headless 自动化启动 + `IdentityBarrier` + 真实执行 `chatgpt-health.js` & `chatgpt-promo.js`（对本地回环 Mock 页，零外网）+ `BrowserRun` 优雅关闭归零；
//! 3. 交互式轻量手动模式（`ManualBrowser`，临时窗口/打开网页路径）打开 → 导航 → 正常关闭零残留；
//! 4. 异常强杀回收验证（Windows Job Object / Unix PGID `terminate_and_wait` 后 `is_tree_empty() == true`，无孤儿进程）。

use std::ffi::OsString;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use keeper_core::browser::health::check_session_on_automation;
use keeper_core::browser::promo::probe_promo_and_plan_on_automation;
use keeper_core::browser::{
    find_chrome_executable, BrowserEngine, BrowserLauncher, BrowserRunRegistry, HealthProbeOptions,
    LaunchProxyOptions, LaunchSpec, RegisterRunInput, SESSION_OK,
};
use keeper_core::cdp::{HeadlessIdentityCache, WaitUntil};
use keeper_core::events::CoreEvent;
use keeper_core::mail::{ACCOUNTS_CHECK_PATH, PROMO_BOTH};
use keeper_core::network::ProxyManager;
use keeper_core::paths::AppPaths;
use keeper_core::process::{launch as launch_process, LaunchRequest, StdioMode};
use keeper_core::storage::repository::{KeeperRepository, OpenOptions};
use keeper_core::storage::sealing::{load_or_init_master_key, SealingBox};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn start_mock_chatgpt_server() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                let (content_type, body) = if path == "/api/auth/session" {
                    (
                        "application/json",
                        json!({
                            "user": { "email": "smoke@example.com", "name": "Smoke User" },
                            "account": { "id": "acct-smoke" },
                            "accessToken": "smoke-bearer-token-12345"
                        })
                        .to_string(),
                    )
                } else if path == "/backend-api/me" {
                    (
                        "application/json",
                        json!({
                            "id": "user-smoke-1",
                            "email": "smoke@example.com"
                        })
                        .to_string(),
                    )
                } else if path.starts_with(ACCOUNTS_CHECK_PATH) {
                    (
                        "application/json",
                        json!({
                            "accounts": {
                                "acct-smoke": {
                                    "account": { "account_id": "acct-smoke", "plan_type": "plus" }
                                }
                            }
                        })
                        .to_string(),
                    )
                } else if path.starts_with("/backend-api/promo_campaign/check_coupon") {
                    let coupon = path
                        .split("coupon=")
                        .nth(1)
                        .and_then(|s| s.split('&').next())
                        .unwrap_or("");
                    let state =
                        if coupon == "plus-1-month-free" || coupon == "plus-2-months-50-pct-off" {
                            "eligible"
                        } else {
                            "not_eligible"
                        };
                    (
                        "application/json",
                        json!({ "coupon": coupon, "state": state }).to_string(),
                    )
                } else {
                    (
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>ChatGPT Mock</title></head><body><h1>OK</h1></body></html>"
                            .to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, handle)
}

#[tokio::test]
async fn real_chrome_headless_identity_scripts_manual_and_job_hard_kill_smoke() {
    let chrome_path = find_chrome_executable()
        .expect("本机未找到 Google Chrome，无法运行 P3a 真实 Chrome 冒烟验收");
    let cancel = CancellationToken::new();

    // 1. Headless UA-CH 身份探测 + 5 分钟缓存命中
    let cache = Arc::new(HeadlessIdentityCache::default());
    let id1 = cache
        .get_or_probe(&chrome_path, &cancel)
        .await
        .expect("Headless 身份探测失败");
    assert!(
        !id1.user_agent.contains("HeadlessChrome"),
        "归一化 UA 不得含 HeadlessChrome: {}",
        id1.user_agent
    );
    assert!(id1.user_agent.contains("Chrome/"));
    if let Some(meta) = &id1.metadata {
        if let Some(brands) = meta.get("brands").and_then(|b| b.as_array()) {
            assert!(
                brands
                    .iter()
                    .all(|b| b.get("brand").and_then(|v| v.as_str()) != Some("HeadlessChrome")),
                "brands 不得残留 HeadlessChrome"
            );
        }
    }
    // 第二次立即命中缓存
    let id2 = cache.get_cached(&chrome_path).expect("身份缓存应已命中");
    assert_eq!(id1, id2);

    // 准备隔离测试核心部件
    let root = std::env::temp_dir().join(format!("keeper-chrome-smoke-{}", Uuid::new_v4()));
    let paths = AppPaths::from_roots(
        root.join("config"),
        root.join("data"),
        root.join("cache"),
        root.join("state"),
        true,
        None,
    );
    let master_key = load_or_init_master_key(&paths.ipc_key_file, &paths.database_file).unwrap();
    let sealing = SealingBox::from_master_key(&master_key);
    let repo = Arc::new(std::sync::Mutex::new(
        KeeperRepository::open(&OpenOptions::new(paths.database_file.clone())).unwrap(),
    ));
    let (events_tx, _) = broadcast::channel::<CoreEvent>(64);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        paths.data_directory.clone(),
        paths.cache_directory.clone(),
        paths.data_directory.clone(),
    ));
    let launcher = BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::clone(&cache),
        Arc::clone(&repo),
        sealing,
        proxies,
        paths.data_directory.clone(),
    );

    let (mock_port, server_handle) = start_mock_chatgpt_server().await;
    let mock_url = format!("http://127.0.0.1:{mock_port}/");

    // 2. Headless 自动化启动 + IdentityBarrier + 真实执行 chatgpt-health.js / chatgpt-promo.js + 优雅关闭归零
    let auto_profile = root.join("profile-auto");
    let handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "smoke-acc-1".into(),
                operation_id: None,
                purpose: "status-check".into(),
                effective_source: Some("manual".into()),
                user_data_dir: auto_profile,
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "fixed".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("America/New_York".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .expect("Headless Chrome 自动化启动失败");

    assert_eq!(runs.list().chrome_occupancy, 1);

    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &mock_url,
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .expect("导航到本机 Mock 页失败");

    // 验证页面内 UA-CH 与 navigator.webdriver 与时区已由 IdentityBarrier 生效
    let env_check = handle
        .client
        .evaluate(
            &handle.primary_session_id,
            "({ ua: navigator.userAgent, wd: navigator.webdriver, tz: Intl.DateTimeFormat().resolvedOptions().timeZone })",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .expect("读取页面环境失败");
    assert!(
        !env_check["ua"]
            .as_str()
            .unwrap_or("")
            .contains("HeadlessChrome"),
        "页面 UA 仍包含 HeadlessChrome: {env_check}"
    );
    assert!(
        env_check["wd"].is_null(),
        "navigator.webdriver 应为 undefined"
    );
    assert_eq!(env_check["tz"], "America/New_York");

    // 在真实 Chrome 中执行生产版 chatgpt-health.js 与 chatgpt-promo.js
    let health = check_session_on_automation(
        &handle.client,
        &handle.primary_session_id,
        &paths.data_directory,
        &HealthProbeOptions {
            capture_access_token: true,
            attempts: 1,
            retry_delay_ms: 0,
            ..HealthProbeOptions::default()
        },
        &cancel,
    )
    .await;
    assert_eq!(health.state, SESSION_OK, "health={health:?}");
    assert_eq!(health.email.as_deref(), Some("smoke@example.com"));
    assert_eq!(health.name.as_deref(), Some("Smoke User"));
    assert_eq!(
        health.access_token.as_deref(),
        Some("smoke-bearer-token-12345")
    );

    let promo_eval = probe_promo_and_plan_on_automation(
        &handle.client,
        &handle.primary_session_id,
        &paths.data_directory,
        true,
        &cancel,
    )
    .await;
    assert_eq!(promo_eval.plan_type.as_deref(), Some("plus"));
    assert_eq!(promo_eval.email.as_deref(), Some("smoke@example.com"));
    assert_eq!(promo_eval.account_id.as_deref(), Some("acct-smoke"));
    let promo = promo_eval.promo.expect("应返回 promo 结论");
    assert!(promo.ok, "promo={promo:?}");
    assert_eq!(promo.eligibility.as_deref(), Some(PROMO_BOTH));

    // 优雅关闭并验证 BrowserRun 归零、无隔离
    let auto_run_id = handle.run_id.clone();
    handle.close("smoke-auto-done").await;
    assert_eq!(runs.list().chrome_occupancy, 0);
    assert!(runs.list().quarantined.is_empty());
    assert_eq!(runs.get(&auto_run_id).unwrap().state, "closed");

    // 3. 轻量手动模式（临时窗口路径）启动 → 导航 → 正常关闭归零
    let manual_profile = root.join("profile-manual");
    let manual_handle = launcher
        .launch_manual(
            LaunchSpec {
                account_id: "tmp_smoke_manual".into(),
                operation_id: None,
                purpose: "temporary-window".into(),
                effective_source: Some("manual".into()),
                user_data_dir: manual_profile,
                headless: false,
                engine: BrowserEngine::Chrome,
                environment_mode: "fixed".into(),
                locale: Some("zh-CN".into()),
                timezone_id: Some("Asia/Shanghai".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .expect("轻量手动模式 Chrome 启动失败");
    assert_eq!(runs.list().chrome_occupancy, 1);

    manual_handle
        .manual
        .navigate(
            &manual_handle.primary_target_id,
            &mock_url,
            WaitUntil::DomContentLoaded,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .expect("手动模式导航失败");

    let manual_run_id = manual_handle.run_id.clone();
    manual_handle.close("smoke-manual-done").await;
    assert_eq!(runs.list().chrome_occupancy, 0);
    assert!(runs.list().quarantined.is_empty());
    assert_eq!(runs.get(&manual_run_id).unwrap().state, "closed");

    // 4. 异常强杀回收测试（不发 CDP Browser.close，直接经 BrowserRun / Job Object 强收整棵 Chrome 进程树）
    let kill_profile = root.join("profile-hard-kill");
    fs::create_dir_all(&kill_profile).unwrap();
    let kill_run = runs.register(RegisterRunInput {
        account_id: "smoke-hard-kill".into(),
        operation_id: None,
        purpose: "status-check".into(),
        effective_source: Some("manual".into()),
        profile_path: Some(kill_profile.to_string_lossy().into_owned()),
        headless: true,
        engine: BrowserEngine::Chrome,
        chrome_slot: None,
    });
    let mut kill_req = LaunchRequest::new(&chrome_path);
    kill_req.arguments = [
        "--headless=new",
        "--no-first-run",
        "--no-default-browser-check",
        "--no-proxy-server",
        &format!("--user-data-dir={}", kill_profile.display()),
        "about:blank",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    kill_req.hide_window = true;
    kill_req.stdio = StdioMode::Null;

    let kill_proc = launch_process(kill_req).expect("启动强杀测试 Chrome 失败");
    // 等待 Chrome 拉起 renderer/gpu 子进程
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !kill_proc.is_tree_empty().unwrap_or(true),
        "Chrome 进程树应处于活跃状态"
    );
    runs.attach_process(&kill_run.browser_run_id, kill_proc, None)
        .unwrap();

    // 不绑定 CdpClient，直接调用 close 触发 Job/PGID 强杀并核验归零
    let killed = runs
        .close(&kill_run.browser_run_id, "smoke-hard-kill")
        .await
        .unwrap();
    assert_eq!(
        killed.state, "closed",
        "异常强杀后必须验证进程树归零并收口为 closed"
    );
    assert_eq!(runs.list().chrome_occupancy, 0);
    assert!(runs.list().quarantined.is_empty());

    server_handle.abort();
    for _ in 0..10 {
        if !root.exists() || fs::remove_dir_all(&root).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn real_chrome_launching_preemption_and_user_close_preserve_status_contract() {
    if find_chrome_executable().is_err() {
        eprintln!("跳过巡检 launching 抢占冒烟测试：本机未安装 Google Chrome");
        return;
    }

    let (mock_port, server_handle) = start_mock_chatgpt_server().await;
    let mock_url = format!("http://127.0.0.1:{mock_port}/");
    let root = std::env::temp_dir().join(format!("keeper-p3a-preempt-{}", Uuid::new_v4()));
    let paths = AppPaths::from_roots(
        root.join("config"),
        root.join("data"),
        root.join("cache"),
        root.join("state"),
        true,
        None,
    );
    fs::create_dir_all(&paths.data_directory).unwrap();
    fs::write(
        paths.data_directory.join("selectors.json"),
        serde_json::json!({ "url": mock_url }).to_string(),
    )
    .unwrap();

    let core = Arc::new(
        keeper_core::KeeperCore::open(&paths, Some("0.2.21".into())).expect("打开 KeeperCore 失败"),
    );
    let acc = core
        .create_account(&keeper_core::dto::CreateAccountInput {
            note: Some("launching 阶段抢占回归".into()),
            ..Default::default()
        })
        .unwrap();

    // 预置一条已确认的健康 + 优惠状态，验证 launching 期间被抢占/关窗后不会被污染
    {
        let repo = KeeperRepository::open(&OpenOptions::new(paths.database_file.clone())).unwrap();
        let seeded = keeper_core::browser::merge_status_observation(
            None,
            keeper_core::browser::SESSION_OK,
            Some("seeded@example.com"),
            None,
            Some(&keeper_core::mail::PromoCheckOutcome {
                ok: true,
                eligibility: Some("free_trial".into()),
                detail: None,
            }),
            Some("2026-01-01T00:00:00Z"),
        );
        repo.save_account_status(&acc.id, &seeded).unwrap();
    }

    // 1. launching 事件触发后立即执行 open_page 抢占：巡检应返回 skipped(held)，且不覆盖既有观测
    let mut events_rx = core.subscribe_events();
    let core_refresh = Arc::clone(&core);
    let aid_refresh = acc.id.clone();
    let refresh_task = tokio::spawn(async move {
        core_refresh
            .refresh_account_status(&aid_refresh, None, None, None)
            .await
    });

    let wait_launching = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match events_rx.recv().await {
                Ok(evt)
                    if evt.name == "browserRun.changed"
                        && evt.payload.get("accountId").and_then(|v| v.as_str())
                            == Some(acc.id.as_str())
                        && evt.payload.get("state").and_then(|v| v.as_str())
                            == Some("launching") =>
                {
                    return evt
                        .payload
                        .get("browserRunId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => panic!("事件通道意外关闭"),
            }
        }
    })
    .await
    .expect("等待巡检进入 launching 状态超时");
    assert!(!wait_launching.is_empty());

    let opened = core
        .open_page(&acc.id, Some(&mock_url), None)
        .await
        .expect("launching 阶段开窗抢占应成功");
    assert!(opened.ok);

    let refresh_res = refresh_task
        .await
        .unwrap()
        .expect("开窗抢占时刷新应返回 skipped 而非 INTERNAL 错误");
    assert!(refresh_res.skipped, "被开窗抢占应标记 skipped=true");
    assert_eq!(refresh_res.skip_kind.as_deref(), Some("held"));

    let _ = core.close_page(&acc.id).await;
    let status_after_preempt = core.get_account_status(&acc.id).unwrap();
    assert_eq!(
        status_after_preempt.confirmed_state.as_deref(),
        Some(keeper_core::browser::SESSION_OK)
    );
    assert!(!status_after_preempt.stale);
    assert!(!status_after_preempt.promo_stale);

    // 2. launching 事件触发后立即经 browserRuns.close 主动关闭：巡检应返回 CANCELLED 且不污染观测
    let mut events_rx2 = core.subscribe_events();
    let core_refresh2 = Arc::clone(&core);
    let aid_refresh2 = acc.id.clone();
    let refresh_task2 = tokio::spawn(async move {
        core_refresh2
            .refresh_account_status(&aid_refresh2, None, None, None)
            .await
    });

    let launching_run_id = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match events_rx2.recv().await {
                Ok(evt)
                    if evt.name == "browserRun.changed"
                        && evt.payload.get("accountId").and_then(|v| v.as_str())
                            == Some(acc.id.as_str())
                        && evt.payload.get("state").and_then(|v| v.as_str())
                            == Some("launching") =>
                {
                    return evt
                        .payload
                        .get("browserRunId")
                        .and_then(|v| v.as_str())
                        .unwrap()
                        .to_string();
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => panic!("事件通道意外关闭"),
            }
        }
    })
    .await
    .expect("等待第二次巡检进入 launching 状态超时");

    let closed = core.close_browser_run(&launching_run_id).await;
    assert!(closed.ok);

    let err = refresh_task2
        .await
        .unwrap()
        .expect_err("launching 阶段主动关窗应返回 CANCELLED");
    assert_eq!(err.code, keeper_core::error::codes::CANCELLED);

    let status_after_cancel = core.get_account_status(&acc.id).unwrap();
    assert_eq!(
        status_after_cancel.confirmed_state.as_deref(),
        Some(keeper_core::browser::SESSION_OK)
    );
    assert!(!status_after_cancel.stale);
    assert!(!status_after_cancel.promo_stale);

    let _ = core.shutdown_async().await;
    server_handle.abort();
    for _ in 0..10 {
        if !root.exists() || fs::remove_dir_all(&root).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
