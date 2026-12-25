//! `keeper-core`：单进程架构的纯 Rust 业务与存储核心（无 Tauri 依赖）。

pub mod browser;
pub mod cdp;
pub mod do_pool;
pub mod dto;
pub mod error;
pub mod events;
pub mod mail;
pub mod network;
pub mod paths;
pub mod process;
pub mod profile;
pub mod runtime;
pub mod storage;
pub mod vps;

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browser::{
    build_environment_snapshot, check_selectors_for_account,
    check_selectors_for_account_with_queue, inherited_environment, is_environment_pending,
    read_account_status_dto, refresh_account_status, refresh_account_status_with_queue,
    relogin_single_account_with_queue, run_account_once, run_account_once_with_options,
    status_refresh_failure, validate_fixed_environment, AccountLockRegistry, BrowserLauncher,
    BrowserRunRegistry, IcloudEndpointConfig, IcloudMultiManager, IcloudMultiManagerOptions,
    InspectAccountContext, LoginManager, LoginOptions, OpenPageManager, RunAccountContext,
    RunAccountOptions, SelectorCheckReport, StartedLoginTask, TemporaryWindowManager, SESSION_OK,
};
use cdp::HeadlessIdentityCache;
use dto::{
    AccountCheckFailureDto, AccountCheckResultDto, AccountCredentialsInput, AccountPatch,
    AccountStatusPatchEventDto, AccountStatusResultDto, AccountTokensResultDto, AccountView,
    ActivityBlockerDto, ActivityDto, AppSettingsDto, AppSettingsPatch, BrowserRunCloseResultDto,
    BrowserRunListResultDto, ConversationSetDto, ConversationSetInput, CoreBootstrapDto,
    CoreSchedulerStateDto, CreateAccountInput, CreateGroupInput, EnvironmentResetInput,
    EnvironmentStateResultDto, EnvironmentUpdateInput, GroupDto, GroupPatch, HistoryAccountDto,
    HistoryEntryDto, JsonValue, LoginTaskDto, MailSettingsDto, MailSettingsPatch, MailTestInput,
    OpenPageEntryDto, OpenPageResultDto, OperationDto, PrepareUpdateResultDto,
    ProfileCleanResultDto, ProfileScanResultDto, QueueSnapshotDto, RemoveAccountResult,
    RemoveGroupResult, SchedulerActionResultDto,
};
use error::{codes, CoreError};
use events::CoreEvent;
use mail::{
    test_imap_connection, ImapConfig, MailTestResultDto, PlanClient, PromoCheckOutcome,
    SharedInboxRegistry,
};
use network::geo::preview_group_region;
use network::ProxyManager;
use paths::AppPaths;
use profile::{
    OwnerSources, ProfileAccountRef, ProfileKind, ProfileLeaseRegistry, ProfileMaintenanceService,
    ProfileManager, ProfileOwner, ProfileOwners,
};
use runtime::{
    BackgroundQueue, DedupeParams, OperationDeclareOptions, OperationRegistry, QueueHandlerOutcome,
    QueueSubmitRequest, RevalidateVerdict, SchedulerService, SlotManager, StatusMonitorService,
    TrackedOutcome, WorkKind, WorkSource,
};
use serde_json::json;
use storage::repository::{now_iso, KeeperRepository, OpenOptions};
use storage::sealing::{
    clear_database_secrets_in_conn, load_or_init_master_key, MasterKey, SealingBox, StagedMasterKey,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// 组更新/删除的返回结果（含需同步刷新的成员账号视图）。
#[derive(Debug, Clone)]
pub struct GroupUpdateOutcome {
    pub group: GroupDto,
    pub affected_accounts: Vec<AccountView>,
}

#[derive(Debug, Clone)]
pub struct GroupRemoveOutcome {
    pub result: RemoveGroupResult,
    pub affected_accounts: Vec<AccountView>,
}

/// 单进程宿主核心入口。
pub struct KeeperCore {
    vps: vps::VpsManager,
    do_pool: do_pool::DoPoolManager,
    do_browsers: Arc<do_pool::DoAccountBrowserManager>,
    instance_id: String,
    revision: AtomicU32,
    paths: AppPaths,
    resource_root: PathBuf,
    sealing: SealingBox,
    repo: Arc<Mutex<KeeperRepository>>,
    events_tx: broadcast::Sender<CoreEvent>,
    proxies: Arc<ProxyManager>,
    inbox_registry: Arc<SharedInboxRegistry>,
    slots: Arc<SlotManager>,
    account_locks: Arc<AccountLockRegistry>,
    browser_runs: Arc<BrowserRunRegistry>,
    browser_launcher: Arc<BrowserLauncher>,
    open_pages: Arc<OpenPageManager>,
    login: Arc<LoginManager>,
    icloud: Arc<IcloudMultiManager>,
    temporary_windows: Arc<TemporaryWindowManager>,
    operations: Arc<OperationRegistry>,
    queue: Arc<BackgroundQueue>,
    scheduler: Arc<SchedulerService>,
    status_monitor: Arc<StatusMonitorService>,
    profile_manager: Arc<ProfileManager>,
    profile_maintenance: Arc<ProfileMaintenanceService>,
    draining: AtomicBool,
    shutdown_cancel: CancellationToken,
    account_query_cancel: Mutex<Option<CancellationToken>>,
}

impl KeeperCore {
    /// 按四目录根打开核心：先 fail-closed 校验/加载共享配置根 `ipc.key`，再打开并迁移 `keeper.db`，
    /// 最后将上次残留的非终态 `operations` 收口为 `cancelled`。
    pub fn open(paths: &AppPaths, app_version: Option<String>) -> Result<Self, CoreError> {
        Self::open_with_resource_root(paths, None, app_version)
    }

    pub fn open_with_resource_root(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        let master_key = load_or_init_master_key(&paths.ipc_key_file, &paths.database_file)?;
        Self::open_with_master_key(paths, resource_root, master_key, app_version)
    }

    /// 经用户明确二次确认后：先验证数据库版本、迁移账本与完整性（不兼容库原样保留密钥与密文），
    /// 再提交清空 4 类密文列的事务，最后原子发布新 `ipc.key` 并打开核心。
    pub fn reset_key_and_open(
        paths: &AppPaths,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        Self::reset_key_and_open_with_resource_root(paths, None, app_version)
    }

    pub fn reset_key_and_open_with_resource_root(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        let options = OpenOptions {
            database_file: paths.database_file.clone(),
            backup_directory: Some(paths.backups_directory.clone()),
            backup_retention: 3,
            app_version: app_version.clone(),
        };
        let staged = StagedMasterKey::stage(&paths.ipc_key_file)?;
        if paths.database_file.exists() {
            let mut repo = KeeperRepository::open(&options)?;
            clear_database_secrets_in_conn(repo.connection_mut())?;
            let master_key = staged.publish()?;
            repo.vps_recover()?;
            repo.do_pool_recover()?;
            repo.cancel_unfinished_operations("应用重启，任务已中断")?;
            Ok(Self::from_parts(paths, resource_root, master_key, repo))
        } else {
            let master_key = staged.publish()?;
            Self::open_with_master_key(paths, resource_root, master_key, app_version)
        }
    }

    fn open_with_master_key(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        master_key: MasterKey,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        let options = OpenOptions {
            database_file: paths.database_file.clone(),
            backup_directory: Some(paths.backups_directory.clone()),
            backup_retention: 3,
            app_version,
        };
        let repo = KeeperRepository::open(&options)?;
        repo.vps_recover()?;
        repo.do_pool_recover()?;
        repo.cancel_unfinished_operations("应用重启，任务已中断")?;
        Ok(Self::from_parts(paths, resource_root, master_key, repo))
    }

    fn from_parts(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        master_key: MasterKey,
        repo: KeeperRepository,
    ) -> Self {
        let repo = Arc::new(Mutex::new(repo));
        let sealing = SealingBox::from_master_key(&master_key);
        let (events_tx, _) = broadcast::channel(512);
        let resolved_resource_root = resource_root.unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(PathBuf::from))
                .unwrap_or_else(|| paths.data_directory.clone())
        });
        let proxies = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            paths.data_directory.clone(),
            paths.cache_directory.clone(),
            resolved_resource_root.clone(),
        ));
        let slots = Arc::new(SlotManager::default());
        let account_locks = Arc::new(AccountLockRegistry::new());
        let browser_runs = Arc::new(BrowserRunRegistry::with_locks(
            events_tx.clone(),
            Arc::clone(&account_locks),
        ));
        let identity_cache = Arc::new(HeadlessIdentityCache::default());
        let profile_leases = ProfileLeaseRegistry::new();
        let browser_launcher = Arc::new(
            BrowserLauncher::with_slots(
                Arc::clone(&browser_runs),
                Arc::clone(&slots),
                Arc::clone(&identity_cache),
                Arc::clone(&repo),
                sealing.clone(),
                Arc::clone(&proxies),
                paths.data_directory.clone(),
            )
            .with_profile_leases(Arc::clone(&profile_leases)),
        );
        let open_pages = Arc::new(OpenPageManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&account_locks),
            Arc::clone(&browser_runs),
            Arc::clone(&browser_launcher),
            events_tx.clone(),
            paths.data_directory.clone(),
            resolved_resource_root.clone(),
        ));
        let login = Arc::new(LoginManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&account_locks),
            Arc::clone(&browser_launcher),
            Arc::clone(&open_pages),
            events_tx.clone(),
            paths.data_directory.clone(),
            resolved_resource_root.clone(),
        ));
        let icloud = IcloudMultiManager::new(IcloudMultiManagerOptions {
            repo: Arc::clone(&repo),
            browser_runs: Arc::clone(&browser_runs),
            launcher: Arc::clone(&browser_launcher),
            events_tx: events_tx.clone(),
            data_dir: paths.data_directory.clone(),
            endpoints: IcloudEndpointConfig::default(),
            clock: None,
            browser_factory: None,
            max_background_concurrency: None,
            max_delete_concurrency: None,
        });
        let temporary_windows = Arc::new(TemporaryWindowManager::new(
            Arc::clone(&repo),
            Arc::clone(&proxies),
            Arc::clone(&browser_runs),
            Arc::clone(&browser_launcher),
            events_tx.clone(),
            paths.data_directory.clone(),
        ));
        let do_browsers = Arc::new(do_pool::DoAccountBrowserManager::new(
            Arc::clone(&repo),
            Arc::clone(&proxies),
            Arc::clone(&browser_runs),
            Arc::clone(&browser_launcher),
            events_tx.clone(),
            paths.data_directory.clone(),
        ));
        let inbox_registry = Arc::new(SharedInboxRegistry::new());

        let operations = Arc::new(OperationRegistry::new(Arc::clone(&repo), events_tx.clone()));
        operations.restore();

        let queue = BackgroundQueue::new(
            Arc::clone(&operations),
            Arc::clone(&slots),
            Arc::clone(&account_locks),
            Arc::clone(&browser_runs),
            events_tx.clone(),
        );
        let scheduler =
            SchedulerService::new(Arc::clone(&repo), events_tx.clone(), Arc::clone(&queue));
        let status_monitor = StatusMonitorService::new(
            Arc::clone(&repo),
            Arc::clone(&account_locks),
            Arc::clone(&queue),
        );
        let profile_manager = Arc::new(
            ProfileManager::new(paths.data_directory.clone(), Arc::clone(&account_locks))
                .with_browser_guards(Arc::clone(&profile_leases), Arc::clone(&browser_runs))
                .with_owner_sources(profile_owner_sources(
                    Arc::clone(&repo),
                    Arc::clone(&temporary_windows),
                    Arc::clone(&icloud),
                    Arc::clone(&do_browsers),
                )),
        );
        let profile_maintenance = ProfileMaintenanceService::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&account_locks),
            Arc::clone(&profile_manager),
        );
        {
            // 任何浏览器关闭后都检查一次对应 Profile 的缓存（临时窗口、iCloud、DO 走这里；
            // ChatGPT 账号另有队列结束与关闭网页两个触发点）。
            let maint = Arc::downgrade(&profile_maintenance);
            let mut rx = events_tx.subscribe();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) if ev.name == "browserRun.changed" => {
                                let closed = ev.payload.get("state").and_then(|v| v.as_str())
                                    == Some("closed");
                                let path = ev.payload.get("profilePath").and_then(|v| v.as_str());
                                if let (true, Some(path)) = (closed, path) {
                                    let Some(svc) = maint.upgrade() else { break };
                                    svc.schedule_path(std::path::Path::new(path));
                                }
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }
        }

        // 组合根：注册统一后台队列复验、调度联动与四类执行处理器（全部通过 Weak 打破环引用）
        {
            let rev_repo = Arc::clone(&repo);
            let rev_sealing = sealing.clone();
            let rev_locks = Arc::clone(&account_locks);
            queue.configure_revalidate(Arc::new(move |account_id, _kind, source, params| {
                if rev_locks.is_quarantined(account_id) {
                    return RevalidateVerdict::failed_precheck("该账号的 Chrome 未能回收，已隔离");
                }
                let Ok(repo) = rev_repo.lock() else {
                    return RevalidateVerdict::failed_precheck("存储锁已损坏");
                };
                let Ok(account_opt) = repo.get_account(account_id, &rev_sealing) else {
                    return RevalidateVerdict::failed_precheck("读取账号失败");
                };
                let Some(account) = account_opt else {
                    return RevalidateVerdict::lifecycle_cancel("账号已删除或已停用");
                };
                if source == WorkSource::Scheduled && !account.enabled {
                    return RevalidateVerdict::lifecycle_cancel("账号已删除或已停用");
                }
                let override_pid = params.proxy_id.as_deref().filter(|s| !s.trim().is_empty());
                let proxy_id = override_pid.or(account.proxy_id.as_deref());
                if let Some(pid) = proxy_id {
                    let store = match repo.read_proxy_store() {
                        Ok(s) => s,
                        Err(_) => {
                            return RevalidateVerdict::failed_precheck("读取代理配置失败");
                        }
                    };
                    let valid = store
                        .nodes
                        .iter()
                        .find(|n| n.id == pid)
                        .is_some_and(|n| n.enabled && !n.missing);
                    if !valid {
                        return RevalidateVerdict::failed_precheck(if override_pid.is_some() {
                            "所选巡检节点不可用"
                        } else {
                            "分组绑定的代理节点不可用"
                        });
                    }
                }
                RevalidateVerdict::allow()
            }));

            let sched_weak = Arc::downgrade(&scheduler);
            queue.configure_scheduler_running(Arc::new(move || {
                sched_weak.upgrade().is_some_and(|svc| svc.is_running())
            }));

            let settled_sched = Arc::downgrade(&scheduler);
            let settled_maint = Arc::downgrade(&profile_maintenance);
            let settled_repo = Arc::clone(&repo);
            let settled_events = events_tx.clone();
            queue.configure_on_settled(Arc::new(move |ev| {
                if ev.work_kind == WorkKind::AccountRun && ev.settles_run && !ev.history_attempted {
                    let entry = HistoryEntryDto {
                        time: Some(now_iso()),
                        ok: Some(ev.ok),
                        set_name: None,
                        topic: None,
                        total_rounds: 0,
                        target_rounds: None,
                        stop_reason: Some("precheck-failed".into()),
                        error: ev.reason.clone(),
                        need_reauth: false,
                        rounds: Vec::new(),
                    };
                    let src = if ev.effective_source == WorkSource::Scheduled {
                        "scheduled"
                    } else {
                        "manual"
                    };
                    if let Ok(r) = settled_repo.lock() {
                        let _ = r.append_history(&ev.account_id, &entry, src);
                    }
                    let _ = settled_events.send(CoreEvent::new(
                        "history.appended",
                        json!({
                            "accountId": ev.account_id,
                            "entry": entry,
                        }),
                    ));
                }
                if let Some(svc) = settled_sched.upgrade() {
                    svc.on_account_run_settled(&ev);
                }
                if let Some(maint) = settled_maint.upgrade() {
                    maint.schedule(&ev.account_id);
                }
            }));

            // 1. AccountRun 处理器
            {
                let h_repo = Arc::clone(&repo);
                let h_sealing = sealing.clone();
                let h_locks = Arc::clone(&account_locks);
                let h_launcher = Arc::clone(&browser_launcher);
                let h_pages = Arc::clone(&open_pages);
                let h_events = events_tx.clone();
                let h_data = paths.data_directory.clone();
                let h_res = resolved_resource_root.clone();
                let h_sched = Arc::downgrade(&scheduler);
                queue.register_handler(
                    WorkKind::AccountRun,
                    Arc::new(move |qctx| {
                        let h_repo = Arc::clone(&h_repo);
                        let h_sealing = h_sealing.clone();
                        let h_locks = Arc::clone(&h_locks);
                        let h_launcher = Arc::clone(&h_launcher);
                        let h_pages = Arc::clone(&h_pages);
                        let h_events = h_events.clone();
                        let h_data = h_data.clone();
                        let h_res = h_res.clone();
                        let h_sched = h_sched.clone();
                        Box::pin(async move {
                            if let Some(svc) = h_sched.upgrade() {
                                svc.note_busy(&qctx.account_id, true);
                            }
                            let source = qctx.effective_source();
                            let check_promo_override = if source == WorkSource::Scheduled {
                                Some(
                                    h_repo
                                        .lock()
                                        .ok()
                                        .and_then(|r| r.get_settings().ok())
                                        .is_some_and(|s| s.scheduled_promo_check_enabled),
                                )
                            } else {
                                None
                            };
                            let ctx = RunAccountContext {
                                repo: &h_repo,
                                sealing: &h_sealing,
                                locks: &h_locks,
                                launcher: &h_launcher,
                                open_pages: &h_pages,
                                events_tx: &h_events,
                                data_dir: &h_data,
                                resource_root: &h_res,
                            };
                            let val = run_account_once_with_options(
                                &ctx,
                                &qctx.account_id,
                                Some(qctx.operation_id.clone()),
                                RunAccountOptions {
                                    already_locked: true,
                                    purpose: WorkKind::AccountRun.browser_purpose(source),
                                    effective_source: source.as_str().to_string(),
                                    history_source: if source == WorkSource::Scheduled {
                                        "scheduled"
                                    } else {
                                        "manual"
                                    },
                                    check_promo_override,
                                    headless_override: qctx.dedupe_params.headless,
                                    queue_ctx: Some(&qctx),
                                },
                                &qctx.cancel,
                            )
                            .await?;
                            let result_dto = serde_json::from_value::<JsonValue>(val).ok();
                            Ok(QueueHandlerOutcome {
                                ok: true,
                                state: Some("succeeded".into()),
                                message: Some("自动对话执行完成".into()),
                                result: result_dto,
                                history_attempted: true,
                            })
                        })
                    }),
                );
            }

            // 2. StatusCheck 处理器
            {
                let h_repo = Arc::clone(&repo);
                let h_sealing = sealing.clone();
                let h_proxies = Arc::clone(&proxies);
                let h_inbox = Arc::clone(&inbox_registry);
                let h_locks = Arc::clone(&account_locks);
                let h_launcher = Arc::clone(&browser_launcher);
                let h_pages = Arc::clone(&open_pages);
                let h_events = events_tx.clone();
                let h_data = paths.data_directory.clone();
                let h_res = resolved_resource_root.clone();
                queue.register_handler(
                    WorkKind::StatusCheck,
                    Arc::new(move |qctx| {
                        let h_repo = Arc::clone(&h_repo);
                        let h_sealing = h_sealing.clone();
                        let h_proxies = Arc::clone(&h_proxies);
                        let h_inbox = h_inbox.clone();
                        let h_locks = Arc::clone(&h_locks);
                        let h_launcher = Arc::clone(&h_launcher);
                        let h_pages = Arc::clone(&h_pages);
                        let h_events = h_events.clone();
                        let h_data = h_data.clone();
                        let h_res = h_res.clone();
                        Box::pin(async move {
                            let ctx = InspectAccountContext {
                                repo: &h_repo,
                                sealing: &h_sealing,
                                proxies: &h_proxies,
                                inbox_registry: &h_inbox,
                                locks: &h_locks,
                                launcher: &h_launcher,
                                open_pages: &h_pages,
                                events_tx: &h_events,
                                data_dir: &h_data,
                                resource_root: &h_res,
                            };
                            let status = refresh_account_status_with_queue(
                                &ctx,
                                &qctx.account_id,
                                qctx.dedupe_params.proxy_id.as_deref(),
                                qctx.dedupe_params.auto_relogin,
                                Some(qctx.operation_id.clone()),
                                Some(&qctx),
                                &qctx.cancel,
                            )
                            .await?;
                            if let Some(failure) = status_refresh_failure(&status) {
                                return Err(CoreError::internal(failure));
                            }
                            let msg = if status.token_status.as_deref() == Some("saved") {
                                "巡检完成，已保存 accessToken".into()
                            } else {
                                "状态刷新完成".into()
                            };
                            let result_dto = serde_json::to_value(&status)
                                .ok()
                                .and_then(|v| serde_json::from_value::<JsonValue>(v).ok());
                            Ok(QueueHandlerOutcome {
                                ok: true,
                                state: Some("succeeded".into()),
                                message: Some(msg),
                                result: result_dto,
                                history_attempted: false,
                            })
                        })
                    }),
                );
            }

            // 3. SelectorCheck 处理器
            {
                let h_repo = Arc::clone(&repo);
                let h_sealing = sealing.clone();
                let h_locks = Arc::clone(&account_locks);
                let h_launcher = Arc::clone(&browser_launcher);
                let h_pages = Arc::clone(&open_pages);
                let h_events = events_tx.clone();
                let h_data = paths.data_directory.clone();
                let h_res = resolved_resource_root.clone();
                queue.register_handler(
                    WorkKind::SelectorCheck,
                    Arc::new(move |qctx| {
                        let h_repo = Arc::clone(&h_repo);
                        let h_sealing = h_sealing.clone();
                        let h_locks = Arc::clone(&h_locks);
                        let h_launcher = Arc::clone(&h_launcher);
                        let h_pages = Arc::clone(&h_pages);
                        let h_events = h_events.clone();
                        let h_data = h_data.clone();
                        let h_res = h_res.clone();
                        Box::pin(async move {
                            let ctx = RunAccountContext {
                                repo: &h_repo,
                                sealing: &h_sealing,
                                locks: &h_locks,
                                launcher: &h_launcher,
                                open_pages: &h_pages,
                                events_tx: &h_events,
                                data_dir: &h_data,
                                resource_root: &h_res,
                            };
                            let deep = qctx.dedupe_params.depth.as_deref() == Some("conversation");
                            let report = check_selectors_for_account_with_queue(
                                &ctx,
                                &qctx.account_id,
                                deep,
                                Some(qctx.operation_id.clone()),
                                Some(&qctx),
                                &qctx.cancel,
                            )
                            .await?;
                            let summary = report.summary.clone();
                            let ok = report.ok;
                            let reason = report.reason.clone();
                            let result_dto = serde_json::to_value(&report)
                                .ok()
                                .and_then(|v| serde_json::from_value::<JsonValue>(v).ok());
                            qctx.set_custom_stage("complete", Some(summary.clone()));
                            if !ok {
                                return Err(CoreError::internal(
                                    reason.unwrap_or_else(|| summary.clone()),
                                ));
                            }
                            Ok(QueueHandlerOutcome {
                                ok: true,
                                state: Some("succeeded".into()),
                                message: Some(summary),
                                result: result_dto,
                                history_attempted: false,
                            })
                        })
                    }),
                );
            }

            // 4. AccountRelogin 处理器（供批量自动重登经统一后台队列调度）
            {
                let h_repo = Arc::clone(&repo);
                let h_sealing = sealing.clone();
                let h_proxies = Arc::clone(&proxies);
                let h_inbox = Arc::clone(&inbox_registry);
                let h_locks = Arc::clone(&account_locks);
                let h_launcher = Arc::clone(&browser_launcher);
                let h_pages = Arc::clone(&open_pages);
                let h_events = events_tx.clone();
                let h_data = paths.data_directory.clone();
                let h_res = resolved_resource_root.clone();
                queue.register_handler(
                    WorkKind::AccountRelogin,
                    Arc::new(move |qctx| {
                        let h_repo = Arc::clone(&h_repo);
                        let h_sealing = h_sealing.clone();
                        let h_proxies = Arc::clone(&h_proxies);
                        let h_inbox = h_inbox.clone();
                        let h_locks = Arc::clone(&h_locks);
                        let h_launcher = Arc::clone(&h_launcher);
                        let h_pages = Arc::clone(&h_pages);
                        let h_events = h_events.clone();
                        let h_data = h_data.clone();
                        let h_res = h_res.clone();
                        Box::pin(async move {
                            let ctx = InspectAccountContext {
                                repo: &h_repo,
                                sealing: &h_sealing,
                                proxies: &h_proxies,
                                inbox_registry: &h_inbox,
                                locks: &h_locks,
                                launcher: &h_launcher,
                                open_pages: &h_pages,
                                events_tx: &h_events,
                                data_dir: &h_data,
                                resource_root: &h_res,
                            };
                            let (promo_opt, fail_opt) = relogin_single_account_with_queue(
                                &ctx,
                                &qctx.account_id,
                                qctx.dedupe_params.proxy_id.as_deref(),
                                qctx.dedupe_params.force,
                                qctx.dedupe_params.headless,
                                Some(qctx.operation_id.clone()),
                                Some(&qctx),
                                &qctx.cancel,
                            )
                            .await?;
                            if let Some(detail) = fail_opt {
                                return Err(CoreError::internal(detail));
                            }
                            let result_dto = serde_json::from_value::<JsonValue>(json!({
                                "promoEligibility": promo_opt,
                            }))
                            .ok();
                            Ok(QueueHandlerOutcome {
                                ok: true,
                                state: Some("succeeded".into()),
                                message: Some("自动重登完成".into()),
                                result: result_dto,
                                history_attempted: false,
                            })
                        })
                    }),
                );
            }
        }

        Self {
            vps: vps::VpsManager::default(),
            do_pool: do_pool::DoPoolManager::default(),
            do_browsers,
            instance_id: uuid::Uuid::new_v4().to_string(),
            revision: AtomicU32::new(1),
            paths: paths.clone(),
            resource_root: resolved_resource_root,
            sealing,
            repo,
            events_tx,
            proxies,
            inbox_registry,
            slots,
            account_locks,
            browser_runs,
            browser_launcher,
            open_pages,
            login,
            icloud,
            temporary_windows,
            operations,
            queue,
            scheduler,
            status_monitor,
            profile_manager,
            profile_maintenance,
            draining: AtomicBool::new(false),
            shutdown_cancel: CancellationToken::new(),
            account_query_cancel: Mutex::new(None),
        }
    }

    pub fn proxies(&self) -> &ProxyManager {
        &self.proxies
    }

    pub fn inbox_registry(&self) -> &SharedInboxRegistry {
        &self.inbox_registry
    }

    pub fn slots(&self) -> &Arc<SlotManager> {
        &self.slots
    }

    pub fn operations(&self) -> &Arc<OperationRegistry> {
        &self.operations
    }

    pub fn queue(&self) -> &Arc<BackgroundQueue> {
        &self.queue
    }

    pub fn scheduler(&self) -> &Arc<SchedulerService> {
        &self.scheduler
    }

    pub fn status_monitor(&self) -> &Arc<StatusMonitorService> {
        &self.status_monitor
    }

    pub fn profile_manager(&self) -> &Arc<ProfileManager> {
        &self.profile_manager
    }

    pub fn profile_maintenance(&self) -> &Arc<ProfileMaintenanceService> {
        &self.profile_maintenance
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn ensure_not_draining(&self) -> Result<(), CoreError> {
        if self.is_draining() || self.browser_launcher.is_shutting_down() {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "核心正在排空准备更新或退出，暂时拒绝写入",
                false,
            ));
        }
        Ok(())
    }

    pub fn browser_runs(&self) -> &Arc<BrowserRunRegistry> {
        &self.browser_runs
    }

    pub fn account_locks(&self) -> &Arc<AccountLockRegistry> {
        &self.account_locks
    }

    pub fn open_pages(&self) -> &Arc<OpenPageManager> {
        &self.open_pages
    }

    pub fn login(&self) -> &Arc<LoginManager> {
        &self.login
    }

    pub fn icloud(&self) -> &Arc<IcloudMultiManager> {
        &self.icloud
    }

    pub fn browser_launcher(&self) -> &Arc<BrowserLauncher> {
        &self.browser_launcher
    }

    /// 启动后台编排服务（队列事件唤醒、状态巡检、Profile 维护、iCloud 排期与调度器恢复）。
    pub fn start_background_services(&self) {
        self.queue.start_event_listeners();
        self.icloud.start_scheduler();
        self.profile_maintenance.start();
        self.status_monitor.start();
        self.scheduler.restore_schedule();
        if self.scheduler.status().enabled {
            let _ = self.scheduler.start();
        }
    }

    pub fn temporary_windows(&self) -> &Arc<TemporaryWindowManager> {
        &self.temporary_windows
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CoreEvent> {
        self.events_tx.subscribe()
    }

    pub fn emit_event(&self, name: &'static str, payload: serde_json::Value) {
        let _ = self.events_tx.send(CoreEvent::new(name, payload));
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn next_revision(&self) -> u32 {
        self.revision.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn lock_repo(&self) -> Result<std::sync::MutexGuard<'_, KeeperRepository>, CoreError> {
        self.repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏，请重启应用"))
    }

    /// 生成全量启动快照。
    pub fn bootstrap(&self) -> Result<CoreBootstrapDto, CoreError> {
        let proxies = self.proxies.get_state()?;
        let open_pages = self.open_pages.list_open_pages();
        let temporary_windows = self.temporary_windows.list()?;
        let temporary_window_groups = self.temporary_windows.list_groups()?;
        let temporary_windows_trash = self.temporary_windows.list_trash()?;
        let temporary_window_homepage_presets = self.temporary_windows.list_homepage_presets()?;
        let icloud = Some(self.icloud.overview());
        let scheduler = self.scheduler.status();
        let (operations, active_operations) = self.operations.list_bootstrap();

        let repo = self.lock_repo()?;
        let mut accounts = repo.list_accounts(&self.sealing)?;
        for account in &mut accounts {
            account.page_open = open_pages.contains_key(&account.id);
            if let Some(sched) = scheduler.accounts.get(&account.id) {
                account.running = sched.busy;
                if sched.next_at.is_some() {
                    account.next_run_at = sched.next_at.clone();
                }
                if sched.last_at.is_some() {
                    account.last_run_at = sched.last_at.clone();
                }
            }
        }
        let raw_statuses = repo.list_all_account_statuses()?;
        let mut statuses = BTreeMap::new();
        for (id, rec) in raw_statuses {
            if let Ok(val) = serde_json::to_value(&rec) {
                if let Ok(jv) = serde_json::from_value::<JsonValue>(val) {
                    statuses.insert(id, jv);
                }
            }
        }
        let groups = repo.list_groups()?;
        let conversations = repo.list_conversations()?;
        let history_accounts = repo.list_history_accounts()?;
        let settings = repo.get_settings()?;

        Ok(CoreBootstrapDto {
            instance_id: self.instance_id.clone(),
            revision: self.revision.load(Ordering::Relaxed),
            accounts,
            statuses,
            open_pages,
            temporary_windows,
            temporary_window_groups,
            temporary_windows_trash,
            temporary_window_homepage_presets,
            icloud,
            groups,
            proxies,
            conversations,
            scheduler,
            settings,
            operations,
            active_operations,
            history_accounts,
            draining: self.is_draining() || self.browser_launcher.is_shutting_down(),
        })
    }

    // -------------------------------------------------------------------------
    // 账号 CRUD
    // -------------------------------------------------------------------------

    fn with_page_open(&self, mut view: AccountView) -> AccountView {
        view.page_open = self.open_pages.is_page_open(&view.id);
        view.running = self.scheduler.is_account_busy(&view.id);
        view
    }

    fn collect_profile_account_refs(&self) -> Result<Vec<ProfileAccountRef>, CoreError> {
        let repo = self.lock_repo()?;
        let accounts = repo.list_accounts(&self.sealing)?;
        Ok(accounts
            .into_iter()
            .map(|a| {
                let label = a
                    .email
                    .clone()
                    .or_else(|| a.gpt_name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!a.note.trim().is_empty()).then(|| a.note.clone()))
                    .unwrap_or_else(|| a.id.clone());
                ProfileAccountRef {
                    id: a.id,
                    label,
                    profile_dir: a.profile_dir,
                }
            })
            .collect())
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountView>, CoreError> {
        let repo = self.lock_repo()?;
        let accounts = repo
            .list_accounts(&self.sealing)?
            .into_iter()
            .map(|a| self.with_page_open(a))
            .collect();
        Ok(accounts)
    }

    pub fn create_account(&self, input: &CreateAccountInput) -> Result<AccountView, CoreError> {
        self.ensure_not_draining()?;
        let account = {
            let mut repo = self.lock_repo()?;
            self.with_page_open(repo.create_account(input, &self.sealing)?)
        };
        if account.enabled {
            self.scheduler.schedule_account_if_running(&account.id);
        }
        self.queue.bump_config_epoch();
        self.next_revision();
        Ok(account)
    }

    pub fn update_account(&self, id: &str, patch: &AccountPatch) -> Result<AccountView, CoreError> {
        self.ensure_not_draining()?;
        let account = {
            let repo = self.lock_repo()?;
            self.with_page_open(repo.update_account(id, patch, &self.sealing)?)
        };
        if account.enabled {
            self.scheduler.schedule_account_if_running(&account.id);
        } else {
            self.scheduler.unschedule_account(&account.id, false);
        }
        self.queue.bump_config_epoch();
        self.next_revision();
        Ok(account)
    }

    pub fn remove_account(&self, id: &str) -> Result<RemoveAccountResult, CoreError> {
        self.remove_account_with_action(id, "detach")
    }

    /// `[F2]` 删除账号并按 `profile_action`（`detach` / `archive` / `purge`）事务式处理磁盘 Profile 目录。
    ///
    /// 三种动作均先取得账号级排他锁并持续至文件操作及数据库提交/回滚全部结束，彻底杜绝并发抢占 Profile 目录。
    pub fn remove_account_with_action(
        &self,
        id: &str,
        profile_action: &str,
    ) -> Result<RemoveAccountResult, CoreError> {
        self.ensure_not_draining()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        let _account_lock = self.account_locks.try_acquire(id).map_err(|err| {
            if err.code == codes::BUSY {
                CoreError::new(
                    codes::RESOURCE_BUSY,
                    "该账号正在使用中，请先关闭窗口或等待任务结束",
                    true,
                )
            } else {
                err
            }
        })?;
        let all_refs = self.collect_profile_account_refs()?;
        let target = all_refs
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .ok_or_else(|| CoreError::not_found("账号不存在"))?;

        let profile_result = self
            .profile_manager
            .remove_account_with_profile_holding_lock(&target, profile_action, &all_refs, || {
                let repo = self.lock_repo()?;
                repo.remove_account(id)
            })?;

        self.queue.cancel_for_account(id, "账号已删除");
        self.scheduler.unschedule_account(id, true);
        self.queue.bump_config_epoch();
        self.next_revision();
        Ok(RemoveAccountResult {
            ok: true,
            profile: Some(profile_result),
        })
    }

    // -------------------------------------------------------------------------
    // 分组 CRUD
    // -------------------------------------------------------------------------

    pub fn list_groups(&self) -> Result<Vec<GroupDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_groups()
    }

    pub fn create_group(&self, input: &CreateGroupInput) -> Result<GroupDto, CoreError> {
        self.ensure_not_draining()?;
        let repo = self.lock_repo()?;
        let group = repo.create_group(input)?;
        self.next_revision();
        Ok(group)
    }

    pub fn get_group(&self, id: &str) -> Result<Option<GroupDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.get_group(id)
    }

    pub fn update_group(
        &self,
        id: &str,
        patch: &GroupPatch,
    ) -> Result<GroupUpdateOutcome, CoreError> {
        self.ensure_not_draining()?;
        let outcome = {
            let repo = self.lock_repo()?;
            let group = repo.update_group(id, patch)?;
            let member_ids = repo.list_account_ids_in_group(&group.id)?;
            let mut affected_accounts = Vec::with_capacity(member_ids.len());
            for account_id in member_ids {
                if let Some(view) = repo.get_account(&account_id, &self.sealing)? {
                    affected_accounts.push(self.with_page_open(view));
                }
            }
            GroupUpdateOutcome {
                group,
                affected_accounts,
            }
        };
        self.queue.bump_config_epoch();
        self.next_revision();
        Ok(outcome)
    }

    pub fn remove_group(&self, id: &str) -> Result<GroupRemoveOutcome, CoreError> {
        self.ensure_not_draining()?;
        let outcome = {
            let repo = self.lock_repo()?;
            let affected_ids = repo.remove_group(id)?;
            let mut affected_accounts = Vec::with_capacity(affected_ids.len());
            for account_id in affected_ids {
                if let Some(view) = repo.get_account(&account_id, &self.sealing)? {
                    affected_accounts.push(self.with_page_open(view));
                }
            }
            GroupRemoveOutcome {
                result: RemoveGroupResult { ok: true },
                affected_accounts,
            }
        };
        self.queue.bump_config_epoch();
        self.next_revision();
        Ok(outcome)
    }

    // -------------------------------------------------------------------------
    // 设置读写
    // -------------------------------------------------------------------------

    pub fn get_settings(&self) -> Result<AppSettingsDto, CoreError> {
        let repo = self.lock_repo()?;
        repo.get_settings()
    }

    pub fn update_settings(&self, patch: &AppSettingsPatch) -> Result<AppSettingsDto, CoreError> {
        self.ensure_not_draining()?;
        let settings = {
            let repo = self.lock_repo()?;
            repo.update_settings(patch)?
        };
        self.status_monitor.restart();
        self.queue.bump_config_epoch();
        self.next_revision();
        Ok(settings)
    }

    // -------------------------------------------------------------------------
    // P2 接码邮箱、账号登录凭据、accessToken 与套餐/优惠批量查询
    // -------------------------------------------------------------------------

    pub fn get_mail_settings(&self) -> Result<MailSettingsDto, CoreError> {
        let repo = self.lock_repo()?;
        repo.get_mail_settings(&self.sealing)
    }

    pub fn update_mail_settings(
        &self,
        patch: &MailSettingsPatch,
    ) -> Result<MailSettingsDto, CoreError> {
        self.ensure_not_draining()?;
        let repo = self.lock_repo()?;
        let updated = repo.update_mail_settings(&self.sealing, patch)?;
        self.next_revision();
        Ok(updated)
    }

    pub async fn test_mail_connection(
        &self,
        input: &MailTestInput,
    ) -> Result<MailTestResultDto, CoreError> {
        let saved = {
            let repo = self.lock_repo()?;
            repo.get_imap_secret_config(&self.sealing)?
        };
        let host = input
            .imap_host
            .as_deref()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| saved.as_ref().map(|s| s.host.clone()).unwrap_or_default());
        let port = input
            .imap_port
            .unwrap_or_else(|| saved.as_ref().map(|s| s.port).unwrap_or(993));
        let tls = input
            .imap_tls
            .unwrap_or_else(|| saved.as_ref().map(|s| s.tls).unwrap_or(true));
        let user = input
            .imap_user
            .as_deref()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| saved.as_ref().map(|s| s.user.clone()).unwrap_or_default());
        let password = match input.imap_password.as_deref().filter(|s| !s.is_empty()) {
            Some(explicit) => explicit.to_string(),
            None => match saved.as_ref() {
                // [F8] 仅当主机、端口、TLS 与用户名全部一致时才复用已保存授权码。
                Some(s)
                    if host.eq_ignore_ascii_case(s.host.as_str())
                        && port == s.port
                        && tls == s.tls
                        && user.eq_ignore_ascii_case(s.user.as_str()) =>
                {
                    s.password.clone()
                }
                _ => String::new(),
            },
        };
        Ok(test_imap_connection(&ImapConfig {
            host,
            port,
            tls,
            user,
            password,
        })
        .await)
    }

    pub fn set_account_credentials(
        &self,
        input: &AccountCredentialsInput,
    ) -> Result<AccountView, CoreError> {
        self.ensure_not_draining()?;
        let repo = self.lock_repo()?;
        let updated = self.with_page_open(repo.set_account_credentials_full(&self.sealing, input)?);
        self.next_revision();
        Ok(updated)
    }

    pub fn read_access_tokens(&self, ids: &[String]) -> Result<AccountTokensResultDto, CoreError> {
        let unique = normalize_account_ids(ids)?;
        if unique.len() > 100 {
            return Err(CoreError::validation("单次读取最多支持 100 个账号"));
        }
        let repo = self.lock_repo()?;
        let mut tokens = Vec::new();
        for id in &unique {
            if let Some((_, token)) = repo.get_access_token_with_sealed(&self.sealing, id)? {
                tokens.push(token);
            }
        }
        Ok(AccountTokensResultDto { tokens })
    }

    pub fn save_operation(&self, op: &OperationDto) -> Result<(), CoreError> {
        let repo = self.lock_repo()?;
        repo.save_operation(op)
    }

    /// 校验并预订账号套餐/优惠批量查询槽位（同一时刻只允许一个查询任务运行）。
    pub fn begin_account_query(
        &self,
        ids: &[String],
        proxy_id: &str,
        promo_only: bool,
        single: bool,
    ) -> Result<(Vec<String>, CancellationToken), CoreError> {
        self.ensure_not_draining()?;
        let unique_ids = normalize_account_ids(ids)?;
        let proxy_id = proxy_id.trim();
        if proxy_id.is_empty() {
            return Err(CoreError::validation("请选择有效的查询节点"));
        }
        if !promo_only && single && unique_ids.len() != 1 {
            return Err(CoreError::validation("单账号查询只能选择一个账号"));
        }
        // 前置校验节点存在且启用
        {
            let repo = self.lock_repo()?;
            let store = repo.read_proxy_store()?;
            let node = store
                .nodes
                .iter()
                .find(|n| n.id == proxy_id)
                .ok_or_else(|| CoreError::validation("所选查询节点不存在"))?;
            if !node.enabled || node.missing {
                return Err(CoreError::proxy_unavailable(
                    "所选查询节点不可用，请重新选择",
                ));
            }
        }
        let mut guard = self
            .account_query_cancel
            .lock()
            .map_err(|_| CoreError::internal("查询锁已损坏"))?;
        if guard.is_some() {
            return Err(CoreError::new(
                error::codes::RESOURCE_BUSY,
                "已有账号查询在执行，请等待完成",
                true,
            ));
        }
        let token = CancellationToken::new();
        *guard = Some(token.clone());
        Ok((unique_ids, token))
    }

    /// 释放当前账号查询槽位。
    pub fn finish_account_query(&self) {
        if let Ok(mut guard) = self.account_query_cancel.lock() {
            *guard = None;
        }
    }

    /// 执行批量/单账号套餐或优惠资格查询（通过临时 `mihomo` 节点隧道 + `reqwest` 客户端）。
    pub async fn execute_account_query<FProgress, FStatus>(
        &self,
        ids: &[String],
        proxy_id: &str,
        promo_only: bool,
        cancel: CancellationToken,
        on_progress: FProgress,
        on_status: FStatus,
    ) -> Result<AccountCheckResultDto, CoreError>
    where
        FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
        FStatus: Fn(AccountStatusPatchEventDto) + Send + Sync,
    {
        let subject = if promo_only { "优惠" } else { "套餐" };
        let total = ids.len() as u32;
        let state = Arc::new(Mutex::new(QueryBatchState::new(ids)));
        let on_progress = Arc::new(on_progress);
        let on_status = Arc::new(on_status);

        // 先筛除已删除或缺 accessToken 的账号
        let mut candidates = Vec::new();
        for id in ids {
            let check = {
                let repo = self.lock_repo()?;
                let exists = repo.get_account(id, &self.sealing)?.is_some();
                if !exists {
                    Err("账号已删除".to_string())
                } else if repo
                    .get_access_token_with_sealed(&self.sealing, id)?
                    .is_none()
                {
                    Err("缺少 accessToken，请先巡检".to_string())
                } else {
                    Ok(())
                }
            };
            match check {
                Ok(()) => candidates.push(id.clone()),
                Err(detail) => {
                    let (done, succ, fail) = state.lock().unwrap().report(id, Some(detail), None);
                    on_progress(done, total, succ, fail);
                }
            }
        }

        if !candidates.is_empty() {
            let query_res = self
                .proxies
                .with_plan_proxy(proxy_id, Some(&cancel), |proxy_url| {
                    let candidates = candidates.clone();
                    let cancel_inner = cancel.clone();
                    let state_inner = Arc::clone(&state);
                    let on_progress_inner = Arc::clone(&on_progress);
                    let on_status_inner = Arc::clone(&on_status);
                    async move {
                        let client = Arc::new(PlanClient::new(&proxy_url)?);
                        let cursor = Arc::new(AtomicUsize::new(0));
                        let worker_count = candidates.len().min(2);
                        let mut workers = Vec::with_capacity(worker_count);
                        for _ in 0..worker_count {
                            let client = Arc::clone(&client);
                            let candidates = candidates.clone();
                            let cursor = Arc::clone(&cursor);
                            let cancel_w = cancel_inner.clone();
                            let state_w = Arc::clone(&state_inner);
                            let on_progress_w = Arc::clone(&on_progress_inner);
                            let on_status_w = Arc::clone(&on_status_inner);
                            workers.push(async move {
                                loop {
                                    if cancel_w.is_cancelled() {
                                        return Err(CoreError::internal("操作已取消"));
                                    }
                                    let idx = cursor.fetch_add(1, Ordering::SeqCst);
                                    if idx >= candidates.len() {
                                        break;
                                    }
                                    let id = &candidates[idx];
                                    let cred = {
                                        let repo = self.lock_repo()?;
                                        repo.get_access_token_with_sealed(&self.sealing, id)?
                                    };
                                    let (detail, eligibility) = match cred {
                                        None => (
                                            Some(
                                                "账号或 accessToken 已变更，请重新巡检".to_string(),
                                            ),
                                            None,
                                        ),
                                        Some((sealed, token)) => {
                                            match client
                                                .check(&token, promo_only, Some(&cancel_w))
                                                .await
                                            {
                                                Err(e) if cancel_w.is_cancelled() => return Err(e),
                                                Err(_) => (
                                                    Some(format!("{subject}查询或保存结果失败")),
                                                    None,
                                                ),
                                                Ok(outcome) => {
                                                    if cancel_w.is_cancelled() {
                                                        return Err(CoreError::internal(
                                                            "操作已取消",
                                                        ));
                                                    }
                                                    self.persist_query_outcome(
                                                        id,
                                                        &sealed,
                                                        promo_only,
                                                        outcome,
                                                        &*on_status_w,
                                                    )?
                                                }
                                            }
                                        }
                                    };
                                    let (done, succ, fail) =
                                        state_w.lock().unwrap().report(id, detail, eligibility);
                                    on_progress_w(done, total, succ, fail);

                                    if cursor.load(Ordering::SeqCst) < candidates.len() {
                                        tokio::select! {
                                            _ = tokio::time::sleep(Duration::from_millis(400)) => {}
                                            _ = cancel_w.cancelled() => {
                                                return Err(CoreError::internal("操作已取消"));
                                            }
                                        }
                                    }
                                }
                                Ok::<(), CoreError>(())
                            });
                        }
                        futures_util::future::try_join_all(workers).await?;
                        Ok(())
                    }
                })
                .await;

            if let Err(err) = query_res {
                if cancel.is_cancelled() {
                    return Err(CoreError::internal("应用正在退出，查询已中断"));
                }
                let pending = state.lock().unwrap().pending_ids();
                if pending.is_empty() {
                    return Err(err);
                }
                for id in pending {
                    let (done, succ, fail) =
                        state
                            .lock()
                            .unwrap()
                            .report(&id, Some(err.message.clone()), None);
                    on_progress(done, total, succ, fail);
                }
            }
        }

        let result = state.lock().unwrap().to_result();
        Ok(result)
    }

    fn persist_query_outcome<FStatus>(
        &self,
        account_id: &str,
        expected_sealed: &str,
        promo_only: bool,
        outcome: mail::PlanCheckOutcome,
        on_status: &FStatus,
    ) -> Result<(Option<String>, Option<String>), CoreError>
    where
        FStatus: Fn(AccountStatusPatchEventDto),
    {
        let repo = self.lock_repo()?;
        if promo_only {
            let current_sealed = repo
                .get_access_token_with_sealed(&self.sealing, account_id)?
                .map(|(s, _)| s);
            if current_sealed.as_deref() != Some(expected_sealed) {
                return Ok((Some("账号或 accessToken 已变更，请重新查询".into()), None));
            }
            let promo = outcome.promo.unwrap_or(PromoCheckOutcome {
                ok: false,
                eligibility: None,
                detail: outcome.detail.clone(),
            });
            let saved_promo = repo.set_cached_promo(account_id, &promo)?;
            on_status(AccountStatusPatchEventDto {
                id: account_id.to_string(),
                plan_type: None,
                plan_checked_at: None,
                plan_check_detail: None,
                promo_eligibility: Some(saved_promo.promo_eligibility),
                promo_checked_at: Some(saved_promo.promo_checked_at),
                promo_stale: Some(saved_promo.promo_stale),
                promo_check_detail: Some(saved_promo.promo_check_detail),
            });
            if promo.ok {
                Ok((None, promo.eligibility))
            } else {
                Ok((
                    Some(promo.detail.unwrap_or_else(|| "未能确认优惠资格".into())),
                    None,
                ))
            }
        } else {
            let saved = repo.save_plan(
                account_id,
                expected_sealed,
                outcome.plan_type.as_deref(),
                outcome.detail.as_deref(),
            )?;
            if !saved {
                return Ok((Some("账号或 accessToken 已变更，请重新查询".into()), None));
            }
            let plan_summary = repo.get_account_plan_summary(account_id)?;
            let promo_summary = match outcome.promo {
                Some(ref p) => Some(repo.set_cached_promo(account_id, p)?),
                None => None,
            };
            on_status(AccountStatusPatchEventDto {
                id: account_id.to_string(),
                plan_type: Some(plan_summary.plan_type),
                plan_checked_at: Some(plan_summary.plan_checked_at),
                plan_check_detail: Some(plan_summary.plan_check_detail),
                promo_eligibility: promo_summary.as_ref().map(|p| p.promo_eligibility.clone()),
                promo_checked_at: promo_summary.as_ref().map(|p| p.promo_checked_at.clone()),
                promo_stale: promo_summary.as_ref().map(|p| p.promo_stale),
                promo_check_detail: promo_summary.as_ref().map(|p| p.promo_check_detail.clone()),
            });
            Ok((outcome.detail, None))
        }
    }

    // -------------------------------------------------------------------------
    // P3a BrowserRun / 打开网页 / 状态与优惠巡检 / 浏览器环境
    // -------------------------------------------------------------------------

    pub fn list_browser_runs(&self) -> BrowserRunListResultDto {
        self.browser_runs.list()
    }

    pub async fn close_browser_run(&self, browser_run_id: &str) -> BrowserRunCloseResultDto {
        self.browser_runs.close_command(browser_run_id).await
    }

    pub fn list_open_pages(&self) -> BTreeMap<String, OpenPageEntryDto> {
        self.open_pages.list_open_pages()
    }

    pub async fn open_page(
        &self,
        account_id: &str,
        url: Option<&str>,
        operation_id: Option<String>,
    ) -> Result<OpenPageResultDto, CoreError> {
        self.ensure_not_draining()?;
        self.open_pages
            .open_page(account_id, url, operation_id)
            .await
    }

    pub async fn close_page(&self, account_id: &str) -> Result<bool, CoreError> {
        let closed = self.open_pages.close_page(account_id).await?;
        if closed {
            self.profile_maintenance.schedule(account_id);
        }
        Ok(closed)
    }

    pub fn get_account_status(
        &self,
        account_id: &str,
    ) -> Result<AccountStatusResultDto, CoreError> {
        let repo = self.lock_repo()?;
        read_account_status_dto(&repo, &self.sealing, account_id)
    }

    pub async fn refresh_account_status(
        &self,
        account_id: &str,
        proxy_id: Option<&str>,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<AccountStatusResultDto, CoreError> {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let ctx = InspectAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            proxies: &self.proxies,
            inbox_registry: &self.inbox_registry,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        let res =
            refresh_account_status(&ctx, account_id, proxy_id, operation_id, effective_cancel)
                .await?;
        self.next_revision();
        Ok(res)
    }

    pub async fn inspect_accounts<FProgress>(
        &self,
        ids: &[String],
        proxy_id: Option<&str>,
        auto_relogin: bool,
        _operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
        on_progress: FProgress,
    ) -> Result<AccountCheckResultDto, CoreError>
    where
        FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
    {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        self.ensure_not_draining()?;
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let unique = normalize_account_ids(ids)?;
        let clean_proxy_id = proxy_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let total = unique.len() as u32;
        let mut done = 0u32;
        let mut success_ids = Vec::new();
        let mut promo_results = BTreeMap::new();
        let mut failures = Vec::new();
        let mut pending = FuturesUnordered::new();

        for id in unique {
            if effective_cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "巡检已取消", false));
            }
            match self.queue.submit(QueueSubmitRequest {
                account_id: id.clone(),
                work_kind: WorkKind::StatusCheck,
                dedupe_params: DedupeParams {
                    proxy_id: clean_proxy_id.clone(),
                    auto_relogin,
                    capture_access_token: true,
                    ..Default::default()
                },
                source: WorkSource::Manual,
                operation_kind: Some("account-status-refresh".into()),
                message: Some("等待巡检登录状态".into()),
            }) {
                Ok(child_op) => {
                    let ops = Arc::clone(&self.operations);
                    let child_id = child_op.id;
                    pending.push(async move {
                        let settled = ops.wait_for_terminal(&child_id).await;
                        (id, settled)
                    });
                }
                Err(err) if matches!(err.code, codes::AGENT_DRAINING | codes::CANCELLED) => {
                    return Err(err);
                }
                Err(err) => {
                    done += 1;
                    failures.push(AccountCheckFailureDto {
                        id,
                        detail: err.message,
                    });
                    on_progress(done, total, success_ids.len() as u32, failures.len() as u32);
                }
            }
        }

        loop {
            let next_item = tokio::select! {
                _ = effective_cancel.cancelled() => {
                    return Err(CoreError::new(codes::CANCELLED, "巡检已取消", false));
                }
                item = pending.next() => item,
            };
            let Some((id, settled)) = next_item else {
                break;
            };
            if effective_cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "巡检已取消", false));
            }
            done += 1;
            match settled {
                Some(op) if op.state == "cancelled" && self.is_draining() => {
                    return Err(CoreError::new(codes::CANCELLED, "巡检已取消", false));
                }
                Some(op) if op.state == "succeeded" => match op.result {
                    Some(JsonValue::Object(ref map)) => {
                        let str_field = |k: &str| -> Option<String> {
                            match map.get(k) {
                                Some(JsonValue::String(s)) if !s.trim().is_empty() => {
                                    Some(s.clone())
                                }
                                _ => None,
                            }
                        };
                        let skipped = matches!(map.get("skipped"), Some(JsonValue::Bool(true)));
                        let last_check_state = str_field("lastCheckState");
                        let state = str_field("state");
                        let last_check_detail = str_field("lastCheckDetail");
                        let detail = str_field("detail");
                        let token_status = str_field("tokenStatus");
                        let promo_eligibility = str_field("promoEligibility");
                        let skip_reason = str_field("skipReason");

                        if skipped {
                            failures.push(AccountCheckFailureDto {
                                id,
                                detail: skip_reason
                                    .unwrap_or_else(|| "账号正忙，已跳过本次巡检".into()),
                            });
                        } else if token_status.as_deref() == Some("failed") {
                            failures.push(AccountCheckFailureDto {
                                id,
                                detail: "保存 accessToken 失败".into(),
                            });
                        } else if token_status.as_deref() == Some("unavailable") {
                            let d = last_check_detail.or(detail);
                            failures.push(AccountCheckFailureDto {
                                id,
                                detail: match d {
                                    Some(msg) => format!("未获取到 accessToken：{msg}"),
                                    None => "未获取到 accessToken".into(),
                                },
                            });
                        } else if last_check_state.as_deref() == Some(SESSION_OK) {
                            success_ids.push(id.clone());
                            if let Some(elig) = promo_eligibility {
                                promo_results.insert(id, elig);
                            }
                        } else {
                            let reason = last_check_detail
                                .or(detail)
                                .or_else(|| {
                                    (state.as_deref() == Some("unknown"))
                                        .then(|| "未确认账号登录状态".into())
                                })
                                .unwrap_or_else(|| "未能确认会话在线".into());
                            failures.push(AccountCheckFailureDto { id, detail: reason });
                        }
                    }
                    _ => {
                        failures.push(AccountCheckFailureDto {
                            id,
                            detail: "巡检未返回有效状态结果".into(),
                        });
                    }
                },
                Some(op) => {
                    let detail = op
                        .error
                        .map(|e| e.message)
                        .or(op.message)
                        .unwrap_or_else(|| "巡检失败".into());
                    failures.push(AccountCheckFailureDto { id, detail });
                }
                None => {
                    failures.push(AccountCheckFailureDto {
                        id,
                        detail: "巡检任务记录缺失".into(),
                    });
                }
            }
            on_progress(done, total, success_ids.len() as u32, failures.len() as u32);
        }

        self.next_revision();
        Ok(AccountCheckResultDto {
            total,
            succeeded: success_ids.len() as u32,
            success_ids,
            promo_results,
            failures,
        })
    }

    // -------------------------------------------------------------------------
    // P3b 交互式登录、自动对话、选择器自检、批量自动重登、会话集与历史
    // -------------------------------------------------------------------------

    pub async fn start_login(
        &self,
        account_id: &str,
        options: LoginOptions,
        operation_id: Option<String>,
    ) -> Result<StartedLoginTask, CoreError> {
        self.ensure_not_draining()?;
        self.login
            .start_login(account_id, options, operation_id)
            .await
    }

    pub fn get_login_task(&self, task_id: &str) -> Result<LoginTaskDto, CoreError> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err(CoreError::validation("taskId 不能为空"));
        }
        self.login
            .get_task(task_id)
            .ok_or_else(|| CoreError::not_found("登录任务不存在"))
    }

    pub async fn run_account_now(
        &self,
        account_id: &str,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<serde_json::Value, CoreError> {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let ctx = RunAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        let res = run_account_once(&ctx, account_id, operation_id, effective_cancel).await?;
        self.next_revision();
        Ok(res)
    }

    pub async fn check_account_selectors(
        &self,
        account_id: &str,
        deep: bool,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<SelectorCheckReport, CoreError> {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let ctx = RunAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        check_selectors_for_account(&ctx, account_id, deep, operation_id, effective_cancel).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn relogin_accounts<FProgress>(
        &self,
        ids: &[String],
        proxy_id: Option<&str>,
        force: bool,
        headless_override: Option<bool>,
        _operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
        on_progress: FProgress,
    ) -> Result<AccountCheckResultDto, CoreError>
    where
        FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
    {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        self.ensure_not_draining()?;
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let unique = normalize_account_ids(ids)?;
        let clean_proxy_id = proxy_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let total = unique.len() as u32;
        let mut done = 0u32;
        let mut success_ids = Vec::new();
        let mut promo_results = BTreeMap::new();
        let mut failures = Vec::new();
        let mut pending = FuturesUnordered::new();

        for id in unique {
            if effective_cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
            }
            match self.queue.submit(QueueSubmitRequest {
                account_id: id.clone(),
                work_kind: WorkKind::AccountRelogin,
                dedupe_params: DedupeParams {
                    proxy_id: clean_proxy_id.clone(),
                    force,
                    headless: headless_override,
                    ..Default::default()
                },
                source: WorkSource::Manual,
                operation_kind: Some("account-relogin-item".into()),
                message: Some("等待自动重登".into()),
            }) {
                Ok(child_op) => {
                    let ops = Arc::clone(&self.operations);
                    let child_id = child_op.id;
                    pending.push(async move {
                        let settled = ops.wait_for_terminal(&child_id).await;
                        (id, settled)
                    });
                }
                Err(err) if matches!(err.code, codes::AGENT_DRAINING | codes::CANCELLED) => {
                    return Err(err);
                }
                Err(err) => {
                    done += 1;
                    failures.push(AccountCheckFailureDto {
                        id,
                        detail: err.message,
                    });
                    on_progress(done, total, success_ids.len() as u32, failures.len() as u32);
                }
            }
        }

        loop {
            let next_item = tokio::select! {
                _ = effective_cancel.cancelled() => {
                    return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
                }
                item = pending.next() => item,
            };
            let Some((id, settled)) = next_item else {
                break;
            };
            if effective_cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
            }
            done += 1;
            match settled {
                Some(op) if op.state == "cancelled" && self.is_draining() => {
                    return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
                }
                Some(op) if op.state == "succeeded" => {
                    success_ids.push(id.clone());
                    if let Some(elig) = op
                        .result
                        .and_then(|res| serde_json::to_value(res).ok())
                        .and_then(|v| {
                            v.get("promoEligibility")
                                .and_then(|s| s.as_str())
                                .map(str::to_string)
                        })
                    {
                        promo_results.insert(id, elig);
                    }
                }
                Some(op) => {
                    let detail = op
                        .error
                        .map(|e| e.message)
                        .or(op.message)
                        .unwrap_or_else(|| "自动重登失败".into());
                    failures.push(AccountCheckFailureDto { id, detail });
                }
                None => {
                    failures.push(AccountCheckFailureDto {
                        id,
                        detail: "自动重登任务记录缺失".into(),
                    });
                }
            }
            on_progress(done, total, success_ids.len() as u32, failures.len() as u32);
        }

        self.next_revision();
        Ok(AccountCheckResultDto {
            total,
            succeeded: success_ids.len() as u32,
            success_ids,
            promo_results,
            failures,
        })
    }

    pub fn list_conversations(&self) -> Result<BTreeMap<String, ConversationSetDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_conversations()
    }

    pub fn upsert_conversation(
        &self,
        name: &str,
        input: &ConversationSetInput,
    ) -> Result<ConversationSetDto, CoreError> {
        self.ensure_not_draining()?;
        let repo = self.lock_repo()?;
        let saved = repo.upsert_conversation(name, input)?;
        self.next_revision();
        Ok(saved)
    }

    pub fn remove_conversation(&self, name: &str) -> Result<bool, CoreError> {
        self.ensure_not_draining()?;
        let repo = self.lock_repo()?;
        let removed = repo.remove_conversation(name)?;
        if !removed {
            return Err(CoreError::not_found("会话集不存在"));
        }
        self.next_revision();
        Ok(true)
    }

    pub fn query_history(
        &self,
        account_id: &str,
        limit: Option<u32>,
    ) -> Result<Vec<HistoryEntryDto>, CoreError> {
        let account_id = account_id.trim();
        if account_id.is_empty() {
            return Err(CoreError::validation("accountId 不能为空"));
        }
        let repo = self.lock_repo()?;
        repo.query_history(account_id, limit.unwrap_or(50))
    }

    pub fn list_history_accounts(&self) -> Result<Vec<HistoryAccountDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_history_accounts()
    }

    pub fn get_account_environment(
        &self,
        account_id: &str,
    ) -> Result<EnvironmentStateResultDto, CoreError> {
        let (account, group, configuration) = {
            let repo = self.lock_repo()?;
            let account = repo
                .get_account(account_id, &self.sealing)?
                .ok_or_else(|| CoreError::not_found("账号不存在"))?;
            let group = match account.group_id.as_deref() {
                Some(gid) => repo.get_group(gid)?,
                None => None,
            };
            let configuration = repo
                .get_account_environment(&account.id)?
                .unwrap_or_else(|| inherited_environment(&account.id));
            (account, group, configuration)
        };
        let preview = preview_group_region(group.as_ref());
        let next =
            build_environment_snapshot(&account, &configuration, group.as_ref(), &preview.region);
        let running = self.browser_launcher.running_environments_for(&account.id);
        let pending = running.iter().any(|cur| is_environment_pending(cur, &next));
        let probe_pending = configuration.mode == "inherit" && preview.needs_probe;
        Ok(EnvironmentStateResultDto {
            configuration,
            next,
            running,
            pending,
            probe_pending,
        })
    }

    pub fn update_account_environment(
        &self,
        input: &EnvironmentUpdateInput,
    ) -> Result<EnvironmentStateResultDto, CoreError> {
        self.ensure_not_draining()?;
        let (locale, timezone) = validate_fixed_environment(&input.locale, &input.timezone)?;
        {
            let repo = self.lock_repo()?;
            if repo
                .get_account(&input.account_id, &self.sealing)?
                .is_none()
            {
                return Err(CoreError::not_found("账号不存在"));
            }
            repo.update_account_environment(
                &input.account_id,
                &locale,
                &timezone,
                input.expected_version,
            )?;
        }
        self.next_revision();
        self.get_account_environment(&input.account_id)
    }

    pub fn reset_account_environment(
        &self,
        input: &EnvironmentResetInput,
    ) -> Result<EnvironmentStateResultDto, CoreError> {
        self.ensure_not_draining()?;
        {
            let repo = self.lock_repo()?;
            if repo
                .get_account(&input.account_id, &self.sealing)?
                .is_none()
            {
                return Err(CoreError::not_found("账号不存在"));
            }
            repo.reset_account_environment(&input.account_id, input.expected_version)?;
        }
        self.next_revision();
        self.get_account_environment(&input.account_id)
    }

    // -------------------------------------------------------------------------
    // P4 编排闭环：统一队列入队 / 调度器 / Operations / Profile / Activity / Update / 有序停机
    // -------------------------------------------------------------------------

    pub fn enqueue_account_run(&self, account_id: &str) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        self.queue.submit(QueueSubmitRequest {
            account_id: account_id.to_string(),
            work_kind: WorkKind::AccountRun,
            dedupe_params: DedupeParams::default(),
            source: WorkSource::Manual,
            operation_kind: Some("account-run".into()),
            message: Some("等待执行自动对话".into()),
        })
    }

    pub fn enqueue_refresh_status(
        &self,
        account_id: &str,
        proxy_id: Option<String>,
    ) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        self.queue.submit(QueueSubmitRequest {
            account_id: account_id.to_string(),
            work_kind: WorkKind::StatusCheck,
            dedupe_params: DedupeParams {
                proxy_id: proxy_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                capture_access_token: true,
                ..Default::default()
            },
            source: WorkSource::Manual,
            operation_kind: Some("account-status-refresh".into()),
            message: Some("等待刷新状态".into()),
        })
    }

    pub fn enqueue_selector_check(
        &self,
        account_id: &str,
        deep: bool,
    ) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        self.queue.submit(QueueSubmitRequest {
            account_id: account_id.to_string(),
            work_kind: WorkKind::SelectorCheck,
            dedupe_params: DedupeParams {
                depth: Some(if deep { "conversation" } else { "page" }.into()),
                ..Default::default()
            },
            source: WorkSource::Manual,
            operation_kind: Some("selector-check".into()),
            message: Some("等待选择器自检".into()),
        })
    }

    pub fn scheduler_state(&self) -> CoreSchedulerStateDto {
        self.scheduler.status()
    }

    pub fn scheduler_start(&self) -> SchedulerActionResultDto {
        if self.is_draining() {
            let state = self.scheduler.status();
            return SchedulerActionResultDto {
                running: false,
                enabled: state.enabled,
                accounts: state.accounts,
                last_results: state.last_results,
                message: Some("核心正在排空准备更新或退出，暂时拒绝启动调度".into()),
            };
        }
        self.scheduler.start()
    }

    pub fn scheduler_stop(&self) -> SchedulerActionResultDto {
        self.scheduler.stop()
    }

    pub fn get_operation(&self, id: &str) -> Result<OperationDto, CoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        self.operations
            .get(id)
            .ok_or_else(|| CoreError::not_found("操作记录不存在"))
    }

    pub fn list_active_operations(&self) -> Vec<OperationDto> {
        self.operations.list_active()
    }

    pub fn list_operations(
        &self,
        limit: Option<u32>,
        include_terminal: Option<bool>,
    ) -> Vec<OperationDto> {
        self.operations
            .list(limit.unwrap_or(50), include_terminal.unwrap_or(true))
    }

    pub fn queue_snapshot(&self) -> QueueSnapshotDto {
        self.queue.snapshot()
    }

    pub fn profiles_scan_sync(&self) -> Result<ProfileScanResultDto, CoreError> {
        let refs = self.collect_profile_account_refs()?;
        self.profile_manager
            .scan_all(&refs, Some(&self.paths.backups_directory))
    }

    pub fn profiles_clean_cache_sync(
        &self,
        scope: Option<&str>,
        name: Option<&str>,
    ) -> Result<ProfileCleanResultDto, CoreError> {
        self.profiles_clean_cache_kind_sync(None, scope, name)
    }

    pub fn profiles_clean_cache_kind_sync(
        &self,
        kind: Option<&str>,
        scope: Option<&str>,
        name: Option<&str>,
    ) -> Result<ProfileCleanResultDto, CoreError> {
        let kind = ProfileKind::parse_input(kind)?;
        let refs = self.collect_profile_account_refs()?;
        self.profile_manager
            .clean_caches_unified(&refs, kind, scope.unwrap_or("all"), name)
    }

    pub fn profiles_scan_start(&self) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let refs = self.collect_profile_account_refs()?;
        let pm = Arc::clone(&self.profile_manager);
        let backups = self.paths.backups_directory.clone();
        let op = self.operations.spawn_tracked(
            "profile-scan",
            OperationDeclareOptions {
                stage: Some("scanning".into()),
                message: Some("正在扫描 Profile 目录".into()),
                blocks_update: false,
                ..Default::default()
            },
            move |_handle| async move {
                let result = pm.scan_all_async(refs, Some(backups)).await?;
                let jv = serde_json::to_value(&result)
                    .ok()
                    .and_then(|v| serde_json::from_value::<JsonValue>(v).ok());
                Ok(TrackedOutcome::succeeded_with_message(
                    jv,
                    format!("已扫描 {} 个 Profile 目录", result.totals.profiles),
                ))
            },
        );
        Ok(op)
    }

    pub fn profiles_clean_cache_start(
        &self,
        kind: Option<String>,
        scope: Option<String>,
        name: Option<String>,
    ) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let kind = ProfileKind::parse_input(kind.as_deref())?;
        let refs = self.collect_profile_account_refs()?;
        let pm = Arc::clone(&self.profile_manager);
        let scope_str = scope.unwrap_or_else(|| "all".into());
        let name_clean = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        // resourceId 带上类型前缀（chatgpt 保持旧格式），前端据此定位条目。
        let resource_id = name_clean.as_ref().map(|n| match kind {
            Some(k) if k != ProfileKind::Chatgpt => format!("{}:{n}", k.as_str()),
            _ => n.clone(),
        });
        let op = self.operations.spawn_tracked(
            "profile-cache-clean",
            OperationDeclareOptions {
                resource_id,
                stage: Some("cleaning".into()),
                message: Some("正在清理 Profile 缓存".into()),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                let res = tokio::task::spawn_blocking(move || {
                    pm.clean_caches_unified(&refs, kind, &scope_str, name_clean.as_deref())
                })
                .await
                .map_err(|e| CoreError::internal(format!("清理缓存任务异常：{e}")))??;
                let jv = serde_json::to_value(&res)
                    .ok()
                    .and_then(|v| serde_json::from_value::<JsonValue>(v).ok());
                Ok(TrackedOutcome::succeeded_with_message(
                    jv,
                    format!("已清理 {} 个 Profile 缓存", res.profiles_cleaned),
                ))
            },
        );
        Ok(op)
    }

    pub fn profiles_archive_orphan_start(&self, name: &str) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(CoreError::validation("name 不能为空"));
        }
        let refs = self.collect_profile_account_refs()?;
        let pm = Arc::clone(&self.profile_manager);
        let op = self.operations.spawn_tracked(
            "profile-orphan-archive",
            OperationDeclareOptions {
                resource_id: Some(name.clone()),
                stage: Some("archiving".into()),
                message: Some(format!("正在归档孤儿 Profile：{name}")),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                let res = tokio::task::spawn_blocking(move || pm.archive_orphan(&name, &refs))
                    .await
                    .map_err(|e| CoreError::internal(format!("归档任务异常：{e}")))??;
                Ok(TrackedOutcome::succeeded_with_message(
                    Some(res),
                    "孤儿 Profile 已归档",
                ))
            },
        );
        Ok(op)
    }

    pub fn profiles_purge_orphan_start(&self, name: &str) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(CoreError::validation("name 不能为空"));
        }
        let refs = self.collect_profile_account_refs()?;
        let pm = Arc::clone(&self.profile_manager);
        let op = self.operations.spawn_tracked(
            "profile-orphan-purge",
            OperationDeclareOptions {
                resource_id: Some(name.clone()),
                stage: Some("purging".into()),
                message: Some(format!("正在删除孤儿 Profile：{name}")),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                let res = tokio::task::spawn_blocking(move || pm.purge_orphan(&name, &refs))
                    .await
                    .map_err(|e| CoreError::internal(format!("删除任务异常：{e}")))??;
                Ok(TrackedOutcome::succeeded_with_message(
                    Some(res),
                    "孤儿 Profile 已彻底删除",
                ))
            },
        );
        Ok(op)
    }

    /// 删除临时窗口 / iCloud / DO 的孤儿 Profile 目录。
    pub fn profiles_purge_owned_orphan_start(
        &self,
        kind: &str,
        name: &str,
    ) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let kind = ProfileKind::parse_input(Some(kind))?
            .ok_or_else(|| CoreError::validation("kind 不能为空"))?;
        if kind == ProfileKind::Chatgpt {
            return self.profiles_purge_orphan_start(name);
        }
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(CoreError::validation("name 不能为空"));
        }
        let pm = Arc::clone(&self.profile_manager);
        let op = self.operations.spawn_tracked(
            "profile-orphan-purge",
            OperationDeclareOptions {
                resource_id: Some(format!("{}:{name}", kind.as_str())),
                stage: Some("purging".into()),
                message: Some(format!("正在删除孤儿 Profile：{name}")),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                let res = tokio::task::spawn_blocking(move || pm.purge_owned_orphan(kind, &name))
                    .await
                    .map_err(|e| CoreError::internal(format!("删除任务异常：{e}")))??;
                Ok(TrackedOutcome::succeeded_with_message(
                    Some(res),
                    "孤儿 Profile 已彻底删除",
                ))
            },
        );
        Ok(op)
    }

    pub fn profiles_restore_archive_start(&self, name: &str) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(CoreError::validation("name 不能为空"));
        }
        let refs = self.collect_profile_account_refs()?;
        let pm = Arc::clone(&self.profile_manager);
        let op = self.operations.spawn_tracked(
            "profile-archive-restore",
            OperationDeclareOptions {
                resource_id: Some(name.clone()),
                stage: Some("restoring".into()),
                message: Some(format!("正在还原归档 Profile：{name}")),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                let res = tokio::task::spawn_blocking(move || pm.restore_archive(&name, &refs))
                    .await
                    .map_err(|e| CoreError::internal(format!("还原任务异常：{e}")))??;
                Ok(TrackedOutcome::succeeded_with_message(
                    Some(res),
                    "归档 Profile 已还原",
                ))
            },
        );
        Ok(op)
    }

    pub fn profiles_purge_archive_start(&self, name: &str) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(CoreError::validation("name 不能为空"));
        }
        let pm = Arc::clone(&self.profile_manager);
        let op = self.operations.spawn_tracked(
            "profile-archive-purge",
            OperationDeclareOptions {
                resource_id: Some(name.clone()),
                stage: Some("purging".into()),
                message: Some(format!("正在删除归档 Profile：{name}")),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                let res = tokio::task::spawn_blocking(move || pm.purge_archive(&name))
                    .await
                    .map_err(|e| CoreError::internal(format!("删除归档任务异常：{e}")))??;
                Ok(TrackedOutcome::succeeded_with_message(
                    Some(res),
                    "归档 Profile 已彻底删除",
                ))
            },
        );
        Ok(op)
    }

    pub fn get_activity(&self) -> Result<ActivityDto, CoreError> {
        let open_pages = self.open_pages.list_open_pages();
        let operations = self.operations.list_active();
        let quarantined = self.browser_runs.list().quarantined;
        let quarantined_ids: HashSet<String> =
            quarantined.iter().map(|q| q.account_id.clone()).collect();
        let scheduler = self.scheduler.status();
        let icloud_overview = self.icloud.overview();
        let temp_windows = self.temporary_windows.list().unwrap_or_default();

        let mut blockers = Vec::new();
        let mut has_icloud_blocker = false;
        for acc in icloud_overview.accounts {
            if acc.busy || acc.browser_open {
                has_icloud_blocker = true;
                blockers.push(ActivityBlockerDto {
                    kind: "icloud".into(),
                    resource_id: acc.account_id,
                    detail: serde_json::from_value(json!({
                        "name": format!("iCloud 隐私邮箱（{}）", acc.display_name),
                        "displayName": acc.display_name,
                    }))
                    .unwrap_or(JsonValue::Null),
                });
            }
        }
        if !has_icloud_blocker && self.icloud.is_delete_active() {
            blockers.push(ActivityBlockerDto {
                kind: "icloud".into(),
                resource_id: "icloud_batch_delete".into(),
                detail: serde_json::from_value(json!({
                    "name": "iCloud 隐私邮箱批量删除",
                }))
                .unwrap_or(JsonValue::Null),
            });
        }
        for win in temp_windows {
            if win.state != "closed" {
                blockers.push(ActivityBlockerDto {
                    kind: "temporary-window".into(),
                    resource_id: win.id,
                    detail: serde_json::from_value(json!({
                        "name": win.name,
                        "state": win.state,
                    }))
                    .unwrap_or(JsonValue::Null),
                });
            }
        }
        for (account_id, page) in &open_pages {
            blockers.push(ActivityBlockerDto {
                kind: "open-page".into(),
                resource_id: account_id.clone(),
                detail: serde_json::to_value(page)
                    .ok()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or(JsonValue::Null),
            });
        }
        for op in &operations {
            // 排队条目未占用资源，不能阻塞更新安装
            if op.blocks_update && op.state != "queued" {
                blockers.push(ActivityBlockerDto {
                    kind: "operation".into(),
                    resource_id: op.id.clone(),
                    detail: serde_json::to_value(op)
                        .ok()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or(JsonValue::Null),
                });
            }
        }
        if let Ok(repo) = self.lock_repo() {
            if let Ok(accounts) = repo.list_accounts(&self.sealing) {
                for acc in accounts {
                    if (self.account_locks.is_busy(&acc.id) || self.account_locks.is_held(&acc.id))
                        && !open_pages.contains_key(&acc.id)
                        && !quarantined_ids.contains(&acc.id)
                    {
                        blockers.push(ActivityBlockerDto {
                            kind: "account-busy".into(),
                            resource_id: acc.id,
                            detail: serde_json::from_value(json!({ "note": acc.note }))
                                .unwrap_or(JsonValue::Null),
                        });
                    }
                }
            }
        }
        for q in quarantined {
            blockers.push(ActivityBlockerDto {
                kind: "chrome-reclaim-failed".into(),
                resource_id: q.account_id,
                detail: serde_json::from_value(json!({ "reason": q.reason }))
                    .unwrap_or(JsonValue::Null),
            });
        }

        Ok(ActivityDto {
            draining: self.is_draining(),
            scheduler,
            open_pages,
            operations,
            blockers,
        })
    }

    /// 进程内更新准备（`commit = false` 做预检；`commit = true` 事务式进入 draining、保调度开关、排空队列并落盘 WAL/备份，任一步失败完整回滚）。
    pub async fn prepare_update(
        &self,
        commit: bool,
        reason: Option<&str>,
    ) -> Result<PrepareUpdateResultDto, CoreError> {
        let activity = self.get_activity()?;
        if !activity.blockers.is_empty() {
            return Ok(PrepareUpdateResultDto {
                ready: false,
                committed: false,
                draining: activity.draining,
                scheduler: activity.scheduler,
                open_pages: activity.open_pages,
                operations: activity.operations,
                blockers: activity.blockers,
            });
        }
        if !commit {
            return Ok(PrepareUpdateResultDto {
                ready: true,
                committed: false,
                draining: activity.draining,
                scheduler: activity.scheduler,
                open_pages: activity.open_pages,
                operations: activity.operations,
                blockers: activity.blockers,
            });
        }

        let scheduler_was_running = self.scheduler.is_running();
        self.draining.store(true, Ordering::SeqCst);
        self.emit_event(
            "agent.draining",
            json!({ "draining": true, "reason": reason.unwrap_or("update") }),
        );

        self.slots.pause_admission();
        self.queue.stop_admission();
        self.operations.stop_admission();
        self.status_monitor.stop();
        self.scheduler.drain(true);
        self.profile_maintenance.pause();
        self.temporary_windows.set_draining(true);
        self.do_browsers.set_draining(true);
        self.do_pool.set_auto_down_draining(true);
        self.icloud.set_draining(true);
        self.queue.cancel_all_queued("准备安装更新，排队任务已取消");

        let commit_result: Result<(), CoreError> = async {
            if !self.queue.wait_converged(Duration::from_secs(60)).await {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "后台队列任务未能在限定时间内安全结束",
                    true,
                ));
            }
            if !self
                .operations
                .wait_active_tasks(Duration::from_secs(10))
                .await
            {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "后台操作任务未能在限定时间内安全结束",
                    true,
                ));
            }
            if !self
                .profile_maintenance
                .wait_converged(Duration::from_secs(10))
                .await
            {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "Profile 维护任务未能在限定时间内安全结束",
                    true,
                ));
            }
            // 停准入并等待收敛后再次核验阻断项，消除预检与提交之间的竞态窗口
            let recheck = self.get_activity()?;
            if !recheck.blockers.is_empty() {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "更新排空期间检测到仍有活动阻断项，已回滚",
                    true,
                ));
            }
            // 更新前必须严格完成数据库备份与无阻塞 WAL checkpoint
            let backup_dir = &self.paths.backups_directory;
            std::fs::create_dir_all(backup_dir)
                .map_err(|e| CoreError::internal(format!("创建更新前备份目录失败：{e}")))?;
            let backup_file = backup_dir.join(format!(
                "pre-update-{}.db",
                now_iso().replace([':', '.'], "-")
            ));
            let repo = self.lock_repo()?;
            repo.backup_to(&backup_file)?;
            prune_old_pre_update_backups(backup_dir, 3);
            let cp = repo.checkpoint_truncate()?;
            if cp.busy > 0 {
                return Err(CoreError::new(
                    codes::DATABASE_BUSY,
                    "WAL 检查点仍有未释放读事务，已取消更新排空",
                    true,
                ));
            }
            Ok(())
        }
        .await;

        if let Err(err) = commit_result {
            // 事务式回滚：恢复准入、维护服务、临时窗口/iCloud、状态巡检与调度器，避免留在半停机态
            self.draining.store(false, Ordering::SeqCst);
            self.icloud.set_draining(false);
            self.temporary_windows.set_draining(false);
            self.do_browsers.set_draining(false);
            self.do_pool.set_auto_down_draining(false);
            self.profile_maintenance.resume();
            self.operations.resume_admission();
            self.queue.resume_admission();
            self.slots.resume_admission();
            self.status_monitor.restart();
            if scheduler_was_running {
                let _ = self.scheduler.start();
            }
            self.emit_event("agent.draining", json!({ "draining": false }));
            return Err(err);
        }

        self.emit_event("agent.readyForUpdate", json!({}));
        let next = self.get_activity()?;
        Ok(PrepareUpdateResultDto {
            ready: true,
            committed: true,
            draining: next.draining,
            scheduler: next.scheduler,
            open_pages: next.open_pages,
            operations: next.operations,
            blockers: next.blockers,
        })
    }

    /// 完整有序停机排空序列：
    /// 停准入 → 停定时器与调度（可选保留启用标志）→ 取消排队与通知活动任务 → 关闭所有交互窗口与 BrowserRun →
    /// 等任务与维护收敛 → flush & seal Operations → 停止 IMAP 与 `mihomo` → WAL `checkpoint_truncate`。
    pub async fn drain_and_shutdown(
        &self,
        preserve_scheduler: bool,
        reason: &str,
    ) -> Result<(), CoreError> {
        self.draining.store(true, Ordering::SeqCst);
        self.emit_event(
            "agent.draining",
            json!({ "draining": true, "reason": reason }),
        );
        self.browser_launcher.begin_shutdown();
        self.shutdown_cancel.cancel();

        // 1. 停止所有定时器与队列准入
        self.slots.pause_admission();
        self.queue.stop_admission();
        self.operations.stop_admission();
        self.queue.stop_listeners();
        self.status_monitor.stop();
        self.scheduler.drain(preserve_scheduler);
        self.do_pool.stop_auto_down();
        self.profile_maintenance.stop();
        self.browser_runs.cancel_all_rechecks();

        // 2. 取消全部排队项并向在途任务发出取消信号
        self.queue.cancel_all_queued("应用退出，任务已取消");
        self.queue.signal_all_active();
        self.login.cancel_all();
        if let Ok(mut guard) = self.account_query_cancel.lock() {
            if let Some(cancel) = guard.take() {
                cancel.cancel();
            }
        }

        // 3. 经 CDP 优雅关闭所有交互式与自动化浏览器实例
        self.browser_launcher.drain_identity_probes().await;
        self.icloud.shutdown().await;
        self.open_pages.close_all().await;
        self.temporary_windows.shutdown().await;
        self.do_browsers.shutdown().await;
        self.browser_runs.close_all(reason).await;

        // 4. 等待后台队列、tracked operations 与 Profile 维护收敛
        let queue_ok = self.queue.wait_converged(Duration::from_secs(5)).await;
        let ops_ok = self
            .operations
            .wait_active_tasks(Duration::from_secs(5))
            .await;
        let maint_ok = self
            .profile_maintenance
            .wait_converged(Duration::from_secs(5))
            .await;
        let converged = queue_ok && ops_ok && maint_ok;

        if converged {
            self.operations.flush("应用关闭，任务已中断");
            self.operations.seal();
        }

        // 5. 停止 IMAP 协调器、强收残留受管浏览器与所有 mihomo 边车
        self.inbox_registry.dispose_all_sync();
        self.browser_runs.terminate_all_sync();
        self.proxies.stop_all();

        // 6. 仅在后台写者归零收敛后执行 WAL checkpoint(TRUNCATE)；未收敛时必须向调用方报错
        if !converged {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                format!(
                    "停机排空未在限定时间内收敛（queue={queue_ok}, ops={ops_ok}, maint={maint_ok}）"
                ),
                true,
            ));
        }
        let repo = self.lock_repo()?;
        let cp = repo.checkpoint_truncate()?;
        if preserve_scheduler && cp.busy > 0 {
            return Err(CoreError::new(
                codes::DATABASE_BUSY,
                "停机检查点仍有未释放读事务，已中止更新停机",
                true,
            ));
        }
        Ok(())
    }

    /// 异步优雅退出（普通退出不保留调度器启用状态；更新安装退出请调用 `drain_and_shutdown(true, "update")`）。
    pub async fn shutdown_async(&self) -> Result<(), CoreError> {
        self.drain_and_shutdown(false, "app-shutdown").await
    }

    /// 同步兜底收尾：强收所有受管子进程与边车并 checkpoint WAL。
    pub fn shutdown(&self) -> Result<(), CoreError> {
        self.draining.store(true, Ordering::SeqCst);
        self.browser_launcher.begin_shutdown();
        self.shutdown_cancel.cancel();
        self.slots.pause_admission();
        self.queue.stop_admission();
        self.operations.stop_admission();
        self.queue.stop_listeners();
        self.status_monitor.stop();
        self.scheduler.drain(false);
        self.profile_maintenance.stop();
        self.browser_runs.cancel_all_rechecks();
        self.icloud.cancel_all_sync();
        self.do_pool.stop_auto_down();
        self.do_pool.cancel_all();
        self.login.cancel_all();
        if let Ok(mut guard) = self.account_query_cancel.lock() {
            if let Some(cancel) = guard.take() {
                cancel.cancel();
            }
        }
        self.inbox_registry.dispose_all_sync();
        self.browser_runs.terminate_all_sync();
        self.proxies.stop_all();
        let repo = self.lock_repo()?;
        let _ = repo.checkpoint_truncate()?;
        Ok(())
    }
}

/// 三类 Profile 的归属与占用来源。只持有各功能的弱引用以外的 Arc，均为组合根内已存在的对象。
fn profile_owner_sources(
    repo: Arc<Mutex<KeeperRepository>>,
    temporary_windows: Arc<TemporaryWindowManager>,
    icloud: Arc<IcloudMultiManager>,
    do_browsers: Arc<do_pool::DoAccountBrowserManager>,
) -> OwnerSources {
    fn last_segment(rel: &str) -> String {
        rel.rsplit(['/', '\\']).next().unwrap_or(rel).to_string()
    }
    let owners = Arc::new(move || -> Result<ProfileOwners, CoreError> {
        let repo = repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏，请重启应用"))?;
        Ok(ProfileOwners {
            temporary_windows: repo
                .list_temporary_windows()?
                .into_iter()
                .map(|w| ProfileOwner {
                    dir_name: w.id.clone(),
                    label: w.name,
                    id: w.id,
                })
                .collect(),
            icloud: repo
                .list_icloud_accounts()?
                .into_iter()
                .map(|a| ProfileOwner {
                    dir_name: last_segment(&a.profile_rel),
                    label: a.display_name,
                    id: a.id,
                })
                .collect(),
            do_accounts: repo
                .do_accounts_raw()?
                .into_iter()
                .map(|a| ProfileOwner {
                    dir_name: last_segment(&a.profile_rel),
                    label: a.name,
                    id: a.id,
                })
                .collect(),
        })
    });
    let busy = Arc::new(
        move |kind: ProfileKind, owner_id: Option<&str>| match kind {
            ProfileKind::TemporaryWindow => temporary_windows.profile_busy(owner_id),
            ProfileKind::Icloud => owner_id.is_some_and(|id| icloud.profile_busy(id)),
            ProfileKind::Do => owner_id.is_some_and(|id| do_browsers.is_active(id)),
            ProfileKind::Chatgpt => false,
        },
    );
    OwnerSources { owners, busy }
}

fn prune_old_pre_update_backups(backup_dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(backup_dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("pre-update-") && name.ends_with(".db"))
        })
        .collect();
    files.sort();
    if files.len() > keep {
        for stale in &files[..files.len() - keep] {
            let _ = std::fs::remove_file(stale);
        }
    }
}

fn normalize_account_ids(ids: &[String]) -> Result<Vec<String>, CoreError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        return Err(CoreError::validation("请至少选择一个账号"));
    }
    Ok(out)
}

struct QueryBatchState {
    ordered_ids: Vec<String>,
    settled: HashSet<String>,
    success_ids: Vec<String>,
    promo_results: BTreeMap<String, String>,
    failures: Vec<AccountCheckFailureDto>,
}

impl QueryBatchState {
    fn new(ids: &[String]) -> Self {
        Self {
            ordered_ids: ids.to_vec(),
            settled: HashSet::new(),
            success_ids: Vec::new(),
            promo_results: BTreeMap::new(),
            failures: Vec::new(),
        }
    }

    fn report(
        &mut self,
        id: &str,
        detail: Option<String>,
        eligibility: Option<String>,
    ) -> (u32, u32, u32) {
        if !self.settled.insert(id.to_string()) {
            return (
                self.settled.len() as u32,
                self.success_ids.len() as u32,
                self.failures.len() as u32,
            );
        }
        match detail {
            Some(d) => self.failures.push(AccountCheckFailureDto {
                id: id.to_string(),
                detail: d,
            }),
            None => {
                self.success_ids.push(id.to_string());
                if let Some(elig) = eligibility {
                    self.promo_results.insert(id.to_string(), elig);
                }
            }
        }
        (
            self.settled.len() as u32,
            self.success_ids.len() as u32,
            self.failures.len() as u32,
        )
    }

    fn pending_ids(&self) -> Vec<String> {
        self.ordered_ids
            .iter()
            .filter(|id| !self.settled.contains(*id))
            .cloned()
            .collect()
    }

    fn to_result(&self) -> AccountCheckResultDto {
        AccountCheckResultDto {
            total: self.ordered_ids.len() as u32,
            succeeded: self.success_ids.len() as u32,
            success_ids: self.success_ids.clone(),
            promo_results: self.promo_results.clone(),
            failures: self.failures.clone(),
        }
    }
}
