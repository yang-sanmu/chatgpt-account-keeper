//! iCloud 隐私邮箱多账号持久化状态机：`IcloudAccountWorker`（单账号独立状态机）与 `IcloudMultiManager`（多账号总控）。
//!
//! 硬验收线：
//! - 单账号完全隔离：`account_id` / `profile_rel` / `SHA-256(cn/global:dsid)` 强校验、独立配置与独立排期；
//! - 后台自动调度轮次共享并发信号量（默认 permits = 2），手动 `open` 登录不受限制；
//! - 提交前先落盘 `pendingCreate` / `pendingDelete` durable intent 至 SQLite `icloud_accounts`；
//! - 丢回包/连接中断绝不重发创建或删除，仅走列表同步核对并收敛；
//! - `-41015` / `429` 自动进入冷却，手动 `runNow` 0 成功时完整保留原冷却与排期；
//! - 跨账号批量删除支持 `planDelete` 归属预览、未命中缓存并行同步已绑定空闲账号再匹配、多账号有界并行删除（默认 6 并发）、单账号自动前置核对与单条容错重试跳过、中途取消保留 `remainingEmails`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::browser::icloud::browser::{
    resolve_icloud_profile_dir, validate_icloud_profile_rel, validate_icloud_resource_id,
    CdpIcloudBrowser, IcloudBrowserDriver, IcloudBrowserHooks, IcloudEndpointConfig,
    IcloudListSnapshot, ICLOUD_PROFILE_ROOT, ICLOUD_RESOURCE_PREFIX,
};
use crate::browser::icloud::model::{
    count_cloud_emails, is_email_cap_reached, iso_to_ms, merge_icloud_emails_with_created,
    ms_to_iso, next_allowed_create_with_mode, now_ms, validate_delete_emails,
    validate_icloud_config, validate_icloud_display_name, validate_icloud_global_config,
    validate_icloud_proxy_id, validate_icloud_site, IcloudEffectiveConfig, IcloudError,
    IcloudGlobalConfig, IcloudStoredConfig, IcloudStoredData, PendingCreateIntent,
    PendingDeleteIntent, HOUR_MS, MAX_ICLOUD_EMAIL_CAP,
};
use crate::browser::launcher::BrowserLauncher;
use crate::browser::runs::BrowserRunRegistry;
use crate::dto::{
    IcloudAccountStateDto, IcloudGlobalConfigDto, IcloudHistoryEntryDto, IcloudLocalUpdateInput,
    IcloudOverviewDto, IcloudPlanDeleteGroupDto, IcloudPlanDeletePreviewDto,
};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::storage::repository::{IcloudAccountRow, IcloudGlobalConfigRow, KeeperRepository};

/// 自动申请单轮内允许连续出现“提交后经同步仍未在云端出现”的最大次数（超过后温和结束本轮，不中断调度）。
const MAX_CONSECUTIVE_UNCONFIRMED_CREATES: usize = 2;

/// 后台自动调度轮次默认最大并发浏览器数（手动 `open` 登录不受此限制）。
pub const DEFAULT_BACKGROUND_CONCURRENCY: usize = 2;

/// 跨账号批量删除默认最大并发账号数（同时用于未命中缓存自动同步与跨账号并行删除）。
pub const DEFAULT_DELETE_CONCURRENCY: usize = 6;

/// 单条邮箱删除遇可恢复错误时，自动同步核对后的重试次数。
const DELETE_ITEM_MAX_RETRIES: usize = 1;

/// 同一账号连续删除失败达到该阈值后触发该账号熔断（不影响其他并行账号）。
const DELETE_MAX_CONSECUTIVE_FAILURES: usize = 5;

/// 同一账号在“零进展”下最多自动等待冷却的次数（有进展时每次重置为 0，防止 24h 日限额死循环）。
const DELETE_MAX_ZERO_PROGRESS_COOLDOWNS: usize = 1;

/// 单次冷却自动等待上限（2 小时）与长冷却防提前唤醒缓冲（5 秒）。
const DELETE_MAX_SINGLE_COOLDOWN_MS: i64 = 2 * HOUR_MS;
const DELETE_LONG_COOLDOWN_BUFFER_MS: i64 = 5_000;

/// 单账号连续确认删除达到该数量时执行一次周期性列表核对，避免每删 1 个就整页重刷。
const DELETE_SYNC_CHECKPOINT_INTERVAL: usize = 50;

/// 连续仅处理本地已消失/跳过项时，每多少条落盘一次 SQLite，避免大批量写放大。
const DELETE_LOCAL_FLUSH_BATCH: usize = 50;

/// 批量删除期间单账号 `icloud.changed` 广播最小间隔（终态和启停不受限）。
const DELETE_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// 超过该规模的大批量删除在运行中节流进度事件推送，避免高频写库与 IPC 风暴。
const LARGE_BATCH_THRESHOLD: usize = 100;
const LARGE_BATCH_PROGRESS_THROTTLE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone)]
pub struct IcloudDeleteProgress {
    pub state: Option<String>,
    pub stage: String,
    pub progress: f64,
    pub message: String,
    pub result: Value,
    pub blocks_update: Option<bool>,
}

pub type BrowserFactoryFn =
    Arc<dyn Fn(IcloudBrowserHooks) -> Arc<dyn IcloudBrowserDriver> + Send + Sync>;
pub type AccountBrowserFactoryFn =
    Arc<dyn Fn(&str, &str, IcloudBrowserHooks) -> Arc<dyn IcloudBrowserDriver> + Send + Sync>;
pub type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type DeleteProgressFn = Arc<dyn Fn(IcloudDeleteProgress) + Send + Sync>;
type ChangedCallbackFn = Arc<dyn Fn() + Send + Sync>;

pub struct IcloudAccountWorkerOptions {
    pub account_id: String,
    pub display_name: String,
    pub sort_order: i64,
    pub profile_rel: String,
    pub created_at: i64,
    pub initial_data: Option<IcloudStoredData>,
    pub repo: Arc<Mutex<KeeperRepository>>,
    pub browser_runs: Arc<BrowserRunRegistry>,
    pub launcher: Arc<BrowserLauncher>,
    pub events_tx: broadcast::Sender<CoreEvent>,
    pub data_dir: PathBuf,
    pub endpoints: IcloudEndpointConfig,
    pub global_config: Option<Arc<Mutex<IcloudGlobalConfig>>>,
    pub background_semaphore: Option<Arc<Semaphore>>,
    pub on_changed: Option<ChangedCallbackFn>,
    pub clock: Option<ClockFn>,
    pub browser_factory: Option<BrowserFactoryFn>,
}

#[derive(Debug, Clone)]
enum WorkerDeleteEvent {
    Syncing {
        account_id: String,
        display_name: String,
        total: usize,
    },
    Started {
        account_id: String,
        display_name: String,
        total: usize,
    },
    ItemStarted {
        account_id: String,
        display_name: String,
        email: String,
        local_total: usize,
        local_processed: usize,
        local_count: usize,
        local_skipped: usize,
        local_failed: usize,
    },
    ItemResolved {
        account_id: String,
        display_name: String,
        email: String,
        deleted: bool,
        local_only: bool,
        local_total: usize,
        local_processed: usize,
        local_count: usize,
        local_skipped: usize,
        local_failed: usize,
    },
    ItemFailed {
        account_id: String,
        display_name: String,
        email: String,
        reason: String,
        local_total: usize,
        local_processed: usize,
        local_count: usize,
        local_skipped: usize,
        local_failed: usize,
    },
    CooldownWaiting {
        account_id: String,
        display_name: String,
        retry_at: Option<String>,
        reason: String,
        local_total: usize,
        local_processed: usize,
        local_count: usize,
        local_skipped: usize,
        local_failed: usize,
    },
}

type WorkerDeleteEventFn = Arc<dyn Fn(WorkerDeleteEvent) + Send + Sync>;

struct WorkerDeleteBatchContext {
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    slot_semaphore: Option<Arc<Semaphore>>,
    initial_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    on_event: Option<WorkerDeleteEventFn>,
    on_standalone_progress: Option<DeleteProgressFn>,
}

struct WorkerDeleteBatchOutcome {
    count: usize,
    skipped: usize,
    failed: usize,
    processed: usize,
    cancelled: bool,
    failed_emails: Vec<String>,
    remaining_emails: Vec<String>,
    account_error: Option<String>,
}

struct ActiveDeleteSession {
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    cancel_requested: bool,
    total: usize,
    processed: usize,
    count: usize,
    skipped: usize,
    failed: usize,
    current_email: Option<String>,
    all_emails: Vec<String>,
    resolved_emails: HashSet<String>,
    on_progress: Option<DeleteProgressFn>,
}

impl ActiveDeleteSession {
    fn build_remaining_emails(&self) -> Vec<String> {
        self.all_emails
            .iter()
            .filter(|e| !self.resolved_emails.contains(e.as_str()))
            .cloned()
            .collect()
    }
}

struct LocalEmailRollback {
    id: String,
    usage: String,
    local_note: String,
}

struct WorkerState {
    display_name: String,
    sort_order: i64,
    data: IcloudStoredData,
    active_delete: Option<ActiveDeleteSession>,
}

/// 单个 iCloud 账号的独立持久化状态机与定时调度器。
pub struct IcloudAccountWorker {
    account_id: String,
    profile_rel: String,
    created_at: i64,
    repo: Arc<Mutex<KeeperRepository>>,
    browser_runs: Arc<BrowserRunRegistry>,
    events_tx: broadcast::Sender<CoreEvent>,
    on_changed: Option<ChangedCallbackFn>,
    global_config: Arc<Mutex<IcloudGlobalConfig>>,
    background_semaphore: Arc<Semaphore>,
    clock: ClockFn,
    browser_factory: BrowserFactoryFn,
    state: Arc<Mutex<WorkerState>>,
    busy: Arc<AtomicBool>,
    sync_in_progress: Arc<AtomicBool>,
    delete_in_progress: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    manual_open: Arc<AtomicBool>,
    cancel: CancellationToken,
    manual: tokio::sync::Mutex<Option<Arc<dyn IcloudBrowserDriver>>>,
    worker: tokio::sync::Mutex<Option<Arc<dyn IcloudBrowserDriver>>>,
    schedule_notify: Arc<Notify>,
    scheduler_running: Arc<AtomicBool>,
}

impl IcloudAccountWorker {
    pub fn new(options: IcloudAccountWorkerOptions) -> Arc<Self> {
        let account_id = validate_icloud_resource_id(&options.account_id)
            .unwrap_or_else(|_| options.account_id.clone());
        let profile_rel = validate_icloud_profile_rel(&options.profile_rel)
            .unwrap_or_else(|_| options.profile_rel.clone());
        let display_name = validate_icloud_display_name(&options.display_name)
            .unwrap_or_else(|_| "iCloud 账号".into());
        let sort_order = options.sort_order;
        let created_at = options.created_at;

        let clock: ClockFn = options.clock.unwrap_or_else(|| Arc::new(now_ms));
        let global_config = options
            .global_config
            .unwrap_or_else(|| Arc::new(Mutex::new(IcloudGlobalConfig::default())));
        let background_semaphore = options
            .background_semaphore
            .unwrap_or_else(|| Arc::new(Semaphore::new(DEFAULT_BACKGROUND_CONCURRENCY)));
        let launcher_for_factory = Arc::clone(&options.launcher);
        let data_dir_for_factory = options.data_dir.clone();
        let endpoints_for_factory = options.endpoints.clone();
        let account_id_for_factory = account_id.clone();
        let profile_rel_for_factory = profile_rel.clone();
        let browser_factory: BrowserFactoryFn = options.browser_factory.unwrap_or_else(|| {
            Arc::new(move |hooks| {
                Arc::new(CdpIcloudBrowser::new_for_account(
                    Arc::clone(&launcher_for_factory),
                    data_dir_for_factory.clone(),
                    account_id_for_factory.clone(),
                    profile_rel_for_factory.clone(),
                    endpoints_for_factory.clone(),
                    hooks,
                ))
            })
        });

        let mut data = options
            .initial_data
            .unwrap_or_else(|| load_account_stored_data(&options.repo, &account_id));
        let stored_cfg = data.parsed_config();
        data.set_config(&stored_cfg);
        let cfg = stored_cfg.resolve(&global_config.lock().unwrap());
        let now = (clock)();
        let was_waiting_login = is_needs_login(&data);
        clear_expired_cooldown(&mut data, now);
        data.prune_recent_submitted(now);
        data.prune_recent_deleted(now);

        if let Some(ref pd) = data.pending_delete {
            data.status = "uncertain".into();
            if cfg.enabled && !was_waiting_login {
                if data.next_run_at.unwrap_or(0) <= now {
                    data.next_run_at = Some(compute_next_reconcile_at(&data, &cfg, now));
                }
                data.last_message = format!(
                    "上次删除结果待核对：{}，将自动同步核对，自动申请不会停止",
                    pd.email
                );
            } else {
                data.next_run_at = None;
                data.last_message = format!("上次删除结果待核对：{}，请先同步列表", pd.email);
            }
        } else if let Some(ref pc) = data.pending_create {
            data.status = "uncertain".into();
            if cfg.enabled && !was_waiting_login {
                if data.next_run_at.unwrap_or(0) <= now {
                    data.next_run_at = Some(compute_next_reconcile_at(&data, &cfg, now));
                }
                data.last_message = format!(
                    "上次创建结果待核对：{}，将自动同步核对，期间不会重复创建",
                    pc.email
                );
            } else {
                data.next_run_at = None;
                data.last_message = format!("上次创建结果待核对：{}，请先同步列表", pc.email);
            }
        } else if matches!(
            data.status.as_str(),
            "running" | "deleting" | "paused" | "idle" | "cooldown" | "cap_reached"
        ) && !was_waiting_login
        {
            data.status = resolve_resting_status(&data, &cfg, now);
        }

        if !can_auto_schedule(&data, &cfg) && !can_auto_reconcile(&data, &cfg) {
            data.next_run_at = None;
        } else if can_auto_schedule(&data, &cfg) && data.next_run_at.unwrap_or(0) <= now {
            data.next_run_at = Some(
                (now + i64::from(cfg.interval_minutes) * 60_000)
                    .max(data.cooldown_until.unwrap_or(0)),
            );
        }

        let _ = ensure_account_row_persisted(
            &options.repo,
            &account_id,
            &display_name,
            sort_order,
            &profile_rel,
            created_at,
            now,
            &data,
        );

        Arc::new(Self {
            account_id,
            profile_rel,
            created_at,
            repo: options.repo,
            browser_runs: options.browser_runs,
            events_tx: options.events_tx,
            on_changed: options.on_changed,
            global_config,
            background_semaphore,
            clock,
            browser_factory,
            state: Arc::new(Mutex::new(WorkerState {
                display_name,
                sort_order,
                data,
                active_delete: None,
            })),
            busy: Arc::new(AtomicBool::new(false)),
            sync_in_progress: Arc::new(AtomicBool::new(false)),
            delete_in_progress: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            manual_open: Arc::new(AtomicBool::new(false)),
            cancel: CancellationToken::new(),
            manual: tokio::sync::Mutex::new(None),
            worker: tokio::sync::Mutex::new(None),
            schedule_notify: Arc::new(Notify::new()),
            scheduler_running: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn profile_rel(&self) -> &str {
        &self.profile_rel
    }

    pub fn created_at(&self) -> i64 {
        self.created_at
    }

    pub fn display_name(&self) -> String {
        self.state.lock().unwrap().display_name.clone()
    }

    pub fn sort_order(&self) -> i64 {
        self.state.lock().unwrap().sort_order
    }

    fn rename_and_persist(&self, display_name: String) -> Result<bool, CoreError> {
        let now = self.now();
        let mut guard = self.state.lock().unwrap();
        let updated = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏，无法重命名 iCloud 账号"))?;
            repo.update_icloud_account_meta(&self.account_id, &display_name, None, now)?
        };
        if updated {
            guard.display_name = display_name;
        }
        Ok(updated)
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn is_browser_open(&self) -> bool {
        self.manual_open.load(Ordering::SeqCst)
            || self
                .browser_runs
                .list()
                .active
                .iter()
                .any(|r| r.account_id == self.account_id)
    }

    pub fn is_bound(&self) -> bool {
        self.state.lock().unwrap().data.account_key.is_some()
    }

    pub fn is_needs_login_state(&self) -> bool {
        let guard = self.state.lock().unwrap();
        is_needs_login(&guard.data)
    }

    /// 启动当前账号独立的后台自动排期与待核对重试协程（在 Tokio runtime 中调用）。
    pub fn start_scheduler(self: &Arc<Self>) {
        if let Ok(handle) = Handle::try_current() {
            self.start_scheduler_on(&handle);
        }
    }

    fn start_scheduler_on(self: &Arc<Self>, handle: &Handle) {
        if self.cancel.is_cancelled() {
            return;
        }
        if self
            .scheduler_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let mgr = Arc::clone(self);
        handle.spawn(async move {
            struct SchedulerRunningGuard(Arc<AtomicBool>);
            impl Drop for SchedulerRunningGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _running_guard = SchedulerRunningGuard(Arc::clone(&mgr.scheduler_running));

            loop {
                let notified = mgr.schedule_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                if mgr.cancel.is_cancelled() {
                    break;
                }
                if mgr.stopping.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = &mut notified => continue,
                        _ = mgr.cancel.cancelled() => break,
                    }
                }
                let global = mgr.current_global_config();
                let next_wait = {
                    let st = match mgr.state.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    let cfg = st.data.effective_config(&global);
                    if can_auto_schedule(&st.data, &cfg) || can_auto_reconcile(&st.data, &cfg) {
                        let target = st
                            .data
                            .next_run_at
                            .unwrap_or_else(|| (mgr.clock)() + 60_000);
                        let delta = (target - (mgr.clock)()).max(1_000) as u64;
                        Some(Duration::from_millis(delta.min(2_147_483_647)))
                    } else {
                        None
                    }
                };

                match next_wait {
                    Some(delay) => {
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {
                                if !mgr.stopping.load(Ordering::SeqCst) && !mgr.cancel.is_cancelled() {
                                    mgr.tick().await;
                                }
                            }
                            _ = &mut notified => {}
                            _ = mgr.cancel.cancelled() => break,
                        }
                    }
                    None => {
                        tokio::select! {
                            _ = &mut notified => {}
                            _ = mgr.cancel.cancelled() => break,
                        }
                    }
                }
            }
        });
    }

    /// 更新排空期暂停/恢复 iCloud 写入与后台自动排期（不改写配置中的 `enabled`，且不粗暴中止在途浏览器任务）。
    pub fn set_draining(self: &Arc<Self>, draining: bool) {
        self.set_draining_with_restart(draining, Handle::try_current().ok().as_ref());
    }

    fn set_draining_with_restart(self: &Arc<Self>, draining: bool, restart_on: Option<&Handle>) {
        self.stopping.store(draining, Ordering::SeqCst);
        if draining {
            if let Ok(guard) = self.state.lock() {
                if let Some(ref del) = guard.active_delete {
                    del.cancel_notify.notify_waiters();
                }
            }
        } else if let Some(handle) = restart_on {
            self.start_scheduler_on(handle);
        }
        self.schedule_notify.notify_waiters();
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    fn current_global_config(&self) -> IcloudGlobalConfig {
        self.global_config.lock().unwrap().clone()
    }

    pub fn is_active(&self) -> bool {
        self.is_busy() || self.is_browser_open()
    }

    pub fn state(&self) -> IcloudAccountStateDto {
        let now = self.now();
        let browser_open = self.is_browser_open();
        let global = self.current_global_config();
        let guard = self.state.lock().unwrap();
        let d = &guard.data;
        let cfg = d.effective_config(&global);
        let cooldown_until = d.cooldown_until.filter(|&c| c > now);
        let next_run_at = if can_auto_schedule(d, &cfg) || can_auto_reconcile(d, &cfg) {
            ms_to_iso(d.next_run_at)
        } else {
            None
        };
        let sort_order = guard
            .sort_order
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        IcloudAccountStateDto {
            account_id: self.account_id.clone(),
            display_name: guard.display_name.clone(),
            sort_order,
            profile_rel: self.profile_rel.clone(),
            config: cfg.to_dto(),
            status: d.status.clone(),
            busy: self.busy.load(Ordering::SeqCst),
            browser_open,
            bound: d.account_key.is_some(),
            next_run_at,
            cooldown_until: ms_to_iso(cooldown_until),
            last_sync_at: ms_to_iso(d.last_sync_at),
            last_message: d.last_message.clone(),
            pending_email: d.pending_create.as_ref().map(|p| p.email.clone()),
            emails: d.emails.clone(),
            history: d.history.clone(),
        }
    }

    /// 供测试检查持久化原始数据（包含 `pendingCreate` / `pendingDelete` / `attempts`）。
    pub fn snapshot_stored_data(&self) -> IcloudStoredData {
        self.state.lock().unwrap().data.clone()
    }

    fn emit_changed(&self) {
        if let Some(ref cb) = self.on_changed {
            cb();
            return;
        }
        let overview = IcloudOverviewDto {
            accounts: vec![self.state()],
            global_config: self.current_global_config().to_dto(),
        };
        if let Ok(payload) = serde_json::to_value(&overview) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("icloud.changed", payload));
        }
    }

    fn persist_and_emit(&self) {
        {
            let guard = self.state.lock().unwrap();
            let _ = save_account_stored_data(&self.repo, &self.account_id, &guard.data, self.now());
        }
        self.emit_changed();
        self.schedule_notify.notify_one();
    }

    #[cfg(test)]
    fn try_persist_and_emit(&self) -> Result<(), IcloudError> {
        {
            let guard = self.state.lock().unwrap();
            save_account_stored_data(&self.repo, &self.account_id, &guard.data, self.now())?;
        }
        self.emit_changed();
        self.schedule_notify.notify_one();
        Ok(())
    }

    fn save_only(&self) {
        let guard = self.state.lock().unwrap();
        let _ = save_account_stored_data(&self.repo, &self.account_id, &guard.data, self.now());
    }

    /// 静默获取账号级互斥锁（不推送中间态 `busy: true` 事件），用于同步短写操作避免与异步浏览器操作或移除竞态。
    fn try_acquire_busy_silent(&self) -> Result<ExclusiveGuard, CoreError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "核心正在排空准备更新或退出，暂时拒绝写入",
                false,
            ));
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(busy_error());
        }
        Ok(ExclusiveGuard {
            busy: Arc::clone(&self.busy),
        })
    }

    fn try_lock_for_removal(&self) -> Result<ExclusiveGuard, CoreError> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该 iCloud 账号正在运行操作，请等待结束或停止后再移除",
                true,
            ));
        }
        let guard = ExclusiveGuard {
            busy: Arc::clone(&self.busy),
        };
        if self.is_browser_open() || self.browser_runs.is_quarantined(&self.account_id).is_some() {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该 iCloud 账号的浏览器仍在运行或待回收，请先关闭浏览器后再移除",
                true,
            ));
        }
        Ok(guard)
    }

    fn stop_permanently(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        if let Ok(guard) = self.state.lock() {
            if let Some(ref del) = guard.active_delete {
                del.cancel_notify.notify_waiters();
            }
        }
        self.schedule_notify.notify_waiters();
    }

    pub fn save_config(&self, raw_input: &Value) -> Result<IcloudAccountStateDto, CoreError> {
        let _busy_guard = self.try_acquire_busy_silent()?;
        let now = self.now();
        let global = self.current_global_config();
        {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            let prev_stored = guard.data.parsed_config();
            let next_stored = validate_icloud_config(raw_input, Some(&prev_stored))?;
            let next_cfg = next_stored.resolve(&global);
            let proxy_changed = next_stored.proxy_id != prev_stored.proxy_id;
            if (proxy_changed || next_stored.network_mode != prev_stored.network_mode)
                && self.is_browser_open()
            {
                return Err(CoreError::validation(
                    "请先关闭 iCloud 浏览器，再修改网络模式或出口节点",
                ));
            }
            if next_stored.site != prev_stored.site && self.is_browser_open() {
                return Err(CoreError::validation(
                    "请先关闭 iCloud 浏览器，再修改访问站点",
                ));
            }
            // 新绑定的可用性校验与写入共用仓库锁，防止并发删除节点。
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏，无法保存 iCloud 配置"))?;
            if proxy_changed {
                if let Some(id) = next_stored.proxy_id.as_deref() {
                    repo.validate_proxy_node_available(id)?;
                }
            }
            let was_enabled = prev_stored.enabled;
            clear_expired_cooldown(&mut guard.data, now);
            guard.data.set_config(&next_stored);
            if !is_needs_login(&guard.data) && !has_pending_reconcile(&guard.data) {
                if next_cfg.enabled {
                    guard.data.status = resolve_resting_status(&guard.data, &next_cfg, now);
                    guard.data.failures = 0;
                } else if matches!(
                    guard.data.status.as_str(),
                    "idle" | "cooldown" | "cap_reached"
                ) {
                    guard.data.status = resolve_resting_status(&guard.data, &next_cfg, now);
                }
            }
            guard.data.next_run_at = if can_auto_schedule(&guard.data, &next_cfg) {
                Some(compute_next_schedule_at(&guard.data, &next_cfg, now))
            } else if next_cfg.enabled
                && !is_needs_login(&guard.data)
                && has_pending_reconcile(&guard.data)
            {
                Some(
                    guard
                        .data
                        .next_run_at
                        .filter(|&t| t > now)
                        .unwrap_or_else(|| compute_next_reconcile_at(&guard.data, &next_cfg, now)),
                )
            } else {
                None
            };
            if was_enabled != next_cfg.enabled {
                record_history(
                    &mut guard.data,
                    now,
                    "settings",
                    "ok",
                    if next_cfg.enabled {
                        "已开启持续申请"
                    } else {
                        "已停止自动申请"
                    },
                );
            }
            if let Err(err) =
                save_account_stored_data_locked(&repo, &self.account_id, &guard.data, now)
            {
                guard.data = prev_snapshot;
                return Err(err.into());
            }
        }
        drop(_busy_guard);
        self.emit_changed();
        self.schedule_notify.notify_one();
        Ok(self.state())
    }

    /// 全局配置变更或一键重置沿用全局后，重算当前账号的上限状态与排期并落盘。
    fn sync_with_global_config(
        &self,
        prev_global: &IcloudGlobalConfig,
        next_global: &IcloudGlobalConfig,
        reset_overrides: bool,
    ) -> Result<(), CoreError> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let now = self.now();
        let mut notify_scheduler = false;
        {
            let mut guard = self.state.lock().unwrap();
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            let prev_snapshot = guard.data.clone();
            let mut stored_cfg = guard.data.parsed_config();
            let prev_eff = stored_cfg.resolve(prev_global);
            let cleared_overrides = if reset_overrides {
                stored_cfg.clear_strategy_overrides()
            } else {
                false
            };
            if reset_overrides {
                guard.data.set_config(&stored_cfg);
            }
            let next_eff = stored_cfg.resolve(next_global);
            let mut dirty = reset_overrides && (cleared_overrides || prev_snapshot.version < 2);

            clear_expired_cooldown(&mut guard.data, now);
            let active_now = self.busy.load(Ordering::SeqCst)
                || matches!(guard.data.status.as_str(), "running" | "deleting");
            if !active_now
                && !is_needs_login(&guard.data)
                && !has_pending_reconcile(&guard.data)
                && matches!(
                    guard.data.status.as_str(),
                    "idle" | "cooldown" | "cap_reached"
                )
            {
                let next_status = resolve_resting_status(&guard.data, &next_eff, now);
                if guard.data.status != next_status {
                    if guard.data.status == "cap_reached" {
                        notify_scheduler = true;
                    }
                    guard.data.status = next_status;
                    dirty = true;
                }
            }
            if !active_now {
                let next_run_at = if can_auto_schedule(&guard.data, &next_eff) {
                    let schedule_params_changed = prev_eff.interval_minutes
                        != next_eff.interval_minutes
                        || prev_eff.mode != next_eff.mode;
                    if guard.data.next_run_at.is_none() || schedule_params_changed {
                        Some(compute_next_schedule_at(&guard.data, &next_eff, now))
                    } else {
                        guard.data.next_run_at
                    }
                } else if can_auto_reconcile(&guard.data, &next_eff) {
                    guard.data.next_run_at
                } else {
                    None
                };
                if guard.data.next_run_at != next_run_at {
                    guard.data.next_run_at = next_run_at;
                    dirty = true;
                    notify_scheduler = true;
                }
            }
            if cleared_overrides {
                record_history(
                    &mut guard.data,
                    now,
                    "settings",
                    "ok",
                    "已重置为沿用全局申请配置",
                );
                dirty = true;
                notify_scheduler = true;
            }
            if dirty {
                if self.cancel.is_cancelled() {
                    guard.data = prev_snapshot;
                    return Ok(());
                }
                if let Err(err) =
                    save_account_stored_data(&self.repo, &self.account_id, &guard.data, now)
                {
                    guard.data = prev_snapshot;
                    return Err(err.into());
                }
            }
        }
        if notify_scheduler {
            self.schedule_notify.notify_one();
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<IcloudAccountStateDto, CoreError> {
        let now = self.now();
        let is_busy = self.busy.load(Ordering::SeqCst);
        let save_res = {
            let mut guard = self.state.lock().unwrap();
            let mut cfg = guard.data.parsed_config();
            cfg.enabled = false;
            guard.data.set_config(&cfg);
            guard.data.next_run_at = None;
            record_history(
                &mut guard.data,
                now,
                "settings",
                "ok",
                if is_busy {
                    "已停止后续自动申请，当前操作正在收尾"
                } else {
                    "已停止自动申请"
                },
            );
            save_account_stored_data(&self.repo, &self.account_id, &guard.data, now)
        };
        // 即使落盘失败，当前进程也保持停止并唤醒调度器/信号量等待者，同时向调用方传播存储错误
        self.schedule_notify.notify_waiters();
        save_res.map_err(CoreError::from)?;
        self.emit_changed();
        Ok(self.state())
    }

    pub fn cancel_delete(&self) -> Result<IcloudAccountStateDto, CoreError> {
        let mut progress_cb: Option<(DeleteProgressFn, IcloudDeleteProgress)> = None;
        let mut changed = false;
        {
            let mut guard = self.state.lock().unwrap();
            let display_name = guard.display_name.clone();
            let WorkerState {
                data,
                active_delete,
                ..
            } = &mut *guard;
            if let Some(ref mut del) = active_delete {
                if !del.cancel_requested {
                    del.cancel_requested = true;
                    del.cancel_flag.store(true, Ordering::SeqCst);
                    del.cancel_notify.notify_waiters();
                    changed = true;
                    let msg = format!(
                        "正在停止批量删除（已处理 {} / {}），等待当前邮箱完成…",
                        del.processed, del.total
                    );
                    data.last_message = msg.clone();
                    if let Some(ref cb) = del.on_progress {
                        let remaining_emails = del.build_remaining_emails();
                        progress_cb = Some((
                            Arc::clone(cb),
                            IcloudDeleteProgress {
                                state: None,
                                stage: "cancelling".into(),
                                progress: if del.total > 0 {
                                    del.processed as f64 / del.total as f64
                                } else {
                                    0.0
                                },
                                message: msg,
                                result: json!({
                                    "total": del.total,
                                    "processed": del.processed,
                                    "count": del.count,
                                    "skipped": del.skipped,
                                    "failed": del.failed,
                                    "currentAccountId": self.account_id,
                                    "currentAccountName": display_name,
                                    "currentEmail": del.current_email,
                                    "remainingEmails": remaining_emails,
                                }),
                                blocks_update: None,
                            },
                        ));
                    }
                }
            }
        }
        if let Some((cb, patch)) = progress_cb {
            cb(patch);
        }
        if changed {
            self.persist_and_emit();
        }
        Ok(self.state())
    }

    fn verify_local_ids_exist(&self, ids: &[String]) -> Result<(), CoreError> {
        let selected: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let guard = self.state.lock().unwrap();
        let matched = guard
            .data
            .emails
            .iter()
            .filter(|r| selected.contains(r.id.as_str()))
            .count();
        if matched != selected.len() {
            return Err(CoreError::validation("所选邮箱已变化，请刷新列表"));
        }
        Ok(())
    }

    fn apply_local_ids_without_emit(
        &self,
        ids: &[String],
        usage: Option<&str>,
        local_note: Option<&str>,
    ) -> Result<Vec<LocalEmailRollback>, CoreError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "核心正在排空准备更新或退出，暂时拒绝写入",
                false,
            ));
        }
        let selected: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut guard = self.state.lock().unwrap();
        let matched = guard
            .data
            .emails
            .iter()
            .filter(|r| selected.contains(r.id.as_str()))
            .count();
        if matched != selected.len() {
            return Err(CoreError::validation("所选邮箱已变化，请刷新列表"));
        }
        let mut prev_fields = Vec::with_capacity(selected.len());
        for row in &mut guard.data.emails {
            if selected.contains(row.id.as_str()) {
                prev_fields.push(LocalEmailRollback {
                    id: row.id.clone(),
                    usage: row.usage.clone(),
                    local_note: row.local_note.clone(),
                });
                if let Some(u) = usage {
                    row.usage = u.to_string();
                }
                if let Some(n) = local_note {
                    row.local_note = n.to_string();
                }
            }
        }
        if let Err(err) =
            save_account_stored_data(&self.repo, &self.account_id, &guard.data, self.now())
        {
            Self::restore_local_fields_locked(&mut guard.data, &prev_fields);
            return Err(err.into());
        }
        Ok(prev_fields)
    }

    fn restore_local_fields_locked(data: &mut IcloudStoredData, rollbacks: &[LocalEmailRollback]) {
        let by_id: HashMap<&str, &LocalEmailRollback> =
            rollbacks.iter().map(|r| (r.id.as_str(), r)).collect();
        for row in &mut data.emails {
            if let Some(prev) = by_id.get(row.id.as_str()) {
                row.usage = prev.usage.clone();
                row.local_note = prev.local_note.clone();
            }
        }
    }

    fn rollback_local_ids(&self, rollbacks: &[LocalEmailRollback]) {
        let mut guard = self.state.lock().unwrap();
        Self::restore_local_fields_locked(&mut guard.data, rollbacks);
        let _ = save_account_stored_data(&self.repo, &self.account_id, &guard.data, self.now());
    }

    pub fn update_local_ids(
        &self,
        ids: &[String],
        usage: Option<&str>,
        local_note: Option<&str>,
    ) -> Result<IcloudAccountStateDto, CoreError> {
        if ids.is_empty() || ids.len() > 10_000 {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
        let selected: HashSet<&str> = ids.iter().map(String::as_str).collect();
        if selected.len() != ids.len() {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
        validate_local_update_patch(usage, local_note)?;
        let _ = self.apply_local_ids_without_emit(ids, usage, local_note)?;
        self.emit_changed();
        Ok(self.state())
    }

    pub fn acknowledge(&self) -> Result<IcloudAccountStateDto, CoreError> {
        let _busy_guard = self.try_acquire_busy_silent()?;
        let now = self.now();
        let global = self.current_global_config();
        {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            if guard.data.pending_delete.is_some() {
                return Err(CoreError::validation("删除结果待核对，请同步列表确认"));
            }
            clear_expired_cooldown(&mut guard.data, now);
            guard.data.pending_create = None;
            let cfg = guard.data.effective_config(&global);
            guard.data.status = resolve_resting_status(&guard.data, &cfg, now);
            guard.data.next_run_at = if can_auto_schedule(&guard.data, &cfg) {
                Some(compute_next_schedule_at(&guard.data, &cfg, now))
            } else {
                None
            };
            let msg =
                if cfg.enabled && is_email_cap_reached(&guard.data.emails, cfg.max_email_count) {
                    "已手动确认待核对结果，当前已达单账号邮箱上限，暂不自动申请"
                } else if cfg.enabled {
                    "已手动确认待核对结果，自动申请将在设定间隔后继续"
                } else {
                    "已手动确认待核对结果，自动申请保持关闭"
                };
            record_history(&mut guard.data, now, "reconcile", "ok", msg);
            if let Err(err) =
                save_account_stored_data(&self.repo, &self.account_id, &guard.data, now)
            {
                guard.data = prev_snapshot;
                return Err(err.into());
            }
        }
        drop(_busy_guard);
        self.emit_changed();
        self.schedule_notify.notify_one();
        Ok(self.state())
    }

    fn apply_list_to_data(
        d: &mut IcloudStoredData,
        list: &IcloudListSnapshot,
        global: &IcloudGlobalConfig,
        now: i64,
        is_busy: bool,
    ) -> Result<(), IcloudError> {
        if let Some(ref bound_key) = d.account_key {
            if !list.matches_account_key(bound_key) {
                return Err(IcloudError::new(
                    "account",
                    "此 Profile 登录了不同的 Apple 账号，请登录原账号后再同步",
                ));
            }
        }
        let migrated_site_key = d
            .account_key
            .as_deref()
            .is_some_and(|prev| prev != list.account_key);
        let was_waiting_login = is_needs_login(d);
        let was_blocked = was_waiting_login || matches!(d.status.as_str(), "uncertain" | "paused");
        d.prune_recent_submitted(now);
        d.prune_recent_deleted(now);
        let mut effective_remote = list.emails.clone();
        d.filter_out_recent_deleted(&mut effective_remote);
        d.remove_recent_deleted_from_local();

        let pending_create_email = d.pending_create.as_ref().map(|p| p.email.clone());
        let created = pending_create_email.as_deref().is_some_and(|pe| {
            effective_remote
                .iter()
                .any(|r| r.email.eq_ignore_ascii_case(pe))
        });
        let mut created_set: HashSet<String> = d
            .recent_submitted
            .iter()
            .map(|item| item.email.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if created {
            if let Some(ref pe) = pending_create_email {
                created_set.insert(pe.trim().to_ascii_lowercase());
            }
        }
        let mut merged =
            merge_icloud_emails_with_created(&d.emails, &effective_remote, &created_set);
        d.account_key = Some(list.account_key.clone());
        d.last_sync_at = Some(now);

        if let Some(ref pd) = d.pending_delete.clone() {
            let still_remote = effective_remote
                .iter()
                .any(|r| r.id == pd.id || r.email.eq_ignore_ascii_case(&pd.email));
            if !still_remote {
                merged.retain(|r| r.id != pd.id && !r.email.eq_ignore_ascii_case(&pd.email));
                d.pending_delete = None;
                d.remember_recent_deleted(pd.id.clone(), pd.email.clone(), now);
                record_history(d, now, "delete", "ok", &format!("已删除：{}", pd.email));
            }
        }
        d.emails = merged;

        if created {
            if let Some(pc) = d.pending_create.take() {
                d.recent_submitted
                    .retain(|item| !item.email.eq_ignore_ascii_case(&pc.email));
                record_history(d, now, "create", "ok", &format!("创建成功：{}", pc.email));
            }
        }

        // 若近期已提交待观察列表中的地址在后续同步里延迟出现，自动标记确认并移出观察列表
        let mut late_confirmed = Vec::new();
        d.recent_submitted.retain(|item| {
            let appeared = effective_remote
                .iter()
                .any(|r| r.email.eq_ignore_ascii_case(&item.email));
            if appeared {
                late_confirmed.push(item.email.clone());
                false
            } else {
                true
            }
        });
        for email in late_confirmed {
            record_history(
                d,
                now,
                "reconcile",
                "ok",
                &format!("延迟同步确认创建成功：{email}"),
            );
        }

        clear_expired_cooldown(d, now);
        let mut stored_cfg = d.parsed_config();
        if let Some(ref detected_site) = list.detected_site {
            if matches!(detected_site.as_str(), "cn" | "global")
                && stored_cfg.site != *detected_site
            {
                stored_cfg.site = detected_site.clone();
                d.set_config(&stored_cfg);
            }
        }
        let cfg = stored_cfg.resolve(global);
        if !has_pending_reconcile(d) {
            if was_blocked {
                d.status = if is_email_cap_reached(&d.emails, cfg.max_email_count) {
                    "cap_reached".into()
                } else if !was_waiting_login && d.cooldown_until.unwrap_or(0) > now {
                    "cooldown".into()
                } else {
                    "idle".into()
                };
                d.failures = 0;
            } else if !is_busy && matches!(d.status.as_str(), "idle" | "cooldown" | "cap_reached") {
                d.status = resolve_resting_status(d, &cfg, now);
            }
        }
        if !is_busy && !has_pending_reconcile(d) && (was_waiting_login || migrated_site_key) {
            let msg = if migrated_site_key {
                let site_label = match list.detected_site.as_deref() {
                    Some("cn") => "中国大陆版（icloud.com.cn）",
                    Some("global") => "国际版（icloud.com）",
                    _ => "当前站点",
                };
                format!(
                    "已检测到同一 Apple 账号切换至{site_label}，已同步 {} 个 iCloud 邮箱",
                    list.emails.len()
                )
            } else {
                format!("已登录并同步 {} 个 iCloud 邮箱", list.emails.len())
            };
            record_history(d, now, "sync", "ok", &msg);
        }
        if !can_auto_schedule(d, &cfg) && !can_auto_reconcile(d, &cfg) {
            d.next_run_at = None;
        } else if can_auto_schedule(d, &cfg)
            && (was_blocked || (!is_busy && d.next_run_at.is_none()))
        {
            d.next_run_at = Some(compute_next_schedule_at(d, &cfg, now));
        } else if !is_busy
            && has_pending_reconcile(d)
            && !is_needs_login(d)
            && cfg.enabled
            && d.next_run_at.is_none()
        {
            d.next_run_at = Some(compute_next_reconcile_at(d, &cfg, now));
        }
        Ok(())
    }

    fn accept_list(&self, list: &IcloudListSnapshot) -> Result<(), IcloudError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
        // 独立 sync() 或批量删除 delete_batch_for_multi 期间由主流程原子提交状态；
        // 此处仅做账号指纹校验，严禁让页面被动触发的 /hme/list 竞态覆写本地列表或复活已删邮箱。
        if self.sync_in_progress.load(Ordering::SeqCst)
            || self.delete_in_progress.load(Ordering::SeqCst)
        {
            let guard = self.state.lock().unwrap();
            if let Some(ref bound_key) = guard.data.account_key {
                if !list.matches_account_key(bound_key) {
                    return Err(IcloudError::new(
                        "account",
                        "此 Profile 登录了不同的 Apple 账号，请登录原账号后再同步",
                    ));
                }
            }
            return Ok(());
        }
        let now = self.now();
        let is_busy = self.busy.load(Ordering::SeqCst);
        let global = self.current_global_config();
        {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            if let Err(err) = Self::apply_list_to_data(&mut guard.data, list, &global, now, is_busy)
            {
                guard.data = prev_snapshot;
                return Err(err);
            }
            if let Err(err) =
                save_account_stored_data(&self.repo, &self.account_id, &guard.data, now)
            {
                guard.data = prev_snapshot;
                return Err(err);
            }
        }
        self.emit_changed();
        self.schedule_notify.notify_one();
        Ok(())
    }

    fn record_failure(&self, action: &str, err: &IcloudError) {
        let now = self.now();
        let global = self.current_global_config();
        let mut guard = self.state.lock().unwrap();
        let d = &mut guard.data;
        let stored_cfg = d.parsed_config();
        let cfg = stored_cfg.resolve(&global);
        let was_waiting_login = is_needs_login(d);
        let kind = err.kind.as_str();

        if err.creation_rejected && d.pending_create.as_ref().is_some_and(|p| !p.confirmed) {
            d.pending_create = None;
        }
        if err.delete_rejected && d.pending_delete.is_some() {
            d.pending_delete = None;
        }
        remember_cooldown(d, err, now);

        if let Some(ref pd) = d.pending_delete.clone() {
            d.status = "uncertain".into();
            let mut eff_stored = stored_cfg;
            if kind == "account" {
                eff_stored.enabled = false;
                d.set_config(&eff_stored);
            }
            let eff_cfg = eff_stored.resolve(&global);
            let auto_retry =
                eff_cfg.enabled && !was_waiting_login && !matches!(kind, "auth" | "account");
            if auto_retry {
                d.failures = d.failures.saturating_add(1);
                d.next_run_at = Some(compute_next_reconcile_at(d, &eff_cfg, now));
            } else {
                d.next_run_at = None;
            }
            let msg = if action == "sync" {
                if auto_retry {
                    format!(
                        "删除结果待核对（{}），同步失败（{}），将自动重试核对",
                        pd.email, err.message
                    )
                } else {
                    format!("删除结果待核对（{}），同步失败：{}", pd.email, err.message)
                }
            } else if auto_retry {
                format!(
                    "删除结果待核对：{}，已停止批量删除；将自动同步核对，自动申请不会停止",
                    pd.email
                )
            } else {
                format!(
                    "删除结果待核对：{}，已停止批量删除；请同步列表确认",
                    pd.email
                )
            };
            record_history(
                d,
                now,
                if action == "sync" { "sync" } else { "delete" },
                "uncertain",
                &msg,
            );
            return;
        }

        if let Some(ref pc) = d.pending_create.clone() {
            d.status = "uncertain".into();
            let mut eff_stored = stored_cfg;
            if kind == "account" {
                eff_stored.enabled = false;
                d.set_config(&eff_stored);
            }
            let eff_cfg = eff_stored.resolve(&global);
            let auto_retry =
                eff_cfg.enabled && !was_waiting_login && !matches!(kind, "auth" | "account");
            if auto_retry {
                d.failures = d.failures.saturating_add(1);
                d.next_run_at = Some(compute_next_reconcile_at(d, &eff_cfg, now));
            } else {
                d.next_run_at = None;
            }
            let msg = if action == "sync" {
                if auto_retry {
                    format!(
                        "待核对地址 {} 同步失败（{}），将自动重试核对",
                        pc.email, err.message
                    )
                } else {
                    format!("待核对地址 {} 仍未确认：{}", pc.email, err.message)
                }
            } else if matches!(kind, "auth" | "account") {
                format!(
                    "待核对地址 {} 尚未确认（{}），请先登录并同步列表",
                    pc.email, err.message
                )
            } else if auto_retry {
                format!(
                    "自动同步后尚未确认 {}，将自动重试核对，期间不会重复创建",
                    pc.email
                )
            } else {
                format!(
                    "自动同步后仍无法确认 {} 的创建结果，请同步列表核对",
                    pc.email
                )
            };
            record_history(d, now, action, "uncertain", &msg);
            return;
        }

        match kind {
            "cap_reached" => {
                if d.status != "paused" {
                    d.status = "cap_reached".into();
                }
                d.failures = 0;
                d.next_run_at = None;
            }
            "rate_limit" | "limit" => {
                d.status = if is_email_cap_reached(&d.emails, cfg.max_email_count) {
                    "cap_reached".into()
                } else {
                    "cooldown".into()
                };
                d.failures = 0;
                d.next_run_at = if can_auto_schedule(d, &cfg) {
                    Some(
                        d.cooldown_until
                            .unwrap_or(now + HOUR_MS)
                            .max(now + i64::from(cfg.interval_minutes) * 60_000),
                    )
                } else {
                    None
                };
            }
            "account" => {
                d.status = "needs_login".into();
                let mut next_stored = stored_cfg;
                next_stored.enabled = false;
                d.set_config(&next_stored);
                d.next_run_at = None;
                d.failures = 0;
            }
            "auth" => {
                d.status = "needs_login".into();
                d.next_run_at = None;
                d.failures = 0;
            }
            _ => {
                // 包含 format / timeout / service 等所有非鉴权异常：一律按退避自动重试，绝不因单次异常永久停掉调度
                d.status = resolve_resting_status(d, &cfg, now);
                if action == "create" {
                    d.failures = d.failures.saturating_add(1);
                    let shift = d.failures.saturating_sub(1).min(4);
                    let backoff = (5u32 << shift).min(60).max(cfg.interval_minutes);
                    d.next_run_at = if can_auto_schedule(d, &cfg) {
                        Some(
                            d.cooldown_until
                                .unwrap_or(0)
                                .max(now + i64::from(backoff) * 60_000),
                        )
                    } else {
                        None
                    };
                } else if !can_auto_schedule(d, &cfg) {
                    d.next_run_at = None;
                } else if d.next_run_at.is_none() {
                    d.next_run_at = Some(compute_next_schedule_at(d, &cfg, now));
                }
            }
        }

        if was_waiting_login {
            d.status = if d.account_key.is_some() {
                "needs_login".into()
            } else {
                "not_logged_in".into()
            };
            d.next_run_at = None;
        }
        record_history(d, now, action, kind, &err.message);
    }

    fn begin_exclusive(&self, action: &str) -> Result<ExclusiveGuard, CoreError> {
        if self.stopping.load(Ordering::SeqCst) && action != "close" {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "应用正在退出或准备更新",
                false,
            ));
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(busy_error());
        }
        self.persist_and_emit();
        Ok(ExclusiveGuard {
            busy: Arc::clone(&self.busy),
        })
    }

    async fn new_browser(
        self: &Arc<Self>,
        config: IcloudStoredConfig,
        headed: bool,
        operation_id: Option<String>,
    ) -> Result<Arc<dyn IcloudBrowserDriver>, IcloudError> {
        if self
            .browser_runs
            .list()
            .active
            .iter()
            .any(|r| r.account_id == self.account_id)
        {
            return Err(IcloudError::new(
                "close",
                "iCloud 浏览器仍在运行或等待回收，请先关闭",
            ));
        }

        let mgr_for_list = Arc::clone(self);
        let mgr_for_close = Arc::clone(self);
        let target_browser: Arc<Mutex<Option<Weak<dyn IcloudBrowserDriver>>>> =
            Arc::new(Mutex::new(None));
        let target_for_close = Arc::clone(&target_browser);
        let hooks = IcloudBrowserHooks {
            on_list: Arc::new(move |list| {
                let res = mgr_for_list.accept_list(&list);
                if let Err(ref err) = res {
                    if !mgr_for_list.busy.load(Ordering::SeqCst)
                        && !mgr_for_list.stopping.load(Ordering::SeqCst)
                    {
                        mgr_for_list.record_failure("sync", err);
                        mgr_for_list.persist_and_emit();
                    }
                }
                res
            }),
            on_closed: Arc::new(move || {
                let mgr = Arc::clone(&mgr_for_close);
                let target_slot = Arc::clone(&target_for_close);
                tokio::spawn(async move {
                    if mgr.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    // 等待正在执行的短任务结束，再释放对应的手动窗口句柄
                    while mgr.busy.load(Ordering::SeqCst) && !mgr.stopping.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    if mgr.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    let closed_target = target_slot
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .and_then(|w| w.upgrade());
                    let Some(closed_target) = closed_target else {
                        return;
                    };
                    let is_same_manual = mgr
                        .manual
                        .lock()
                        .await
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, &closed_target));
                    if is_same_manual {
                        let _ = mgr.close_if_manual_matches(&closed_target).await;
                    }
                });
            }),
        };

        let browser = (self.browser_factory)(hooks);
        if let Ok(mut slot) = target_browser.lock() {
            *slot = Some(Arc::downgrade(&browser));
        }
        {
            *self.worker.lock().await = Some(Arc::clone(&browser));
        }
        let child_cancel = self.cancel.child_token();
        if let Err(err) = browser
            .launch(config, headed, operation_id, child_cancel)
            .await
        {
            let _ = self.close_browser(&browser).await;
            return Err(err);
        }
        Ok(browser)
    }

    async fn close_browser(
        &self,
        browser: &Arc<dyn IcloudBrowserDriver>,
    ) -> Result<(), IcloudError> {
        let res = browser.close().await;
        {
            let mut m = self.manual.lock().await;
            if m.as_ref().is_some_and(|b| Arc::ptr_eq(b, browser)) {
                *m = None;
                self.manual_open.store(false, Ordering::SeqCst);
            }
        }
        {
            let mut w = self.worker.lock().await;
            if w.as_ref().is_some_and(|b| Arc::ptr_eq(b, browser)) {
                *w = None;
            }
        }
        res
    }

    async fn acquire_browser(
        self: &Arc<Self>,
        operation_id: Option<String>,
    ) -> Result<(Arc<dyn IcloudBrowserDriver>, bool), IcloudError> {
        if let Some(manual) = self.manual.lock().await.clone() {
            return Ok((manual, false));
        }
        let cfg = self.state.lock().unwrap().data.parsed_config();
        let browser = self.new_browser(cfg, false, operation_id).await?;
        Ok((browser, true))
    }

    /// 手动打开登录浏览器（不受后台并发信号量限制）。
    pub async fn open(self: &Arc<Self>, operation_id: Option<String>) -> Result<Value, CoreError> {
        let _guard = self.begin_exclusive("open")?;
        let res: Result<Value, IcloudError> = async {
            if self.manual.lock().await.is_some() {
                return Ok(json!({ "ok": true }));
            }
            let cfg = self.state.lock().unwrap().data.parsed_config();
            let browser = self.new_browser(cfg, true, operation_id).await?;
            *self.manual.lock().await = Some(Arc::clone(&browser));
            self.manual_open.store(true, Ordering::SeqCst);
            *self.worker.lock().await = None;
            if let Err(err) = browser.open_login().await {
                let _ = self.close_browser(&browser).await;
                return Err(err);
            }
            let now = self.now();
            {
                let mut st = self.state.lock().unwrap();
                record_history(
                    &mut st.data,
                    now,
                    "open",
                    "ok",
                    "请在专用浏览器中手动登录并进入隐藏邮件地址；完成后同步列表",
                );
            }
            Ok(json!({ "ok": true }))
        }
        .await;

        drop(_guard);
        self.finish_exclusive("open", res)
    }

    async fn close_if_manual_matches(
        self: &Arc<Self>,
        target: &Arc<dyn IcloudBrowserDriver>,
    ) -> Result<(), CoreError> {
        let _guard = self.begin_exclusive("close")?;
        let matches = self
            .manual
            .lock()
            .await
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, target));
        let res = if matches {
            self.close_browser(target)
                .await
                .map(|_| json!({ "ok": true }))
        } else {
            Ok(json!({ "ok": true }))
        };
        drop(_guard);
        if matches {
            self.finish_exclusive("close", res).map(|_| ())
        } else {
            if !self.stopping.load(Ordering::SeqCst) {
                self.emit_changed();
            }
            Ok(())
        }
    }

    pub async fn close(self: &Arc<Self>) -> Result<Value, CoreError> {
        let _guard = self.begin_exclusive("close")?;
        let res: Result<Value, IcloudError> = async {
            let browser = {
                let m = self.manual.lock().await.clone();
                if m.is_some() {
                    m
                } else {
                    self.worker.lock().await.clone()
                }
            };
            if let Some(b) = browser {
                self.close_browser(&b).await?;
            } else {
                let active_run = self
                    .browser_runs
                    .list()
                    .active
                    .into_iter()
                    .find(|r| r.account_id == self.account_id);
                if let Some(run) = active_run {
                    let closed = self
                        .browser_runs
                        .close(&run.browser_run_id, "icloud-close")
                        .await;
                    if closed.as_ref().is_none_or(|r| r.state != "closed") {
                        return Err(IcloudError::new(
                            "close",
                            "iCloud 浏览器尚未完全关闭，请重试",
                        ));
                    }
                }
            }
            Ok(json!({ "ok": true }))
        }
        .await;

        drop(_guard);
        self.finish_exclusive("close", res)
    }

    pub async fn sync(self: &Arc<Self>, operation_id: Option<String>) -> Result<Value, CoreError> {
        let _guard = self.begin_exclusive("sync")?;
        let res: Result<Value, IcloudError> = async {
            let (browser, owned) = self.acquire_browser(operation_id).await?;
            let work = async {
                struct SyncFlagGuard(Arc<AtomicBool>);
                impl Drop for SyncFlagGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                self.sync_in_progress.store(true, Ordering::SeqCst);
                let _sync_flag = SyncFlagGuard(Arc::clone(&self.sync_in_progress));
                let list = browser.sync().await?;
                drop(_sync_flag);
                let now = self.now();
                let global = self.current_global_config();
                {
                    let mut st = self.state.lock().unwrap();
                    let prev_snapshot = st.data.clone();
                    if let Err(err) =
                        Self::apply_list_to_data(&mut st.data, &list, &global, now, true)
                    {
                        st.data = prev_snapshot;
                        return Err(err);
                    }
                    let d = &mut st.data;
                    let resolved = reconcile_pending_after_sync(d, list.emails.len(), &global, now);
                    d.failures = 0;
                    let cfg = d.effective_config(&global);
                    if !resolved {
                        if !has_pending_reconcile(d)
                            && matches!(d.status.as_str(), "idle" | "cooldown" | "cap_reached")
                        {
                            d.status = resolve_resting_status(d, &cfg, now);
                            if !can_auto_schedule(d, &cfg) {
                                d.next_run_at = None;
                            } else if d.next_run_at.is_none() {
                                d.next_run_at = Some(compute_next_schedule_at(d, &cfg, now));
                            }
                        }
                        let msg = format!("已同步 {} 个 iCloud 邮箱", list.emails.len());
                        record_history(d, now, "sync", "ok", &msg);
                    }
                    // 在同一状态锁内完成落盘与失败回滚，消除并发状态覆写与半提交可见窗口
                    if let Err(err) =
                        save_account_stored_data(&self.repo, &self.account_id, &st.data, now)
                    {
                        st.data = prev_snapshot;
                        return Err(err);
                    }
                }
                Ok(json!({ "ok": true }))
            }
            .await;
            if owned {
                let _ = self.close_browser(&browser).await;
            }
            work
        }
        .await;

        drop(_guard);
        if res.is_ok() {
            if !self.stopping.load(Ordering::SeqCst) {
                self.emit_changed();
                self.schedule_notify.notify_one();
            }
            return res.map_err(CoreError::from);
        }
        self.finish_exclusive("sync", res)
    }

    pub async fn run_now(
        self: &Arc<Self>,
        operation_id: Option<String>,
    ) -> Result<Value, CoreError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "核心正在排空准备更新或退出，暂时拒绝写入",
                false,
            ));
        }
        if self.busy.load(Ordering::SeqCst) {
            return Err(busy_error());
        }
        let global = self.current_global_config();
        {
            let st = self.state.lock().unwrap();
            let cfg = st.data.effective_config(&global);
            if !cfg.enabled {
                return Err(CoreError::validation("请先保存设置并开启自动申请"));
            }
            if is_needs_login(&st.data) {
                return Err(CoreError::validation(
                    "自动申请已开启，正在等待登录；请打开 iCloud 登录并同步列表",
                ));
            }
            if st.data.pending_delete.is_some() {
                return Err(CoreError::validation(
                    "请先同步列表核对上次删除结果，再执行自动申请",
                ));
            }
            if let Some(cap) = cfg.max_email_count {
                let current_count = count_cloud_emails(&st.data.emails);
                if current_count >= cap as usize {
                    return Err(CoreError::validation(format!(
                        "当前云端已有 {current_count} 个邮箱，已达到单账号邮箱上限（{cap}），无法继续申请；请先删除部分邮箱或调高上限（如已在云端删除请先同步列表）"
                    )));
                }
            }
        }
        if self.manual_open.load(Ordering::SeqCst) {
            return Err(CoreError::validation(
                "请先关闭手动 iCloud 浏览器，再立即执行自动申请",
            ));
        }
        self.create_inner(operation_id, true, true).await
    }

    pub async fn create(
        self: &Arc<Self>,
        operation_id: Option<String>,
    ) -> Result<Value, CoreError> {
        if !self.stopping.load(Ordering::SeqCst) && !self.busy.load(Ordering::SeqCst) {
            let global = self.current_global_config();
            let st = self.state.lock().unwrap();
            if st.data.pending_delete.is_none() && !is_needs_login(&st.data) {
                let cfg = st.data.effective_config(&global);
                if let Some(cap) = cfg.max_email_count {
                    let current_count = count_cloud_emails(&st.data.emails);
                    if current_count >= cap as usize {
                        return Err(CoreError::validation(format!(
                            "当前云端已有 {current_count} 个邮箱，已达到单账号邮箱上限（{cap}），无法继续申请；请先删除部分邮箱或调高上限（如已在云端删除请先同步列表）"
                        )));
                    }
                }
            }
        }
        self.create_inner(operation_id, false, false).await
    }

    /// 后台自动调度单轮触发：执行前先申请共享并发信号量，保护同时运行的后台浏览器数量。
    pub async fn tick(self: &Arc<Self>) {
        if self.stopping.load(Ordering::SeqCst) || self.cancel.is_cancelled() {
            return;
        }
        let now = self.now();
        let global = self.current_global_config();
        let should_precheck = {
            let mut st = self.state.lock().unwrap();
            let cfg = st.data.effective_config(&global);
            if !can_auto_schedule(&st.data, &cfg) && !can_auto_reconcile(&st.data, &cfg) {
                false
            } else {
                clear_expired_cooldown(&mut st.data, now);
                true
            }
        };
        if !should_precheck {
            return;
        }
        if self.is_active() {
            {
                let mut st = self.state.lock().unwrap();
                st.data.next_run_at =
                    Some(st.data.cooldown_until.unwrap_or(0).max(self.now() + 60_000));
            }
            self.persist_and_emit();
            return;
        }

        // 后台自动轮次执行前申请共享信号量；等待前先 enable 通知句柄避免丢唤醒，支持排空/停用/取消立即退出且不占用本账号 busy 锁
        let _permit = loop {
            let notified = self.schedule_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.stopping.load(Ordering::SeqCst) || self.cancel.is_cancelled() {
                return;
            }
            let global_live = self.current_global_config();
            let still_eligible = {
                let st = self.state.lock().unwrap();
                let cfg = st.data.effective_config(&global_live);
                can_auto_schedule(&st.data, &cfg) || can_auto_reconcile(&st.data, &cfg)
            };
            if !still_eligible {
                return;
            }
            tokio::select! {
                res = Arc::clone(&self.background_semaphore).acquire_owned() => {
                    match res {
                        Ok(permit) => break permit,
                        Err(_) => return,
                    }
                }
                _ = &mut notified => {}
                _ = self.cancel.cancelled() => return,
            }
        };
        if self.stopping.load(Ordering::SeqCst) || self.cancel.is_cancelled() {
            return;
        }

        // 拿到许可后重新校验状态，防止等待期间账号已停用、达到上限、打开手动窗口或被移除
        let now = self.now();
        let global_after = self.current_global_config();
        let (should_run, has_pending, next_run_at) = {
            let mut st = self.state.lock().unwrap();
            let cfg = st.data.effective_config(&global_after);
            if !can_auto_schedule(&st.data, &cfg) && !can_auto_reconcile(&st.data, &cfg) {
                return;
            }
            clear_expired_cooldown(&mut st.data, now);
            (
                true,
                has_pending_reconcile(&st.data),
                st.data.next_run_at.unwrap_or(0),
            )
        };
        if !should_run {
            return;
        }
        if self.is_active() {
            {
                let mut st = self.state.lock().unwrap();
                st.data.next_run_at =
                    Some(st.data.cooldown_until.unwrap_or(0).max(self.now() + 60_000));
            }
            self.persist_and_emit();
            return;
        }
        if has_pending {
            if next_run_at > self.now() {
                return;
            }
            let _ = self.sync(None).await;
            return;
        }
        let _ = self.create_inner(None, true, false).await;
    }

    async fn create_inner(
        self: &Arc<Self>,
        operation_id: Option<String>,
        automatic: bool,
        immediate: bool,
    ) -> Result<Value, CoreError> {
        let _guard = self.begin_exclusive("create")?;
        let (prev_next_run, prev_cooldown, prev_attempts) = {
            let st = self.state.lock().unwrap();
            (
                st.data.next_run_at,
                st.data.cooldown_until,
                st.data.attempts.clone(),
            )
        };

        let mut count: usize = 0;
        let mut deferred = false;

        let res: Result<Value, IcloudError> = async {
            let now = self.now();
            let global_initial = self.current_global_config();
            let (stored_cfg, cfg) = {
                let mut st = self.state.lock().unwrap();
                if st.data.pending_delete.is_some() {
                    return Err(IcloudError::new("validation", "删除结果待核对，请先同步列表"));
                }
                let stored_cfg = st.data.parsed_config();
                let cfg = stored_cfg.resolve(&global_initial);
                if automatic && !cfg.enabled {
                    return Ok(json!({ "ok": true }));
                }
                if !is_needs_login(&st.data) {
                    if let Some(cap) = cfg.max_email_count {
                        let current_count = count_cloud_emails(&st.data.emails);
                        if current_count >= cap as usize {
                            let prev_status = st.data.status.clone();
                            if st.data.status != "paused" {
                                st.data.status = "cap_reached".into();
                            }
                            st.data.next_run_at = None;
                            if automatic {
                                if prev_status != "cap_reached" && st.data.status == "cap_reached" {
                                    record_history(
                                        &mut st.data,
                                        now,
                                        "round",
                                        "ok",
                                        &format!(
                                            "当前云端已有 {current_count} 个邮箱，已达到单账号邮箱上限（{cap}），自动申请已暂停"
                                        ),
                                    );
                                }
                                return Ok(json!({ "ok": true, "count": 0, "capReached": true }));
                            }
                            return Err(IcloudError::new(
                                "cap_reached",
                                format!(
                                    "当前云端已有 {current_count} 个邮箱，已达到单账号邮箱上限（{cap}），无法继续申请"
                                ),
                            ));
                        }
                    }
                }
                clear_expired_cooldown(&mut st.data, now);
                let allowed_at = next_allowed_create_with_mode(&st.data, &cfg.mode, now);
                if !immediate && allowed_at > now {
                    if automatic {
                        deferred = true;
                        st.data.next_run_at = Some(st.data.next_run_at.unwrap_or(0).max(allowed_at));
                        if st.data.cooldown_until.unwrap_or(0) > now {
                            st.data.status = "cooldown".into();
                        }
                        return Ok(json!({ "ok": true, "count": 0, "deferred": true }));
                    }
                    return Err(IcloudError::with_retry_at(
                        "rate_limit",
                        "申请仍在冷却中，等待后再试",
                        Some(allowed_at),
                    ));
                }
                if automatic {
                    st.data.next_run_at = None;
                    let msg = if immediate {
                        "开始立即执行一轮，成功申请后重新计时；未成功则保留原等待时间"
                    } else {
                        "开始执行自动申请，本轮结束后重新计算下次申请时间"
                    };
                    record_history(&mut st.data, now, "round", "started", msg);
                }
                (stored_cfg, cfg)
            };
            if automatic {
                self.persist_and_emit();
            }

            let (browser, owned) = self.acquire_browser(operation_id).await?;
            let work: Result<Value, IcloudError> = async {
                let prev_pending = self.state.lock().unwrap().data.pending_create.clone();
                let mut list = browser.sync().await?;
                self.accept_list(&list)?;
                let still_pending = self.state.lock().unwrap().data.pending_create.clone();
                if let Some(absent) = still_pending {
                    if automatic {
                        let rec_now = self.now();
                        {
                            let mut st = self.state.lock().unwrap();
                            st.data.pending_create = None;
                            let email = absent.email.clone();
                            st.data.remember_recent_submitted(absent, rec_now);
                            record_history(
                                &mut st.data,
                                rec_now,
                                "reconcile",
                                "ok",
                                &format!(
                                    "本轮前同步未在云端找到上次待核对地址 {email}，已记入待观察并继续自动申请"
                                ),
                            );
                        }
                        self.persist_and_emit();
                    } else {
                        return Err(IcloudError::new(
                            "uncertain",
                            "自动同步后仍无法确认上次创建结果",
                        ));
                    }
                } else if let Some(prev_p) = prev_pending {
                    if !automatic {
                        return Ok(json!({
                            "ok": true,
                            "email": prev_p.email,
                            "count": 0,
                            "reconciled": true,
                        }));
                    }
                }

                // 同步后依据云端实时邮箱总数与单账号邮箱上限计算本轮实际可申请上限（如上限 750、已有 747、每轮 5 -> 本轮最多申请 3 个）
                let global_synced = self.current_global_config();
                let (initial_cloud_count, live_cfg_start) = {
                    let st = self.state.lock().unwrap();
                    (
                        count_cloud_emails(&st.data.emails),
                        st.data.effective_config(&global_synced),
                    )
                };
                let base_target = if !automatic || live_cfg_start.mode == "single" {
                    1usize
                } else if live_cfg_start.mode == "batch" {
                    live_cfg_start.batch_size as usize
                } else {
                    usize::MAX
                };
                let target = match live_cfg_start.max_email_count {
                    Some(cap) => base_target.min((cap as usize).saturating_sub(initial_cloud_count)),
                    None => base_target,
                };
                if target == 0 {
                    let cap = live_cfg_start.max_email_count.unwrap_or(0);
                    if !automatic {
                        return Err(IcloudError::new(
                            "cap_reached",
                            format!(
                                "同步后云端已有 {initial_cloud_count} 个邮箱，已达到单账号邮箱上限（{cap}），无法继续申请"
                            ),
                        ));
                    }
                    let cap_now = self.now();
                    {
                        let mut st = self.state.lock().unwrap();
                        st.data.status = "cap_reached".into();
                        st.data.failures = 0;
                        st.data.next_run_at = None;
                        let suffix = if live_cfg_start.enabled {
                            "，自动申请已暂停，删除邮箱回落后自动恢复"
                        } else {
                            ""
                        };
                        record_history(
                            &mut st.data,
                            cap_now,
                            "round",
                            "ok",
                            &format!(
                                "同步后云端已有 {initial_cloud_count} 个邮箱，已达单账号邮箱上限（{cap}）{suffix}"
                            ),
                        );
                    }
                    return Ok(json!({
                        "ok": true,
                        "count": 0,
                        "capReached": true,
                    }));
                }

                let mut last_email: Option<String> = None;
                let mut consecutive_unconfirmed: usize = 0;
                let mut unconfirmed_total: usize = 0;
                let loop_res: Result<(), IcloudError> = async {
                    while count < target {
                        let loop_now = self.now();
                        let loop_global = self.current_global_config();
                        let (loop_stored, loop_cfg) = {
                            let st = self.state.lock().unwrap();
                            let s = st.data.parsed_config();
                            let e = s.resolve(&loop_global);
                            if self.stopping.load(Ordering::SeqCst) || (automatic && !e.enabled) {
                                break;
                            }
                            if is_email_cap_reached(&st.data.emails, e.max_email_count) {
                                break;
                            }
                            if !immediate {
                                let allowed_at =
                                    next_allowed_create_with_mode(&st.data, &e.mode, loop_now);
                                if allowed_at > loop_now {
                                    return Err(IcloudError::with_retry_at(
                                        "rate_limit",
                                        "已达到本地滚动一小时申请限制，等待冷却",
                                        Some(allowed_at),
                                    ));
                                }
                                if e.mode != "until_limit" {
                                    let mut recent: Vec<i64> = list
                                        .emails
                                        .iter()
                                        .filter_map(|r| iso_to_ms(&r.created_at))
                                        .filter(|&at| at > loop_now - HOUR_MS)
                                        .collect();
                                    recent.sort_unstable();
                                    if recent.len() >= 5 {
                                        let retry_at = recent[recent.len() - 5] + HOUR_MS + 1_000;
                                        return Err(IcloudError::with_retry_at(
                                            "rate_limit",
                                            "iCloud 列表显示最近一小时已创建至少 5 个地址，等待冷却",
                                            Some(retry_at),
                                        ));
                                    }
                                }
                            }
                            (s, e)
                        };

                        {
                            let mut st = self.state.lock().unwrap();
                            st.data.attempts.retain(|&at| at > loop_now - HOUR_MS);
                            st.data.attempts.push(loop_now);
                            st.data.status = "running".into();
                        }
                        self.persist_and_emit();

                        let candidate_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
                        let cand_for_cb = Arc::clone(&candidate_slot);
                        let mgr_for_cb = Arc::clone(self);
                        let before_submit: Box<dyn FnOnce(String) -> Result<(), IcloudError> + Send> =
                            Box::new(move |candidate: String| {
                                if mgr_for_cb.stopping.load(Ordering::SeqCst) {
                                    return Err(IcloudError::new("cancelled", "自动申请已停止"));
                                }
                                let intent_now = mgr_for_cb.now();
                                {
                                    let mut st = mgr_for_cb.state.lock().unwrap();
                                    if automatic && !st.data.parsed_config().enabled {
                                        return Err(IcloudError::new("cancelled", "自动申请已停止"));
                                    }
                                    let prev = st.data.pending_create.clone();
                                    st.data.pending_create = Some(PendingCreateIntent {
                                        email: candidate.clone(),
                                        at: intent_now,
                                        confirmed: false,
                                    });
                                    if let Err(err) = save_account_stored_data(
                                        &mgr_for_cb.repo,
                                        &mgr_for_cb.account_id,
                                        &st.data,
                                        intent_now,
                                    ) {
                                        st.data.pending_create = prev;
                                        return Err(err);
                                    }
                                }
                                *cand_for_cb.lock().unwrap() = Some(candidate);
                                mgr_for_cb.emit_changed();
                                mgr_for_cb.schedule_notify.notify_one();
                                Ok(())
                            });

                        let mut creation_error: Option<IcloudError> = None;
                        match browser.create(loop_stored, before_submit).await {
                            Ok(created_email) => {
                                *candidate_slot.lock().unwrap() = Some(created_email);
                                if let Some(ref mut pc) =
                                    self.state.lock().unwrap().data.pending_create
                                {
                                    pc.confirmed = true;
                                }
                            }
                            Err(err) => {
                                {
                                    let mut st = self.state.lock().unwrap();
                                    remember_cooldown(&mut st.data, &err, self.now());
                                    if err.creation_rejected
                                        && st
                                            .data
                                            .pending_create
                                            .as_ref()
                                            .is_some_and(|p| !p.confirmed)
                                    {
                                        st.data.pending_create = None;
                                    }
                                    record_history(
                                        &mut st.data,
                                        self.now(),
                                        "sync",
                                        "started",
                                        "本次申请未正常完成，正在自动同步列表确认结果",
                                    );
                                }
                                creation_error = Some(err);
                            }
                        }
                        self.persist_and_emit();

                        // 无论成功或异常，仅走列表核对，绝不重发创建！
                        let mut sync_succeeded = false;
                        match self
                            .reconcile_created(&browser, creation_error.as_ref())
                            .await
                        {
                            Ok(fresh) => {
                                list = fresh;
                                sync_succeeded = true;
                            }
                            Err(sync_err) => {
                                {
                                    let mut st = self.state.lock().unwrap();
                                    remember_cooldown(&mut st.data, &sync_err, self.now());
                                }
                                let replace = match creation_error.as_ref() {
                                    None => true,
                                    Some(prev) => {
                                        matches!(sync_err.kind.as_str(), "auth" | "account")
                                            || (matches!(
                                                sync_err.kind.as_str(),
                                                "rate_limit" | "limit"
                                            ) && !matches!(
                                                prev.kind.as_str(),
                                                "auth" | "account"
                                            ))
                                    }
                                };
                                if replace {
                                    creation_error = Some(sync_err);
                                }
                            }
                        }

                        let submitted_email = candidate_slot.lock().unwrap().clone();
                        let found = submitted_email.as_deref().is_some_and(|em| {
                            let st = self.state.lock().unwrap();
                            st.data.pending_create.is_none()
                                && st
                                    .data
                                    .emails
                                    .iter()
                                    .any(|r| r.email.eq_ignore_ascii_case(em))
                        });
                        if found {
                            count += 1;
                            consecutive_unconfirmed = 0;
                            last_email = submitted_email;
                            if let Some(err) = creation_error {
                                if matches!(
                                    err.kind.as_str(),
                                    "rate_limit" | "limit" | "auth" | "account" | "cancelled"
                                ) {
                                    return Err(err);
                                }
                                {
                                    let mut st = self.state.lock().unwrap();
                                    record_history(
                                        &mut st.data,
                                        self.now(),
                                        "reconcile",
                                        "ok",
                                        "已自动同步确认地址创建成功，继续本轮申请",
                                    );
                                }
                            }
                        } else {
                            // 硬终止类错误（限额/鉴权/切号/取消）立即透传；若列表本身已同步成功，顺手移出 pending_create 避免落入 uncertain
                            if let Some(ref err) = creation_error {
                                if matches!(
                                    err.kind.as_str(),
                                    "rate_limit" | "limit" | "auth" | "account" | "cancelled"
                                ) {
                                    if sync_succeeded
                                        && matches!(err.kind.as_str(), "rate_limit" | "limit")
                                    {
                                        let rec_now = self.now();
                                        let mut st = self.state.lock().unwrap();
                                        if let Some(pc) = st.data.pending_create.take() {
                                            st.data.remember_recent_submitted(pc, rec_now);
                                        }
                                    }
                                    return Err(err.clone());
                                }
                            }

                            // 列表同步本身成功且已提交地址仍未出现在云端列表：
                            // 1) 自动申请轮次（方案 A）：移入非阻塞 recent_submitted 待观察列表，不锁 uncertain，
                            //    连续未确认达到上限（2 次）时温和结束本轮，保持正常调度；
                            // 2) 手动单次申请：若 reserve 已明确成功（无 creation_error）同样移入待观察并报错提示，不锁死调度；
                            //    若为 502/断流等未确认错误则保留 durable intent 供后续仅核对收敛。
                            if sync_succeeded {
                                if let Some(ref em) = submitted_email {
                                    let diag_suffix = match browser.last_reserve_summary() {
                                        Some(s) => format!("（{s}）"),
                                        None => String::new(),
                                    };
                                    if automatic {
                                        consecutive_unconfirmed += 1;
                                        unconfirmed_total += 1;
                                        let rec_now = self.now();
                                        let hit_cap = consecutive_unconfirmed
                                            >= MAX_CONSECUTIVE_UNCONFIRMED_CREATES;
                                        {
                                            let mut st = self.state.lock().unwrap();
                                            let intent = st.data.pending_create.take().unwrap_or(
                                                PendingCreateIntent {
                                                    email: em.clone(),
                                                    at: rec_now,
                                                    confirmed: creation_error.is_none(),
                                                },
                                            );
                                            st.data.remember_recent_submitted(intent, rec_now);
                                            let msg = if hit_cap {
                                                format!(
                                                    "连续 {consecutive_unconfirmed} 次提交未在云端列表确认（最近：{em}{diag_suffix}），已记入待观察并结束本轮，自动申请将按计划继续"
                                                )
                                            } else {
                                                format!(
                                                    "地址 {em} 提交后经同步未在云端出现{diag_suffix}，已记入待观察并继续本轮申请"
                                                )
                                            };
                                            record_history(
                                                &mut st.data,
                                                rec_now,
                                                "reconcile",
                                                "uncertain",
                                                &msg,
                                            );
                                        }
                                        self.persist_and_emit();
                                        if hit_cap {
                                            break;
                                        }
                                        continue;
                                    } else if creation_error.is_none() {
                                        let rec_now = self.now();
                                        {
                                            let mut st = self.state.lock().unwrap();
                                            let intent = st.data.pending_create.take().unwrap_or(
                                                PendingCreateIntent {
                                                    email: em.clone(),
                                                    at: rec_now,
                                                    confirmed: true,
                                                },
                                            );
                                            st.data.remember_recent_submitted(intent, rec_now);
                                        }
                                        return Err(IcloudError::new(
                                            "service",
                                            format!(
                                                "提交已返回成功，但连续同步后云端未找到 {em}{diag_suffix}，已记入待观察列表"
                                            ),
                                        ));
                                    }
                                }
                            }

                            if let Some(err) = creation_error {
                                return Err(err);
                            }
                            return Err(IcloudError::new(
                                "uncertain",
                                "创建后尚未在列表中确认，请稍后同步核对",
                            ));
                        }

                        {
                            let mut st = self.state.lock().unwrap();
                            st.data.failures = 0;
                            st.data.cooldown_until = None;
                            if automatic && loop_cfg.mode != "single" {
                                let suffix = if target == usize::MAX {
                                    String::new()
                                } else {
                                    format!(" / {target}")
                                };
                                record_history(
                                    &mut st.data,
                                    self.now(),
                                    "round",
                                    "ok",
                                    &format!("本轮已申请 {count}{suffix} 个邮箱"),
                                );
                            }
                        }
                        self.persist_and_emit();
                    }
                    Ok(())
                }
                .await;

                let _ = (&stored_cfg, &cfg);

                if let Err(err) = loop_res {
                    let has_pending = self.state.lock().unwrap().data.pending_create.is_some();
                    if automatic
                        && matches!(err.kind.as_str(), "rate_limit" | "limit")
                        && !has_pending
                    {
                        self.record_failure("create", &err);
                        let now_end = self.now();
                        let global_end = self.current_global_config();
                        {
                            let mut st = self.state.lock().unwrap();
                            let cur_cfg = st.data.effective_config(&global_end);
                            let hit_cap = is_email_cap_reached(&st.data.emails, cur_cfg.max_email_count);
                            let unconf_note = if unconfirmed_total > 0 {
                                format!("（另有 {unconfirmed_total} 次提交未在云端确认，已记入待观察）")
                            } else {
                                String::new()
                            };
                            if hit_cap {
                                let cur_cloud = count_cloud_emails(&st.data.emails);
                                let cap = cur_cfg.max_email_count.unwrap_or(0);
                                st.data.status = "cap_reached".into();
                                st.data.next_run_at = None;
                                record_history(
                                    &mut st.data,
                                    now_end,
                                    "round",
                                    "ok",
                                    &format!(
                                        "本轮已申请 {count} 个邮箱{unconf_note}，当前已达单账号邮箱上限（{cur_cloud} / {cap}），自动申请已暂停"
                                    ),
                                );
                            } else {
                                let suffix = if cur_cfg.enabled {
                                    "，冷却后自动继续"
                                } else {
                                    "，自动申请已停止"
                                };
                                record_history(
                                    &mut st.data,
                                    now_end,
                                    "round",
                                    "cooldown",
                                    &format!("本轮已申请 {count} 个邮箱{unconf_note}，已达到申请限额{suffix}"),
                                );
                            }
                        }
                        return Ok(json!({
                            "ok": true,
                            "count": count,
                            "limited": true,
                            "unconfirmed": unconfirmed_total,
                        }));
                    }
                    return Err(err);
                }

                let now_end = self.now();
                let global_end = self.current_global_config();
                let cap_reached_now;
                {
                    let mut st = self.state.lock().unwrap();
                    let cur_cfg = st.data.effective_config(&global_end);
                    let cur_cloud = count_cloud_emails(&st.data.emails);
                    cap_reached_now = is_email_cap_reached(&st.data.emails, cur_cfg.max_email_count);
                    st.data.status = if cap_reached_now {
                        "cap_reached".into()
                    } else {
                        "idle".into()
                    };
                    st.data.failures = 0;
                    st.data.cooldown_until = None;
                    st.data.next_run_at = if !cap_reached_now && cur_cfg.enabled {
                        Some(now_end + i64::from(cur_cfg.interval_minutes) * 60_000)
                    } else {
                        None
                    };
                    let unconf_note = if unconfirmed_total > 0 {
                        format!("（另有 {unconfirmed_total} 次提交未在云端确认，已记入待观察）")
                    } else {
                        String::new()
                    };
                    if cap_reached_now {
                        let cap = cur_cfg.max_email_count.unwrap_or(0);
                        let suffix = if cur_cfg.enabled {
                            "，自动申请已暂停，删除邮箱回落后自动恢复"
                        } else {
                            ""
                        };
                        let action = if automatic { "round" } else { "create" };
                        record_history(
                            &mut st.data,
                            now_end,
                            action,
                            "ok",
                            &format!(
                                "已申请 {count} 个邮箱{unconf_note}，当前已达单账号邮箱上限（{cur_cloud} / {cap}）{suffix}"
                            ),
                        );
                    } else if automatic && (cur_cfg.mode != "single" || unconfirmed_total > 0) {
                        let suffix = if cur_cfg.enabled {
                            ""
                        } else {
                            "，自动申请已停止"
                        };
                        record_history(
                            &mut st.data,
                            now_end,
                            "round",
                            "ok",
                            &format!("本轮结束，已申请 {count} 个邮箱{unconf_note}{suffix}"),
                        );
                    }
                }
                Ok(json!({
                    "ok": true,
                    "email": last_email,
                    "count": count,
                    "capReached": cap_reached_now,
                    "unconfirmed": unconfirmed_total,
                }))
            }
            .await;

            if owned {
                let _ = self.close_browser(&browser).await;
            }
            work
        }
        .await;

        // 先落盘失败，再按最终状态（含浏览器关闭后的时间）收敛排期/冷却
        if let Err(ref err) = res {
            if !self.stopping.load(Ordering::SeqCst) {
                self.record_failure("create", err);
            }
        }
        {
            let now_done = self.now();
            let global_done = self.current_global_config();
            let mut st = self.state.lock().unwrap();
            if !deferred && !has_pending_reconcile(&st.data) {
                let cfg = st.data.effective_config(&global_done);
                if is_email_cap_reached(&st.data.emails, cfg.max_email_count) {
                    if !is_needs_login(&st.data) && st.data.status != "paused" {
                        st.data.status = "cap_reached".into();
                    }
                    st.data.next_run_at = None;
                } else if immediate && count == 0 {
                    st.data.cooldown_until = prev_cooldown;
                    st.data.attempts = prev_attempts;
                    st.data.next_run_at = if can_auto_schedule(&st.data, &cfg) {
                        prev_next_run
                            .filter(|&t| t > now_done)
                            .or_else(|| Some(compute_next_schedule_at(&st.data, &cfg, now_done)))
                    } else {
                        None
                    };
                    if st.data.status == "cooldown"
                        && st.data.cooldown_until.unwrap_or(0) <= now_done
                    {
                        st.data.status = "idle".into();
                    }
                    if can_auto_schedule(&st.data, &cfg) {
                        record_history(
                            &mut st.data,
                            now_done,
                            "round",
                            "unchanged",
                            "本轮未成功申请邮箱，保留原冷却和下次自动申请时间",
                        );
                    }
                } else if can_auto_schedule(&st.data, &cfg) {
                    st.data.next_run_at = Some(
                        st.data
                            .next_run_at
                            .unwrap_or(0)
                            .max(st.data.cooldown_until.unwrap_or(0))
                            .max(now_done + i64::from(cfg.interval_minutes) * 60_000),
                    );
                } else {
                    st.data.next_run_at = None;
                }
            }
        }

        drop(_guard);
        if !self.stopping.load(Ordering::SeqCst) {
            self.persist_and_emit();
        } else {
            self.save_only();
        }
        res.map_err(CoreError::from)
    }

    async fn reconcile_created(
        &self,
        browser: &Arc<dyn IcloudBrowserDriver>,
        creation_error: Option<&IcloudError>,
    ) -> Result<IcloudListSnapshot, IcloudError> {
        let max_attempts = if creation_error.is_some_and(|e| {
            matches!(
                e.kind.as_str(),
                "auth" | "account" | "rate_limit" | "limit" | "cancelled"
            )
        }) {
            1usize
        } else {
            3usize
        };

        let mut attempt = 1usize;
        loop {
            match browser.sync().await {
                Ok(list) => {
                    self.accept_list(&list)?;
                    let still_pending = self.state.lock().unwrap().data.pending_create.is_some();
                    if !still_pending
                        || attempt >= max_attempts
                        || self.stopping.load(Ordering::SeqCst)
                    {
                        return Ok(list);
                    }
                }
                Err(err) => {
                    let still_pending = self.state.lock().unwrap().data.pending_create.is_some();
                    if !still_pending
                        || attempt >= max_attempts
                        || self.stopping.load(Ordering::SeqCst)
                        || !matches!(err.kind.as_str(), "format" | "service" | "timeout")
                    {
                        return Err(err);
                    }
                }
            }
            {
                let mut st = self.state.lock().unwrap();
                record_history(
                    &mut st.data,
                    self.now(),
                    "sync",
                    "retry",
                    &format!(
                        "尚未确认刚提交的地址，正在自动重试同步（{attempt} / {}），不会重复创建",
                        max_attempts - 1
                    ),
                );
            }
            self.persist_and_emit();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = self.cancel.cancelled() => {
                    return Err(IcloudError::new("cancelled", "iCloud 操作已停止"));
                }
            }
            if self.stopping.load(Ordering::SeqCst) {
                return Err(IcloudError::new("cancelled", "iCloud 操作已停止"));
            }
            attempt += 1;
        }
    }

    /// 在批量删除上下文中同步权威列表并收敛待核对标记（原子落盘、失败回滚，不退出 `deleting` 状态）。
    async fn sync_and_reconcile_during_delete(
        self: &Arc<Self>,
        browser: &Arc<dyn IcloudBrowserDriver>,
        record_start_count: Option<usize>,
    ) -> Result<IcloudListSnapshot, IcloudError> {
        struct SyncFlagGuard(Arc<AtomicBool>);
        impl Drop for SyncFlagGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        self.sync_in_progress.store(true, Ordering::SeqCst);
        let _sync_flag = SyncFlagGuard(Arc::clone(&self.sync_in_progress));
        let mut list = browser.sync().await?;
        drop(_sync_flag);

        let now = self.now();
        let global = self.current_global_config();
        {
            let mut st = self.state.lock().unwrap();
            let prev_snapshot = st.data.clone();
            if let Err(err) = Self::apply_list_to_data(&mut st.data, &list, &global, now, true) {
                st.data = prev_snapshot;
                return Err(err);
            }
            st.data.filter_out_recent_deleted(&mut list.emails);
            reconcile_pending_after_sync(&mut st.data, list.emails.len(), &global, now);
            st.data.status = "deleting".into();
            if let Some(total_count) = record_start_count {
                record_history(
                    &mut st.data,
                    now,
                    "delete",
                    "started",
                    &format!("开始删除 {total_count} 个邮箱"),
                );
            }
            if let Err(err) = save_account_stored_data(&self.repo, &self.account_id, &st.data, now)
            {
                st.data = prev_snapshot;
                return Err(err);
            }
        }
        Ok(list)
    }

    /// 删除出错后同步核对；若托管无头浏览器因崩溃/断连导致同步失败，尝试自动重建一次浏览器继续核对。
    async fn reconcile_browser_after_delete_error(
        self: &Arc<Self>,
        browser: &mut Arc<dyn IcloudBrowserDriver>,
        owned: &mut bool,
        operation_id: Option<String>,
        cancel_flag: &AtomicBool,
    ) -> Result<IcloudListSnapshot, IcloudError> {
        match self.sync_and_reconcile_during_delete(browser, None).await {
            Ok(fresh) => Ok(fresh),
            Err(sync_err) => {
                let explicit_stop = self.stopping.load(Ordering::SeqCst)
                    || self.cancel.is_cancelled()
                    || cancel_flag.load(Ordering::SeqCst);
                if !*owned || explicit_stop || is_fatal_account_delete_error(&sync_err, false) {
                    return Err(sync_err);
                }
                let _ = self.close_browser(browser).await;
                if self.stopping.load(Ordering::SeqCst)
                    || (cancel_flag.load(Ordering::SeqCst)
                        && self.state.lock().unwrap().data.pending_delete.is_none())
                {
                    return Err(IcloudError::new("cancelled", "批量删除已停止"));
                }
                let (fresh_browser, fresh_owned) = self.acquire_browser(operation_id).await?;
                *browser = fresh_browser;
                *owned = fresh_owned;
                if self.stopping.load(Ordering::SeqCst)
                    || (cancel_flag.load(Ordering::SeqCst)
                        && self.state.lock().unwrap().data.pending_delete.is_none())
                {
                    return Err(IcloudError::new("cancelled", "批量删除已停止"));
                }
                self.sync_and_reconcile_during_delete(browser, None).await
            }
        }
    }

    /// 单账号批量删除入口（独立调用时自动校验并上报终态进度）。
    pub async fn delete(
        self: &Arc<Self>,
        emails: &[String],
        operation_id: Option<String>,
        on_progress: Option<DeleteProgressFn>,
    ) -> Result<Value, CoreError> {
        let addresses = validate_delete_emails(emails)?;
        let total = addresses.len();
        let display_name = self.display_name();
        let account_id = self.account_id.clone();

        let standalone_resolved = Arc::new(Mutex::new((
            0usize,
            0usize,
            0usize,
            HashSet::<String>::with_capacity(total),
            Vec::<String>::new(),
        )));
        let standalone_cb = on_progress.clone();
        let resolved_for_evt = Arc::clone(&standalone_resolved);
        let on_event: Option<WorkerDeleteEventFn> = Some(Arc::new(move |evt: WorkerDeleteEvent| {
            {
                let mut tracker = resolved_for_evt.lock().unwrap();
                match &evt {
                    WorkerDeleteEvent::ItemResolved {
                        email,
                        local_count,
                        local_skipped,
                        local_failed,
                        ..
                    } => {
                        tracker.0 = *local_count;
                        tracker.1 = *local_skipped;
                        tracker.2 = *local_failed;
                        tracker.3.insert(email.clone());
                    }
                    WorkerDeleteEvent::ItemFailed {
                        email,
                        local_count,
                        local_skipped,
                        local_failed,
                        ..
                    } => {
                        tracker.0 = *local_count;
                        tracker.1 = *local_skipped;
                        tracker.2 = *local_failed;
                        if !tracker.4.contains(email) {
                            tracker.4.push(email.clone());
                        }
                    }
                    _ => {}
                }
            }
            let Some(ref cb) = standalone_cb else {
                return;
            };
            let should_throttle = total > LARGE_BATCH_THRESHOLD;
            match evt {
                WorkerDeleteEvent::Syncing {
                    account_id,
                    display_name,
                    total,
                } => {
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "syncing".into(),
                        progress: 0.0,
                        message: format!(
                            "正在同步账号「{}」列表，准备删除 {} 个邮箱",
                            display_name, total
                        ),
                        result: json!({
                            "total": total,
                            "processed": 0,
                            "count": 0,
                            "skipped": 0,
                            "failed": 0,
                            "remainingCount": total,
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "currentEmail": Value::Null,
                        }),
                        blocks_update: None,
                    });
                }
                WorkerDeleteEvent::Started {
                    account_id,
                    display_name,
                    total,
                } => {
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "deleting".into(),
                        progress: 0.0,
                        message: format!("开始在账号「{}」中删除 {} 个邮箱", display_name, total),
                        result: json!({
                            "total": total,
                            "processed": 0,
                            "count": 0,
                            "skipped": 0,
                            "failed": 0,
                            "remainingCount": total,
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "currentEmail": Value::Null,
                        }),
                        blocks_update: None,
                    });
                }
                WorkerDeleteEvent::ItemStarted {
                    account_id,
                    display_name,
                    email,
                    local_total,
                    local_processed,
                    local_count,
                    local_skipped,
                    local_failed,
                } => {
                    let attempted = local_processed + local_failed;
                    if should_throttle && attempted > 0 && attempted < local_total {
                        return;
                    }
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "deleting".into(),
                        progress: if local_total == 0 {
                            0.0
                        } else {
                            (attempted as f64 / local_total as f64).min(1.0)
                        },
                        message: format!(
                            "正在删除 {} / {}（{}）：{}（已删 {}，跳过 {}）",
                            (attempted + 1).min(local_total),
                            local_total,
                            display_name,
                            email,
                            local_count,
                            local_skipped
                        ),
                        result: json!({
                            "total": local_total,
                            "processed": local_processed,
                            "count": local_count,
                            "skipped": local_skipped,
                            "failed": local_failed,
                            "remainingCount": local_total.saturating_sub(local_processed),
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "currentEmail": email,
                        }),
                        blocks_update: None,
                    });
                }
                WorkerDeleteEvent::ItemResolved {
                    account_id,
                    display_name,
                    local_total,
                    local_processed,
                    local_count,
                    local_skipped,
                    local_failed,
                    ..
                } => {
                    let attempted = local_processed + local_failed;
                    if should_throttle && attempted % 20 != 0 && attempted < local_total {
                        return;
                    }
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "deleting".into(),
                        progress: if local_total == 0 {
                            0.0
                        } else {
                            (attempted as f64 / local_total as f64).min(1.0)
                        },
                        message: format!(
                            "已处理 {} / {}（{}：已删 {}，跳过 {}）",
                            local_processed, local_total, display_name, local_count, local_skipped
                        ),
                        result: json!({
                            "total": local_total,
                            "processed": local_processed,
                            "count": local_count,
                            "skipped": local_skipped,
                            "failed": local_failed,
                            "remainingCount": local_total.saturating_sub(local_processed),
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "currentEmail": Value::Null,
                        }),
                        blocks_update: None,
                    });
                }
                WorkerDeleteEvent::ItemFailed {
                    account_id,
                    display_name,
                    email,
                    reason,
                    local_total,
                    local_processed,
                    local_count,
                    local_skipped,
                    local_failed,
                } => {
                    let attempted = local_processed + local_failed;
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "deleting".into(),
                        progress: if local_total == 0 {
                            0.0
                        } else {
                            (attempted as f64 / local_total as f64).min(1.0)
                        },
                        message: format!(
                            "删除失败已跳过（{}）：{}（{}）",
                            display_name, email, reason
                        ),
                        result: json!({
                            "total": local_total,
                            "processed": local_processed,
                            "count": local_count,
                            "skipped": local_skipped,
                            "failed": local_failed,
                            "remainingCount": local_total.saturating_sub(local_processed),
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "currentEmail": Value::Null,
                        }),
                        blocks_update: None,
                    });
                }
                WorkerDeleteEvent::CooldownWaiting {
                    account_id,
                    display_name,
                    retry_at,
                    reason,
                    local_total,
                    local_processed,
                    local_count,
                    local_skipped,
                    local_failed,
                } => {
                    let attempted = local_processed + local_failed;
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "cooldown".into(),
                        progress: if local_total == 0 {
                            0.0
                        } else {
                            (attempted as f64 / local_total as f64).min(1.0)
                        },
                        message: format!(
                            "账号「{}」触发限流，已进入冷却等待自动继续（{}）",
                            display_name, reason
                        ),
                        result: json!({
                            "total": local_total,
                            "processed": local_processed,
                            "count": local_count,
                            "skipped": local_skipped,
                            "failed": local_failed,
                            "remainingCount": local_total.saturating_sub(local_processed),
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "currentEmail": Value::Null,
                            "retryAt": retry_at,
                        }),
                        blocks_update: None,
                    });
                }
            }
        }) as WorkerDeleteEventFn);

        let outcome = match self
            .delete_batch_for_multi(
                &addresses,
                operation_id,
                WorkerDeleteBatchContext {
                    cancel_flag: Arc::new(AtomicBool::new(false)),
                    cancel_notify: Arc::new(Notify::new()),
                    slot_semaphore: None,
                    initial_permit: None,
                    on_event,
                    on_standalone_progress: on_progress.clone(),
                },
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                if let Some(ref cb) = on_progress {
                    let (cnt, skp, _fld, resolved_set, failed_list) =
                        standalone_resolved.lock().unwrap().clone();
                    let proc_cnt = cnt + skp;
                    let remaining_emails: Vec<String> = addresses
                        .iter()
                        .filter(|e| !resolved_set.contains(e.as_str()))
                        .cloned()
                        .collect();
                    cb(IcloudDeleteProgress {
                        state: None,
                        stage: "failed".into(),
                        progress: if total > 0 {
                            proc_cnt as f64 / total as f64
                        } else {
                            0.0
                        },
                        message: err.message.clone(),
                        result: json!({
                            "ok": false,
                            "count": cnt,
                            "skipped": skp,
                            "failed": remaining_emails.len(),
                            "total": total,
                            "processed": proc_cnt,
                            "currentAccountId": account_id,
                            "currentAccountName": display_name,
                            "remainingEmails": remaining_emails,
                            "failedEmails": failed_list,
                        }),
                        blocks_update: Some(false),
                    });
                }
                return Err(err);
            }
        };

        if outcome.cancelled {
            let payload = json!({
                "ok": false,
                "cancelled": true,
                "count": outcome.count,
                "skipped": outcome.skipped,
                "failed": outcome.failed,
                "total": total,
                "processed": outcome.processed,
                "currentAccountId": account_id,
                "currentAccountName": display_name,
                "remainingEmails": outcome.remaining_emails,
                "failedEmails": outcome.failed_emails,
            });
            if let Some(ref cb) = on_progress {
                cb(IcloudDeleteProgress {
                    state: Some("cancelled".into()),
                    stage: "cancelled".into(),
                    progress: if total > 0 {
                        outcome.processed as f64 / total as f64
                    } else {
                        0.0
                    },
                    message: format!(
                        "已停止批量删除：已删除 {} 个，跳过 {} 个，剩余 {} 个未处理",
                        outcome.count,
                        outcome.skipped,
                        outcome.remaining_emails.len()
                    ),
                    result: payload.clone(),
                    blocks_update: Some(false),
                });
            }
            return Ok(payload);
        }

        if !outcome.remaining_emails.is_empty() || outcome.account_error.is_some() {
            let reason = outcome.account_error.clone().unwrap_or_else(|| {
                format!(
                    "部分邮箱删除失败：已删除 {} 个，跳过 {} 个，失败 {} 个",
                    outcome.count,
                    outcome.skipped,
                    outcome.remaining_emails.len()
                )
            });
            let payload = json!({
                "ok": false,
                "count": outcome.count,
                "skipped": outcome.skipped,
                "failed": outcome.remaining_emails.len(),
                "total": total,
                "processed": outcome.processed,
                "currentAccountId": account_id,
                "currentAccountName": display_name,
                "remainingEmails": outcome.remaining_emails,
                "failedEmails": outcome.failed_emails,
            });
            if let Some(ref cb) = on_progress {
                cb(IcloudDeleteProgress {
                    state: None,
                    stage: "failed".into(),
                    progress: if total > 0 {
                        outcome.processed as f64 / total as f64
                    } else {
                        0.0
                    },
                    message: reason.clone(),
                    result: payload,
                    blocks_update: Some(false),
                });
            }
            return Err(CoreError::internal(reason));
        }

        let payload = json!({
            "ok": true,
            "count": outcome.count,
            "skipped": outcome.skipped,
            "failed": 0,
            "total": total,
            "processed": outcome.processed,
            "currentAccountId": account_id,
            "currentAccountName": display_name,
            "remainingEmails": [],
            "failedEmails": [],
        });
        if let Some(ref cb) = on_progress {
            cb(IcloudDeleteProgress {
                state: None,
                stage: "complete".into(),
                progress: 1.0,
                message: format!(
                    "删除完成：已删除 {} 个，跳过 {} 个（本地和云端均未找到）",
                    outcome.count, outcome.skipped
                ),
                result: payload.clone(),
                blocks_update: None,
            });
        }
        Ok(payload)
    }

    async fn delete_batch_for_multi(
        self: &Arc<Self>,
        addresses: &[String],
        operation_id: Option<String>,
        ctx: WorkerDeleteBatchContext,
    ) -> Result<WorkerDeleteBatchOutcome, CoreError> {
        let _guard = self.begin_exclusive("delete")?;
        struct DeleteFlagGuard(Arc<AtomicBool>);
        impl Drop for DeleteFlagGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        self.delete_in_progress.store(true, Ordering::SeqCst);
        let _delete_flag = DeleteFlagGuard(Arc::clone(&self.delete_in_progress));
        let display_name = self.display_name();
        let account_id = self.account_id.clone();

        let emit_event = |evt: WorkerDeleteEvent| {
            if let Some(ref cb) = ctx.on_event {
                cb(evt);
            }
        };

        let res: Result<WorkerDeleteBatchOutcome, IcloudError> = async {
            {
                let mut st = self.state.lock().unwrap();
                st.active_delete = Some(ActiveDeleteSession {
                    cancel_flag: Arc::clone(&ctx.cancel_flag),
                    cancel_notify: Arc::clone(&ctx.cancel_notify),
                    cancel_requested: ctx.cancel_flag.load(Ordering::SeqCst),
                    total: addresses.len(),
                    processed: 0,
                    count: 0,
                    skipped: 0,
                    failed: 0,
                    current_email: None,
                    all_emails: addresses.to_vec(),
                    resolved_emails: HashSet::with_capacity(addresses.len()),
                    on_progress: ctx.on_standalone_progress.clone(),
                });
            }

            let is_cancel_requested = || {
                ctx.cancel_flag.load(Ordering::SeqCst)
                    || self
                        .state
                        .lock()
                        .unwrap()
                        .active_delete
                        .as_ref()
                        .is_some_and(|s| s.cancel_requested)
            };

            let finalize_pre_loop_cancel = || -> WorkerDeleteBatchOutcome {
                let cancel_msg = format!(
                    "已停止批量删除：本账号已删除 0 个，跳过 0 个，剩余 {} 个未处理",
                    addresses.len()
                );
                let now = self.now();
                let global = self.current_global_config();
                {
                    let mut st = self.state.lock().unwrap();
                    let cfg = st.data.effective_config(&global);
                    st.data.status = resolve_resting_status(&st.data, &cfg, now);
                    if can_auto_schedule(&st.data, &cfg) && st.data.next_run_at.is_none() {
                        st.data.next_run_at = Some(compute_next_schedule_at(&st.data, &cfg, now));
                    } else if !can_auto_schedule(&st.data, &cfg)
                        && !can_auto_reconcile(&st.data, &cfg)
                    {
                        st.data.next_run_at = None;
                    }
                    st.data.failures = 0;
                    record_history(&mut st.data, now, "delete", "cancelled", &cancel_msg);
                }
                self.persist_and_emit();
                WorkerDeleteBatchOutcome {
                    count: 0,
                    skipped: 0,
                    failed: 0,
                    processed: 0,
                    cancelled: true,
                    failed_emails: Vec::new(),
                    remaining_emails: addresses.to_vec(),
                    account_error: None,
                }
            };

            if self.stopping.load(Ordering::SeqCst) {
                return Err(IcloudError::new("cancelled", "批量删除已停止"));
            }
            if is_cancel_requested() {
                return Ok(finalize_pre_loop_cancel());
            }

            let mut active_permit = ctx.initial_permit;
            let mut browser_opt: Option<Arc<dyn IcloudBrowserDriver>> = None;
            let mut owned = false;

            let work: Result<WorkerDeleteBatchOutcome, IcloudError> = async {
                let mut count = 0usize;
                let mut skipped = 0usize;
                let mut failed = 0usize;
                let mut processed = 0usize;
                let mut failed_emails: Vec<String> = Vec::new();
                let mut resolved_set: HashSet<String> = HashSet::with_capacity(addresses.len());
                let mut consecutive_failures = 0usize;
                let mut deletes_since_sync = 0usize;
                let mut deletes_since_cooldown = 0usize;
                let mut zero_progress_cooldowns = 0usize;
                let mut dirty_local_writes = 0usize;
                let mut last_emit_at = Instant::now();
                let mut account_aborted_reason: Option<String> = None;

                // 冷却等待并自动续跑：释放浏览器本地句柄（托管无头实例直接关闭）与跨账号并发许可，可被取消/排空秒级唤醒；
                // 返回 true 表示冷却结束并已重新获得并发许可；返回 false 表示用户取消；排空或触发零进展熔断直接提前返回 Err。
                macro_rules! wait_cooldown_and_resume {
                    ($limit_err:expr, $remaining_hint:expr) => {{
                        let err_ref: &IcloudError = &$limit_err;
                        if deletes_since_cooldown > 0 {
                            zero_progress_cooldowns = 0;
                            deletes_since_cooldown = 0;
                        } else {
                            zero_progress_cooldowns += 1;
                            if zero_progress_cooldowns > DELETE_MAX_ZERO_PROGRESS_COOLDOWNS {
                                return Err($limit_err);
                            }
                        }

                        let cd_now = self.now();
                        let wait_until = err_ref
                            .retry_at
                            .unwrap_or(cd_now + HOUR_MS)
                            .max(cd_now + 10);
                        let raw_wait_ms =
                            (wait_until - cd_now).clamp(10, DELETE_MAX_SINGLE_COOLDOWN_MS);
                        let sleep_ms = if raw_wait_ms >= 60_000 {
                            raw_wait_ms.saturating_add(DELETE_LONG_COOLDOWN_BUFFER_MS)
                        } else {
                            raw_wait_ms
                        };
                        let retry_at_iso = ms_to_iso(Some(wait_until));

                        // 关闭托管无头浏览器释放 Chrome 槽位与内存；若为手动窗口仅释本地引用，唤醒后按需重取
                        if let Some(b) = browser_opt.take() {
                            if owned {
                                let _ = self.close_browser(&b).await;
                            }
                        }
                        owned = false;
                        active_permit = None;

                        {
                            let mut st = self.state.lock().unwrap();
                            if err_ref.delete_rejected {
                                st.data.pending_delete = None;
                            }
                            remember_cooldown(&mut st.data, err_ref, cd_now);
                            st.data.cooldown_until =
                                Some(st.data.cooldown_until.unwrap_or(0).max(wait_until));
                            st.data.status = "cooldown".into();
                            let msg = format!(
                                "批量删除触发限流，已暂停并将在冷却结束后自动继续删除剩余 {} 个邮箱（{}）",
                                $remaining_hint, err_ref.message
                            );
                            record_history(&mut st.data, cd_now, "delete", "cooldown", &msg);
                            save_account_stored_data(
                                &self.repo,
                                &self.account_id,
                                &st.data,
                                cd_now,
                            )?;
                        }
                        dirty_local_writes = 0;
                        self.emit_changed();
                        emit_event(WorkerDeleteEvent::CooldownWaiting {
                            account_id: account_id.clone(),
                            display_name: display_name.clone(),
                            retry_at: retry_at_iso,
                            reason: err_ref.message.clone(),
                            local_total: addresses.len(),
                            local_processed: processed,
                            local_count: count,
                            local_skipped: skipped,
                            local_failed: failed,
                        });

                        let mut resumed = match wait_for_delete_cooldown(
                            Duration::from_millis(sleep_ms as u64),
                            &self.stopping,
                            &self.cancel,
                            &ctx.cancel_flag,
                            &ctx.cancel_notify,
                        )
                        .await
                        {
                            Ok(()) => true,
                            Err("draining") => {
                                return Err(IcloudError::new("cancelled", "批量删除已停止"));
                            }
                            Err(_) => false,
                        };

                        // 冷却结束，重新申请跨账号并发许可（同样可随时被取消）
                        if resumed {
                            if let Some(ref sem) = ctx.slot_semaphore {
                                match acquire_delete_slot_permit(
                                    sem,
                                    &self.stopping,
                                    &self.cancel,
                                    &ctx.cancel_flag,
                                    &ctx.cancel_notify,
                                )
                                .await
                                {
                                    Ok(permit) => {
                                        active_permit = Some(permit);
                                    }
                                    Err("draining") => {
                                        return Err(IcloudError::new(
                                            "cancelled",
                                            "批量删除已停止",
                                        ));
                                    }
                                    Err(_) => {
                                        resumed = false;
                                    }
                                }
                            }
                        }

                        if resumed {
                            {
                                let mut st = self.state.lock().unwrap();
                                if st.data.cooldown_until.is_some_and(|c| c <= wait_until) {
                                    st.data.cooldown_until = None;
                                }
                                st.data.status = "deleting".into();
                                let resume_now = self.now();
                                record_history(
                                    &mut st.data,
                                    resume_now,
                                    "delete",
                                    "resumed",
                                    &format!(
                                        "冷却结束，自动继续删除剩余 {} 个邮箱",
                                        $remaining_hint
                                    ),
                                );
                                save_account_stored_data(
                                    &self.repo,
                                    &self.account_id,
                                    &st.data,
                                    resume_now,
                                )?;
                            }
                            self.emit_changed();
                            emit_event(WorkerDeleteEvent::Syncing {
                                account_id: account_id.clone(),
                                display_name: display_name.clone(),
                                total: addresses.len(),
                            });
                        }
                        resumed
                    }};
                }

                // 冷却后重建浏览器并同步权威列表；若同步再次命中限流则走零进展熔断循环，取消返回 None
                macro_rules! sync_after_cooldown_resume {
                    ($initial_limit_err:expr, $rem_hint:expr) => {{
                        let mut pending_err = $initial_limit_err;
                        let mut synced_list: Option<IcloudListSnapshot> = None;
                        loop {
                            if !wait_cooldown_and_resume!(pending_err, $rem_hint) {
                                break;
                            }
                            if self.stopping.load(Ordering::SeqCst) {
                                return Err(IcloudError::new("cancelled", "批量删除已停止"));
                            }
                            if is_cancel_requested() {
                                break;
                            }
                            if browser_opt.is_none() {
                                let (b, o) = self.acquire_browser(operation_id.clone()).await?;
                                browser_opt = Some(b);
                                owned = o;
                            }
                            if self.stopping.load(Ordering::SeqCst) {
                                return Err(IcloudError::new("cancelled", "批量删除已停止"));
                            }
                            if is_cancel_requested() {
                                break;
                            }
                            match self
                                .sync_and_reconcile_during_delete(
                                    browser_opt.as_ref().unwrap(),
                                    None,
                                )
                                .await
                            {
                                Ok(fresh) => {
                                    self.emit_changed();
                                    synced_list = Some(fresh);
                                    break;
                                }
                                Err(next_err)
                                    if matches!(next_err.kind.as_str(), "limit" | "rate_limit") =>
                                {
                                    pending_err = next_err;
                                    continue;
                                }
                                Err(next_err) => {
                                    if !self.stopping.load(Ordering::SeqCst)
                                        && is_cancel_requested()
                                        && next_err.kind == "cancelled"
                                    {
                                        break;
                                    }
                                    return Err(next_err);
                                }
                            }
                        }
                        synced_list
                    }};
                }

                // 启动首检同步（若首次即遇限流，支持按冷却自动等待重试）
                let mut list: Option<IcloudListSnapshot> = None;
                let mut cancelled_before_loop = false;
                loop {
                    if self.stopping.load(Ordering::SeqCst) {
                        return Err(IcloudError::new("cancelled", "批量删除已停止"));
                    }
                    if is_cancel_requested() {
                        cancelled_before_loop = true;
                        break;
                    }
                    emit_event(WorkerDeleteEvent::Syncing {
                        account_id: account_id.clone(),
                        display_name: display_name.clone(),
                        total: addresses.len(),
                    });
                    if browser_opt.is_none() {
                        let (b, o) = self.acquire_browser(operation_id.clone()).await?;
                        browser_opt = Some(b);
                        owned = o;
                    }
                    if self.stopping.load(Ordering::SeqCst) {
                        return Err(IcloudError::new("cancelled", "批量删除已停止"));
                    }
                    if is_cancel_requested() {
                        cancelled_before_loop = true;
                        break;
                    }
                    let b_ref = browser_opt.as_ref().unwrap();
                    match self
                        .sync_and_reconcile_during_delete(b_ref, Some(addresses.len()))
                        .await
                    {
                        Ok(synced) => {
                            self.emit_changed();
                            list = Some(synced);
                            break;
                        }
                        Err(sync_err) if matches!(sync_err.kind.as_str(), "limit" | "rate_limit") => {
                            if !wait_cooldown_and_resume!(sync_err, addresses.len()) {
                                cancelled_before_loop = true;
                                break;
                            }
                            continue;
                        }
                        Err(sync_err) => return Err(sync_err),
                    }
                }

                if cancelled_before_loop || is_cancel_requested() {
                    return Ok(finalize_pre_loop_cancel());
                }
                let mut list = list.expect("list initialized when not cancelled");

                emit_event(WorkerDeleteEvent::Started {
                    account_id: account_id.clone(),
                    display_name: display_name.clone(),
                    total: addresses.len(),
                });

                let maybe_emit_changed = |last_emit: &mut Instant| {
                    if last_emit.elapsed() >= DELETE_EMIT_MIN_INTERVAL {
                        self.emit_changed();
                        *last_emit = Instant::now();
                    }
                };

                let update_active_session = |cur_processed: usize,
                                             cur_count: usize,
                                             cur_skipped: usize,
                                             cur_failed: usize,
                                             cur_email: Option<&str>,
                                             newly_resolved_email: Option<&str>| {
                    let mut st = self.state.lock().unwrap();
                    if let Some(ref mut s) = st.active_delete {
                        s.processed = cur_processed;
                        s.count = cur_count;
                        s.skipped = cur_skipped;
                        s.failed = cur_failed;
                        s.current_email = cur_email.map(str::to_string);
                        if let Some(resolved_em) = newly_resolved_email {
                            s.resolved_emails.insert(resolved_em.to_string());
                        }
                    }
                };

                for (index, email) in addresses.iter().enumerate() {
                    if self.stopping.load(Ordering::SeqCst) {
                        if dirty_local_writes > 0 {
                            self.save_only();
                        }
                        return Err(IcloudError::new("cancelled", "批量删除已停止"));
                    }
                    if is_cancel_requested() {
                        break;
                    }

                    let remote_row = list
                        .emails
                        .iter()
                        .find(|item| item.email.eq_ignore_ascii_case(email))
                        .cloned();

                    let Some(row) = remote_row else {
                        let removed_local = {
                            let local_now = self.now();
                            let mut st = self.state.lock().unwrap();
                            let removed_rows: Vec<(String, String)> = st
                                .data
                                .emails
                                .iter()
                                .filter(|item| item.email.eq_ignore_ascii_case(email))
                                .map(|item| (item.id.clone(), item.email.clone()))
                                .collect();
                            let changed = !removed_rows.is_empty();
                            if changed {
                                st.data
                                    .emails
                                    .retain(|item| !item.email.eq_ignore_ascii_case(email));
                                for (rid, remail) in removed_rows {
                                    st.data.remember_recent_deleted(rid, remail, local_now);
                                }
                                record_history(
                                    &mut st.data,
                                    local_now,
                                    "delete",
                                    "ok",
                                    &format!(
                                        "已移除本地记录（云端未找到）：{}（{} / {}）",
                                        email,
                                        index + 1,
                                        addresses.len()
                                    ),
                                );
                            } else {
                                record_history(
                                    &mut st.data,
                                    local_now,
                                    "delete",
                                    "skipped",
                                    &format!(
                                        "跳过（本地和云端均未找到）：{}（{} / {}）",
                                        email,
                                        index + 1,
                                        addresses.len()
                                    ),
                                );
                            }
                            changed
                        };
                        if removed_local {
                            count += 1;
                        } else {
                            skipped += 1;
                        }
                        processed = count + skipped;
                        resolved_set.insert(email.clone());
                        dirty_local_writes += 1;
                        if dirty_local_writes >= DELETE_LOCAL_FLUSH_BATCH {
                            self.save_only();
                            dirty_local_writes = 0;
                            maybe_emit_changed(&mut last_emit_at);
                        }
                        update_active_session(
                            processed,
                            count,
                            skipped,
                            failed,
                            None,
                            Some(email),
                        );
                        emit_event(WorkerDeleteEvent::ItemResolved {
                            account_id: account_id.clone(),
                            display_name: display_name.clone(),
                            email: email.clone(),
                            deleted: removed_local,
                            local_only: true,
                            local_total: addresses.len(),
                            local_processed: processed,
                            local_count: count,
                            local_skipped: skipped,
                            local_failed: failed,
                        });
                        continue;
                    };

                    update_active_session(
                        processed,
                        count,
                        skipped,
                        failed,
                        Some(email),
                        None,
                    );
                    {
                        let mut st = self.state.lock().unwrap();
                        st.data.last_message =
                            format!("正在删除 {} / {}：{}", index + 1, addresses.len(), email);
                    }
                    emit_event(WorkerDeleteEvent::ItemStarted {
                        account_id: account_id.clone(),
                        display_name: display_name.clone(),
                        email: email.clone(),
                        local_total: addresses.len(),
                        local_processed: processed,
                        local_count: count,
                        local_skipped: skipped,
                        local_failed: failed,
                    });

                    let mut current_row = row;
                    let mut attempt = 0usize;
                    let mut break_outer = false;

                    loop {
                        if browser_opt.is_none() {
                            let (b, o) = self.acquire_browser(operation_id.clone()).await?;
                            browser_opt = Some(b);
                            owned = o;
                        }
                        let mgr_for_del = Arc::clone(self);
                        let row_id = current_row.id.clone();
                        let row_email = current_row.email.clone();
                        let before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send> =
                            Box::new(move || {
                                if mgr_for_del.stopping.load(Ordering::SeqCst) {
                                    return Err(IcloudError::new("cancelled", "批量删除已停止"));
                                }
                                let intent_now = mgr_for_del.now();
                                {
                                    let mut st = mgr_for_del.state.lock().unwrap();
                                    let prev = st.data.pending_delete.clone();
                                    st.data.pending_delete = Some(PendingDeleteIntent {
                                        id: row_id,
                                        email: row_email,
                                    });
                                    if let Err(err) = save_account_stored_data(
                                        &mgr_for_del.repo,
                                        &mgr_for_del.account_id,
                                        &st.data,
                                        intent_now,
                                    ) {
                                        st.data.pending_delete = prev;
                                        return Err(err);
                                    }
                                }
                                Ok(())
                            });

                        let del_outcome = browser_opt
                            .as_ref()
                            .unwrap()
                            .delete(current_row.clone(), before_delete)
                            .await;
                        match del_outcome {
                            Ok(()) => {
                                // `POST /hme/delete` 已返回 success=true 且确认弹窗已关闭，无需每删 1 个就整页重刷
                                list.emails.retain(|item| item.id != current_row.id);
                                let del_now = self.now();
                                {
                                    let mut st = self.state.lock().unwrap();
                                    st.data.pending_delete = None;
                                    st.data.emails.retain(|item| {
                                        item.id != current_row.id
                                            && !item.email.eq_ignore_ascii_case(email)
                                    });
                                    st.data.remember_recent_deleted(
                                        current_row.id.clone(),
                                        current_row.email.clone(),
                                        del_now,
                                    );
                                    record_history(
                                        &mut st.data,
                                        del_now,
                                        "delete",
                                        "ok",
                                        &format!(
                                            "已删除 {} 个（{} / {}）：{}",
                                            count + 1,
                                            index + 1,
                                            addresses.len(),
                                            email
                                        ),
                                    );
                                    save_account_stored_data(
                                        &self.repo,
                                        &self.account_id,
                                        &st.data,
                                        del_now,
                                    )?;
                                }
                                dirty_local_writes = 0;
                                count += 1;
                                processed = count + skipped;
                                consecutive_failures = 0;
                                deletes_since_sync += 1;
                                deletes_since_cooldown += 1;
                                resolved_set.insert(email.clone());
                                maybe_emit_changed(&mut last_emit_at);
                                update_active_session(
                                    processed,
                                    count,
                                    skipped,
                                    failed,
                                    None,
                                    Some(email),
                                );
                                emit_event(WorkerDeleteEvent::ItemResolved {
                                    account_id: account_id.clone(),
                                    display_name: display_name.clone(),
                                    email: email.clone(),
                                    deleted: true,
                                    local_only: false,
                                    local_total: addresses.len(),
                                    local_processed: processed,
                                    local_count: count,
                                    local_skipped: skipped,
                                    local_failed: failed,
                                });

                                // 长批次每确认删除 50 个顺手做一次列表刷新核对，防止页面长跑内存膨胀；
                                // 核对（含自动重建浏览器后）仍失败时绝不吞错，避免持无效浏览器继续循环。
                                if deletes_since_sync >= DELETE_SYNC_CHECKPOINT_INTERVAL
                                    && index + 1 < addresses.len()
                                    && !self.stopping.load(Ordering::SeqCst)
                                    && !is_cancel_requested()
                                {
                                    let mut b_cur = browser_opt.take().unwrap();
                                    let cp_res = self
                                        .reconcile_browser_after_delete_error(
                                            &mut b_cur,
                                            &mut owned,
                                            operation_id.clone(),
                                            &ctx.cancel_flag,
                                        )
                                        .await;
                                    browser_opt = Some(b_cur);
                                    match cp_res {
                                        Ok(fresh) => {
                                            list = fresh;
                                            deletes_since_sync = 0;
                                        }
                                        Err(sync_err)
                                            if matches!(
                                                sync_err.kind.as_str(),
                                                "limit" | "rate_limit"
                                            ) =>
                                        {
                                            let rem_hint = addresses.len().saturating_sub(processed);
                                            if let Some(fresh) =
                                                sync_after_cooldown_resume!(sync_err, rem_hint)
                                            {
                                                list = fresh;
                                                deletes_since_sync = 0;
                                            } else {
                                                break_outer = true;
                                            }
                                        }
                                        Err(sync_err) => {
                                            if !self.stopping.load(Ordering::SeqCst)
                                                && is_cancel_requested()
                                                && sync_err.kind == "cancelled"
                                            {
                                                break_outer = true;
                                            } else {
                                                return Err(sync_err);
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                            Err(del_err) => {
                                let explicit_stop = self.stopping.load(Ordering::SeqCst)
                                    || self.cancel.is_cancelled()
                                    || (del_err.kind == "cancelled" && is_cancel_requested());

                                // 命中 Apple 频率/配额限流：释放浏览器与并发槽位，冷却结束后自动同步并继续当前邮箱
                                if !explicit_stop
                                    && matches!(del_err.kind.as_str(), "limit" | "rate_limit")
                                {
                                    let rem_hint = addresses.len().saturating_sub(processed);
                                    let Some(fresh) = sync_after_cooldown_resume!(del_err, rem_hint)
                                    else {
                                        break_outer = true;
                                        break;
                                    };
                                    list = fresh;
                                    deletes_since_sync = 0;

                                    let refreshed = list
                                        .emails
                                        .iter()
                                        .find(|item| {
                                            item.id == current_row.id
                                                || item.email.eq_ignore_ascii_case(email)
                                        })
                                        .cloned();
                                    let Some(still_row) = refreshed else {
                                        count += 1;
                                        processed = count + skipped;
                                        consecutive_failures = 0;
                                        deletes_since_cooldown += 1;
                                        resolved_set.insert(email.clone());
                                        let ok_now = self.now();
                                        {
                                            let mut st = self.state.lock().unwrap();
                                            st.data.pending_delete = None;
                                            st.data.emails.retain(|item| {
                                                item.id != current_row.id
                                                    && !item.email.eq_ignore_ascii_case(email)
                                            });
                                            st.data.remember_recent_deleted(
                                                current_row.id.clone(),
                                                current_row.email.clone(),
                                                ok_now,
                                            );
                                            record_history(
                                                &mut st.data,
                                                ok_now,
                                                "delete",
                                                "ok",
                                                &format!(
                                                    "已核对删除 {} 个（{} / {}）：{}",
                                                    count,
                                                    index + 1,
                                                    addresses.len(),
                                                    email
                                                ),
                                            );
                                            save_account_stored_data(
                                                &self.repo,
                                                &self.account_id,
                                                &st.data,
                                                ok_now,
                                            )?;
                                        }
                                        maybe_emit_changed(&mut last_emit_at);
                                        update_active_session(
                                            processed,
                                            count,
                                            skipped,
                                            failed,
                                            None,
                                            Some(email),
                                        );
                                        emit_event(WorkerDeleteEvent::ItemResolved {
                                            account_id: account_id.clone(),
                                            display_name: display_name.clone(),
                                            email: email.clone(),
                                            deleted: true,
                                            local_only: false,
                                            local_total: addresses.len(),
                                            local_processed: processed,
                                            local_count: count,
                                            local_skipped: skipped,
                                            local_failed: failed,
                                        });
                                        break;
                                    };
                                    current_row = still_row;
                                    attempt = 0;
                                    emit_event(WorkerDeleteEvent::ItemStarted {
                                        account_id: account_id.clone(),
                                        display_name: display_name.clone(),
                                        email: email.clone(),
                                        local_total: addresses.len(),
                                        local_processed: processed,
                                        local_count: count,
                                        local_skipped: skipped,
                                        local_failed: failed,
                                    });
                                    continue;
                                }

                                if explicit_stop
                                    || is_fatal_account_delete_error(&del_err, explicit_stop)
                                {
                                    return Err(del_err);
                                }

                                // 若服务端明确拒绝（非 5xx），立即可安全清除 pending_delete
                                if del_err.delete_rejected {
                                    let mut st = self.state.lock().unwrap();
                                    st.data.pending_delete = None;
                                }

                                // 可恢复单条失败：自动同步（含无头浏览器断连自愈）核对远端真实状态
                                let mut b_cur = browser_opt.take().unwrap();
                                let sync_res = self
                                    .reconcile_browser_after_delete_error(
                                        &mut b_cur,
                                        &mut owned,
                                        operation_id.clone(),
                                        &ctx.cancel_flag,
                                    )
                                    .await;
                                browser_opt = Some(b_cur);
                                let fresh = match sync_res {
                                    Ok(fresh_list) => {
                                        deletes_since_sync = 0;
                                        dirty_local_writes = 0;
                                        fresh_list
                                    }
                                    Err(sync_err)
                                        if !self.stopping.load(Ordering::SeqCst)
                                            && !is_cancel_requested()
                                            && matches!(
                                                sync_err.kind.as_str(),
                                                "limit" | "rate_limit"
                                            ) =>
                                    {
                                        let rem_hint = addresses.len().saturating_sub(processed);
                                        let Some(resumed_list) =
                                            sync_after_cooldown_resume!(sync_err, rem_hint)
                                        else {
                                            break_outer = true;
                                            break;
                                        };
                                        deletes_since_sync = 0;
                                        dirty_local_writes = 0;
                                        resumed_list
                                    }
                                    Err(sync_err) => {
                                        return Err(sync_err);
                                    }
                                };
                                list = fresh;

                                let refreshed_row = list
                                    .emails
                                    .iter()
                                    .find(|item| {
                                        item.id == current_row.id
                                            || item.email.eq_ignore_ascii_case(email)
                                    })
                                    .cloned();

                                let Some(still_row) = refreshed_row else {
                                    // 同步确认云端已彻底消失 -> 按删除成功收口并继续
                                    count += 1;
                                    processed = count + skipped;
                                    consecutive_failures = 0;
                                    deletes_since_cooldown += 1;
                                    resolved_set.insert(email.clone());
                                    let ok_now = self.now();
                                    {
                                        let mut st = self.state.lock().unwrap();
                                        st.data.pending_delete = None;
                                        st.data.emails.retain(|item| {
                                            item.id != current_row.id
                                                && !item.email.eq_ignore_ascii_case(email)
                                        });
                                        st.data.remember_recent_deleted(
                                            current_row.id.clone(),
                                            current_row.email.clone(),
                                            ok_now,
                                        );
                                        record_history(
                                            &mut st.data,
                                            ok_now,
                                            "delete",
                                            "ok",
                                            &format!(
                                                "已核对删除 {} 个（{} / {}）：{}",
                                                count,
                                                index + 1,
                                                addresses.len(),
                                                email
                                            ),
                                        );
                                        save_account_stored_data(
                                            &self.repo,
                                            &self.account_id,
                                            &st.data,
                                            ok_now,
                                        )?;
                                    }
                                    maybe_emit_changed(&mut last_emit_at);
                                    update_active_session(
                                        processed,
                                        count,
                                        skipped,
                                        failed,
                                        None,
                                        Some(email),
                                    );
                                    emit_event(WorkerDeleteEvent::ItemResolved {
                                        account_id: account_id.clone(),
                                        display_name: display_name.clone(),
                                        email: email.clone(),
                                        deleted: true,
                                        local_only: false,
                                        local_total: addresses.len(),
                                        local_processed: processed,
                                        local_count: count,
                                        local_skipped: skipped,
                                        local_failed: failed,
                                    });
                                    break;
                                };

                                // 仍在云端：sync_and_reconcile_during_delete 已清除 pending_delete，绝不卡在 uncertain
                                if self.stopping.load(Ordering::SeqCst) {
                                    return Err(IcloudError::new("cancelled", "批量删除已停止"));
                                }
                                if is_cancel_requested() {
                                    // 取消信号已到达：不误记为永久失败，保留在 remainingEmails 中直接收口
                                    break_outer = true;
                                    break;
                                }
                                if attempt < DELETE_ITEM_MAX_RETRIES {
                                    attempt += 1;
                                    current_row = still_row;
                                    continue;
                                }

                                // 重试后仍失败：记为单条失败并自动继续删后续邮箱
                                failed += 1;
                                consecutive_failures += 1;
                                failed_emails.push(email.clone());
                                let fail_msg = format!(
                                    "删除失败，已自动跳过继续（{} / {}）：{}（{}）",
                                    index + 1,
                                    addresses.len(),
                                    email,
                                    del_err.message
                                );
                                let fail_now = self.now();
                                {
                                    let mut st = self.state.lock().unwrap();
                                    st.data.pending_delete = None;
                                    record_history(
                                        &mut st.data,
                                        fail_now,
                                        "delete",
                                        "failed",
                                        &fail_msg,
                                    );
                                    save_account_stored_data(
                                        &self.repo,
                                        &self.account_id,
                                        &st.data,
                                        fail_now,
                                    )?;
                                }
                                maybe_emit_changed(&mut last_emit_at);
                                update_active_session(
                                    processed,
                                    count,
                                    skipped,
                                    failed,
                                    None,
                                    None,
                                );
                                emit_event(WorkerDeleteEvent::ItemFailed {
                                    account_id: account_id.clone(),
                                    display_name: display_name.clone(),
                                    email: email.clone(),
                                    reason: del_err.message.clone(),
                                    local_total: addresses.len(),
                                    local_processed: processed,
                                    local_count: count,
                                    local_skipped: skipped,
                                    local_failed: failed,
                                });

                                if consecutive_failures >= DELETE_MAX_CONSECUTIVE_FAILURES {
                                    account_aborted_reason = Some(format!(
                                        "账号「{}」连续 {} 个邮箱删除失败，已停止该账号剩余删除（最后错误：{}）",
                                        display_name, consecutive_failures, del_err.message
                                    ));
                                    break_outer = true;
                                }
                                break;
                            }
                        }
                    }

                    if break_outer {
                        break;
                    }
                }

                let remaining_emails: Vec<String> = addresses
                    .iter()
                    .filter(|e| !resolved_set.contains(e.as_str()))
                    .cloned()
                    .collect();

                let now_done = self.now();
                let global_done = self.current_global_config();
                {
                    let mut st = self.state.lock().unwrap();
                    let cfg = st.data.effective_config(&global_done);
                    st.data.status = resolve_resting_status(&st.data, &cfg, now_done);
                    if can_auto_schedule(&st.data, &cfg) && st.data.next_run_at.is_none() {
                        st.data.next_run_at =
                            Some(compute_next_schedule_at(&st.data, &cfg, now_done));
                    } else if !can_auto_schedule(&st.data, &cfg)
                        && !can_auto_reconcile(&st.data, &cfg)
                    {
                        st.data.next_run_at = None;
                    }
                    st.data.failures = 0;
                }

                if is_cancel_requested() && !remaining_emails.is_empty() {
                    let cancel_msg = format!(
                        "已停止批量删除：已删除 {} 个，跳过 {} 个，剩余 {} 个未处理",
                        count,
                        skipped,
                        remaining_emails.len()
                    );
                    {
                        let mut st = self.state.lock().unwrap();
                        record_history(
                            &mut st.data,
                            self.now(),
                            "delete",
                            "cancelled",
                            &cancel_msg,
                        );
                    }
                    if !self.stopping.load(Ordering::SeqCst) {
                        self.persist_and_emit();
                    } else {
                        self.save_only();
                    }
                    return Ok(WorkerDeleteBatchOutcome {
                        count,
                        skipped,
                        failed,
                        processed,
                        cancelled: true,
                        failed_emails,
                        remaining_emails,
                        account_error: account_aborted_reason,
                    });
                }

                let done_msg = if let Some(ref reason) = account_aborted_reason {
                    reason.clone()
                } else if failed > 0 {
                    format!(
                        "删除结束：已删除 {count} 个，跳过 {skipped} 个，失败 {failed} 个（已自动跳过继续，可直接重试剩余项）"
                    )
                } else {
                    format!("删除完成：已删除 {count} 个，跳过 {skipped} 个（本地和云端均未找到）")
                };
                {
                    let mut st = self.state.lock().unwrap();
                    record_history(
                        &mut st.data,
                        self.now(),
                        "delete",
                        if failed > 0 || account_aborted_reason.is_some() {
                            "partial"
                        } else {
                            "ok"
                        },
                        &done_msg,
                    );
                }
                if !self.stopping.load(Ordering::SeqCst) {
                    self.persist_and_emit();
                } else {
                    self.save_only();
                }
                Ok(WorkerDeleteBatchOutcome {
                    count,
                    skipped,
                    failed,
                    processed,
                    cancelled: false,
                    failed_emails,
                    remaining_emails,
                    account_error: account_aborted_reason,
                })
            }
            .await;

            drop(active_permit);
            if owned {
                if let Some(b) = browser_opt.take() {
                    let _ = self.close_browser(&b).await;
                }
            }
            work
        }
        .await;

        {
            let now_final = self.now();
            let global_final = self.current_global_config();
            let mut st = self.state.lock().unwrap();
            let cfg = st.data.effective_config(&global_final);
            if st.data.status == "deleting" {
                st.data.status = resolve_resting_status(&st.data, &cfg, now_final);
            }
            if can_auto_schedule(&st.data, &cfg) && st.data.next_run_at.is_none() {
                st.data.next_run_at = Some(compute_next_schedule_at(&st.data, &cfg, now_final));
            } else if !can_auto_schedule(&st.data, &cfg) && !can_auto_reconcile(&st.data, &cfg) {
                st.data.next_run_at = None;
            }
            st.active_delete = None;
        }
        drop(_guard);

        if let Err(ref err) = res {
            if !self.stopping.load(Ordering::SeqCst) {
                self.record_failure("delete", err);
            }
        }
        if !self.stopping.load(Ordering::SeqCst) {
            self.persist_and_emit();
        } else {
            self.save_only();
        }
        res.map_err(CoreError::from)
    }

    fn finish_exclusive(
        &self,
        action: &str,
        res: Result<Value, IcloudError>,
    ) -> Result<Value, CoreError> {
        if let Err(ref err) = res {
            if !self.stopping.load(Ordering::SeqCst) {
                self.record_failure(action, err);
            }
        }
        if !self.stopping.load(Ordering::SeqCst) {
            self.persist_and_emit();
        } else {
            self.save_only();
        }
        res.map_err(CoreError::from)
    }

    pub async fn shutdown(&self) {
        self.stop_permanently();
        if let Some(m) = self.manual.lock().await.take() {
            self.manual_open.store(false, Ordering::SeqCst);
            let _ = m.close().await;
        } else {
            self.manual_open.store(false, Ordering::SeqCst);
        }
        if let Some(w) = self.worker.lock().await.take() {
            let _ = w.close().await;
        }
        // 等待在途任务收口
        for _ in 0..50 {
            if !self.busy.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

// =============================================================================
// 多账号总控 IcloudMultiManager
// =============================================================================

pub struct IcloudMultiManagerOptions {
    pub repo: Arc<Mutex<KeeperRepository>>,
    pub browser_runs: Arc<BrowserRunRegistry>,
    pub launcher: Arc<BrowserLauncher>,
    pub events_tx: broadcast::Sender<CoreEvent>,
    pub data_dir: PathBuf,
    pub endpoints: IcloudEndpointConfig,
    pub clock: Option<ClockFn>,
    pub browser_factory: Option<AccountBrowserFactoryFn>,
    pub max_background_concurrency: Option<usize>,
    pub max_delete_concurrency: Option<usize>,
}

#[derive(Debug, Clone)]
struct ActiveAccountProgress {
    account_id: String,
    display_name: String,
    stage: String,
    total: usize,
    processed: usize,
    count: usize,
    skipped: usize,
    failed: usize,
    current_email: Option<String>,
    retry_at: Option<String>,
}

struct MultiDeleteSession {
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    cancel_requested: bool,
    total: usize,
    processed: usize,
    count: usize,
    skipped: usize,
    failed: usize,
    current_account_id: Option<String>,
    current_account_name: Option<String>,
    current_email: Option<String>,
    execution_order: Vec<String>,
    resolved_emails: HashSet<String>,
    failed_emails: HashSet<String>,
    active_accounts: BTreeMap<String, ActiveAccountProgress>,
    active_delete_workers: HashMap<String, Arc<IcloudAccountWorker>>,
    last_item_error: Option<(String, String, String)>,
    on_progress: Option<DeleteProgressFn>,
    last_progress_emit: Option<Instant>,
}

impl MultiDeleteSession {
    fn build_remaining_emails(&self) -> Vec<String> {
        self.execution_order
            .iter()
            .filter(|e| !self.resolved_emails.contains(e.as_str()))
            .cloned()
            .collect()
    }

    fn build_failed_emails(&self) -> Vec<String> {
        self.execution_order
            .iter()
            .filter(|e| self.failed_emails.contains(e.as_str()))
            .cloned()
            .collect()
    }

    fn earliest_cooldown_retry_at(&self) -> Option<String> {
        self.active_accounts
            .values()
            .filter(|a| a.stage == "cooldown")
            .filter_map(|a| a.retry_at.as_deref())
            .filter_map(|iso| iso_to_ms(iso).map(|ms| (ms, iso)))
            .min_by_key(|(ms, _)| *ms)
            .map(|(_, iso)| iso.to_string())
    }

    fn active_accounts_json(&self) -> Vec<Value> {
        self.active_accounts
            .values()
            .map(|a| {
                json!({
                    "accountId": a.account_id,
                    "displayName": a.display_name,
                    "stage": a.stage,
                    "total": a.total,
                    "processed": a.processed,
                    "count": a.count,
                    "skipped": a.skipped,
                    "failed": a.failed,
                    "currentEmail": a.current_email,
                    "retryAt": a.retry_at,
                })
            })
            .collect()
    }

    fn build_compact_result(&self, include_remaining: bool) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("total".into(), json!(self.total));
        obj.insert("processed".into(), json!(self.processed));
        obj.insert("count".into(), json!(self.count));
        obj.insert("skipped".into(), json!(self.skipped));
        obj.insert("failed".into(), json!(self.failed));
        obj.insert(
            "remainingCount".into(),
            json!(self.total.saturating_sub(self.processed)),
        );
        obj.insert("currentAccountId".into(), json!(self.current_account_id));
        obj.insert(
            "currentAccountName".into(),
            json!(self.current_account_name),
        );
        obj.insert("currentEmail".into(), json!(self.current_email));
        obj.insert("retryAt".into(), json!(self.earliest_cooldown_retry_at()));
        obj.insert("activeAccounts".into(), json!(self.active_accounts_json()));
        if include_remaining {
            obj.insert(
                "remainingEmails".into(),
                json!(self.build_remaining_emails()),
            );
            obj.insert("failedEmails".into(), json!(self.build_failed_emails()));
        }
        Value::Object(obj)
    }

    fn progress_ratio(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            ((self.processed + self.failed) as f64 / self.total as f64).min(1.0)
        }
    }
}

enum DeleteGate {
    Idle,
    Deleting(Box<MultiDeleteSession>),
    RemovingAccount(usize),
}

struct MultiDeleteGuard {
    gate: Arc<Mutex<DeleteGate>>,
}

impl Drop for MultiDeleteGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.gate.lock() {
            if matches!(*guard, DeleteGate::Deleting(_)) {
                *guard = DeleteGate::Idle;
            }
        }
    }
}

struct AccountRemovalGateGuard {
    gate: Arc<Mutex<DeleteGate>>,
}

impl Drop for AccountRemovalGateGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.gate.lock() {
            if let DeleteGate::RemovingAccount(ref mut count) = *guard {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    *guard = DeleteGate::Idle;
                }
            }
        }
    }
}

/// 多 iCloud 隐私邮箱总控管理器：账号增删改、独立 Worker 路由、后台并发限流、跨账号本地更新与并行智能批量删除。
pub struct IcloudMultiManager {
    repo: Arc<Mutex<KeeperRepository>>,
    browser_runs: Arc<BrowserRunRegistry>,
    launcher: Arc<BrowserLauncher>,
    events_tx: broadcast::Sender<CoreEvent>,
    data_dir: PathBuf,
    endpoints: IcloudEndpointConfig,
    clock: ClockFn,
    browser_factory: AccountBrowserFactoryFn,
    background_semaphore: Arc<Semaphore>,
    delete_concurrency: usize,
    global_config: Arc<Mutex<IcloudGlobalConfig>>,
    workers: Arc<Mutex<BTreeMap<String, Arc<IcloudAccountWorker>>>>,
    // 桌面端可能在没有 Tokio 上下文的同步线程新增账号，调度统一使用后台服务的运行时。
    scheduler_handle: OnceLock<Handle>,
    draining: Arc<AtomicBool>,
    delete_gate: Arc<Mutex<DeleteGate>>,
}

impl IcloudMultiManager {
    pub fn new(options: IcloudMultiManagerOptions) -> Arc<Self> {
        let clock: ClockFn = options.clock.unwrap_or_else(|| Arc::new(now_ms));
        let max_concurrency = options
            .max_background_concurrency
            .unwrap_or(DEFAULT_BACKGROUND_CONCURRENCY)
            .max(1);
        let delete_concurrency = options
            .max_delete_concurrency
            .unwrap_or(DEFAULT_DELETE_CONCURRENCY)
            .max(1);
        let background_semaphore = Arc::new(Semaphore::new(max_concurrency));

        let launcher_for_factory = Arc::clone(&options.launcher);
        let data_dir_for_factory = options.data_dir.clone();
        let endpoints_for_factory = options.endpoints.clone();
        let browser_factory: AccountBrowserFactoryFn =
            options.browser_factory.unwrap_or_else(|| {
                Arc::new(move |account_id, profile_rel, hooks| {
                    Arc::new(CdpIcloudBrowser::new_for_account(
                        Arc::clone(&launcher_for_factory),
                        data_dir_for_factory.clone(),
                        account_id.to_string(),
                        profile_rel.to_string(),
                        endpoints_for_factory.clone(),
                        hooks,
                    ))
                })
            });

        let now = (clock)();
        let (rows, loaded_global) = match options.repo.lock() {
            Ok(repo) => {
                let _ = repo.migrate_legacy_icloud_state_if_needed(now);
                let rows = repo.list_icloud_accounts().unwrap_or_default();
                let loaded_global = repo
                    .get_icloud_global_config()
                    .ok()
                    .flatten()
                    .map(|row| IcloudGlobalConfig {
                        mode: if matches!(row.mode.as_str(), "single" | "batch" | "until_limit") {
                            row.mode
                        } else {
                            IcloudGlobalConfig::default().mode
                        },
                        batch_size: row.batch_size.clamp(1, 5),
                        interval_minutes: row.interval_minutes.clamp(1, 1440),
                        max_email_count: row
                            .max_email_count
                            .filter(|&v| v >= 1)
                            .map(|v| v.min(MAX_ICLOUD_EMAIL_CAP)),
                    })
                    .unwrap_or_default();
                (rows, loaded_global)
            }
            Err(_) => (Vec::new(), IcloudGlobalConfig::default()),
        };

        let global_config = Arc::new(Mutex::new(loaded_global));
        let workers: Arc<Mutex<BTreeMap<String, Arc<IcloudAccountWorker>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let mgr = Arc::new(Self {
            repo: options.repo,
            browser_runs: options.browser_runs,
            launcher: options.launcher,
            events_tx: options.events_tx,
            data_dir: options.data_dir,
            endpoints: options.endpoints,
            clock,
            browser_factory,
            background_semaphore,
            delete_concurrency,
            global_config,
            workers,
            scheduler_handle: OnceLock::new(),
            draining: Arc::new(AtomicBool::new(false)),
            delete_gate: Arc::new(Mutex::new(DeleteGate::Idle)),
        });

        {
            let mut map = mgr.workers.lock().unwrap();
            for row in rows {
                let worker = mgr.spawn_worker_from_row(row);
                map.insert(worker.account_id().to_string(), worker);
            }
        }

        mgr
    }

    fn spawn_worker_from_row(&self, row: IcloudAccountRow) -> Arc<IcloudAccountWorker> {
        let initial_data =
            serde_json::from_str::<IcloudStoredData>(&row.data_json).unwrap_or_default();
        let account_id = row.id.clone();
        let profile_rel = row.profile_rel.clone();
        let factory_outer = Arc::clone(&self.browser_factory);
        let worker_factory: BrowserFactoryFn =
            Arc::new(move |hooks| (factory_outer)(&account_id, &profile_rel, hooks));

        // 后台轮次会连续更新同一账号。广播只携带 ID，避免在队列中积压所有账号的邮箱和历史。
        let events = self.events_tx.clone();
        let changed_id = row.id.clone();
        let on_changed = Arc::new(move || {
            let _ = events.send(CoreEvent::new(
                "icloud.accountChanged",
                json!({ "accountId": changed_id }),
            ));
        });

        IcloudAccountWorker::new(IcloudAccountWorkerOptions {
            account_id: row.id,
            display_name: row.display_name,
            sort_order: row.sort_order,
            profile_rel: row.profile_rel,
            created_at: row.created_at,
            initial_data: Some(initial_data),
            repo: Arc::clone(&self.repo),
            browser_runs: Arc::clone(&self.browser_runs),
            launcher: Arc::clone(&self.launcher),
            events_tx: self.events_tx.clone(),
            data_dir: self.data_dir.clone(),
            endpoints: self.endpoints.clone(),
            global_config: Some(Arc::clone(&self.global_config)),
            background_semaphore: Some(Arc::clone(&self.background_semaphore)),
            on_changed: Some(on_changed),
            clock: Some(Arc::clone(&self.clock)),
            browser_factory: Some(worker_factory),
        })
    }

    fn ensure_not_draining(&self) -> Result<(), CoreError> {
        if self.draining.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "核心正在排空准备更新或退出，暂时拒绝写入",
                false,
            ));
        }
        Ok(())
    }

    fn emit_changed(&self) {
        // 账号增删、重命名和跨账号操作仍原子发布完整列表。
        if let Ok(payload) = serde_json::to_value(self.overview()) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("icloud.changed", payload));
        }
    }

    fn sorted_workers(&self) -> Vec<Arc<IcloudAccountWorker>> {
        sorted_workers_snapshot(&self.workers)
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn global_config(&self) -> IcloudGlobalConfigDto {
        self.global_config.lock().unwrap().to_dto()
    }

    pub fn overview(&self) -> IcloudOverviewDto {
        build_overview(&self.workers, &self.global_config)
    }

    /// 保存全局 iCloud 申请配置；若 `apply_to_all_accounts` 为 true，则同时清空所有账号的策略覆盖，使全部账号沿用全局。
    pub fn save_global_config(
        &self,
        raw_input: &Value,
        apply_to_all_accounts: bool,
    ) -> Result<IcloudOverviewDto, CoreError> {
        self.ensure_not_draining()?;
        let prev_global = self.global_config.lock().unwrap().clone();
        let next_global = validate_icloud_global_config(raw_input, Some(&prev_global))?;
        let now = self.now();
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏，无法保存 iCloud 全局配置"))?;
            repo.save_icloud_global_config(&IcloudGlobalConfigRow {
                mode: next_global.mode.clone(),
                batch_size: next_global.batch_size,
                interval_minutes: next_global.interval_minutes,
                max_email_count: next_global.max_email_count,
                updated_at: now,
            })?;
        }
        *self.global_config.lock().unwrap() = next_global.clone();

        let mut first_err: Option<CoreError> = None;
        for worker in self.sorted_workers() {
            if let Err(err) =
                worker.sync_with_global_config(&prev_global, &next_global, apply_to_all_accounts)
            {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        self.emit_changed();
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(self.overview())
    }

    pub fn account_state(&self, account_id: &str) -> Result<IcloudAccountStateDto, CoreError> {
        Ok(self.get_worker(account_id)?.state())
    }

    pub fn get_worker(&self, account_id: &str) -> Result<Arc<IcloudAccountWorker>, CoreError> {
        let id = account_id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("accountId 不能为空"));
        }
        self.workers
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::not_found(format!("iCloud 账号不存在：{id}")))
    }

    pub fn is_delete_active(&self) -> bool {
        matches!(*self.delete_gate.lock().unwrap(), DeleteGate::Deleting(_))
    }

    /// Profile 管理用：该 iCloud 账号是否正在运行任务、打开浏览器或处于待回收隔离。
    pub fn profile_busy(&self, account_id: &str) -> bool {
        match self.get_worker(account_id) {
            Ok(worker) => {
                worker.is_active() || self.browser_runs.is_quarantined(account_id).is_some()
            }
            Err(_) => false,
        }
    }

    pub fn is_any_active(&self) -> bool {
        self.is_delete_active() || self.sorted_workers().iter().any(|w| w.is_active())
    }

    pub fn start_scheduler(&self) {
        let Ok(handle) = Handle::try_current() else {
            return;
        };
        let handle = self.scheduler_handle.get_or_init(|| handle);
        if self.draining.load(Ordering::SeqCst) {
            return;
        }
        for worker in self.sorted_workers() {
            worker.start_scheduler_on(handle);
        }
    }

    pub fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::SeqCst);
        if draining {
            if let Ok(guard) = self.delete_gate.lock() {
                if let DeleteGate::Deleting(ref sess) = *guard {
                    sess.cancel_notify.notify_waiters();
                }
            }
        }
        for worker in self.sorted_workers() {
            worker.set_draining_with_restart(draining, self.scheduler_handle.get());
        }
    }

    /// 供同步停机兜底使用：立即标记排空并取消所有账号的调度器与在途任务信号。
    pub fn cancel_all_sync(&self) {
        self.draining.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.delete_gate.lock() {
            if let DeleteGate::Deleting(ref sess) = *guard {
                sess.cancel_flag.store(true, Ordering::SeqCst);
                sess.cancel_notify.notify_waiters();
            }
        }
        for worker in self.sorted_workers() {
            worker.stop_permanently();
        }
    }

    pub async fn shutdown(&self) {
        self.draining.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.delete_gate.lock() {
            if let DeleteGate::Deleting(ref sess) = *guard {
                sess.cancel_flag.store(true, Ordering::SeqCst);
                sess.cancel_notify.notify_waiters();
            }
        }
        let workers = self.sorted_workers();
        join_all(workers.iter().map(|w| w.shutdown())).await;
        for _ in 0..50 {
            if !self.is_delete_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // -------------------------------------------------------------------------
    // 账号管理：增 / 重命名 / 移除
    // -------------------------------------------------------------------------

    pub fn add_account(&self, display_name: &str) -> Result<IcloudAccountStateDto, CoreError> {
        self.add_account_with_site(display_name, None)
    }

    pub fn add_account_with_site(
        &self,
        display_name: &str,
        site: Option<&str>,
    ) -> Result<IcloudAccountStateDto, CoreError> {
        self.add_account_with_options(display_name, site, None)
    }

    pub fn add_account_with_options(
        &self,
        display_name: &str,
        site: Option<&str>,
        proxy_id: Option<&str>,
    ) -> Result<IcloudAccountStateDto, CoreError> {
        self.ensure_not_draining()?;
        let display_name = validate_icloud_display_name(display_name)?;
        let resolved_site = match site {
            Some(raw) => validate_icloud_site(raw)?,
            None => "cn".to_string(),
        };
        let now = self.now();

        let mut data = IcloudStoredData::default();
        let mut cfg = data.parsed_config();
        cfg.site = resolved_site;
        cfg.proxy_id = proxy_id.map(validate_icloud_proxy_id).transpose()?;
        data.set_config(&cfg);
        let data_json = serde_json::to_string(&data)
            .map_err(|e| CoreError::internal(format!("序列化新 iCloud 账号状态失败：{e}")))?;

        // 在仓库锁内串行分配严格递增的 sort_order 与唯一 account_id，避免并发添加冲突
        let row = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏，无法添加 iCloud 账号"))?;
            if let Some(id) = cfg.proxy_id.as_deref() {
                repo.validate_proxy_node_available(id)?;
            }
            let existing = repo.list_icloud_accounts()?;
            let next_sort = existing
                .iter()
                .map(|r| r.sort_order)
                .max()
                .map_or(0, |m| m.saturating_add(1));
            let existing_ids: HashSet<&str> = existing.iter().map(|r| r.id.as_str()).collect();
            let mut candidate = String::new();
            for _ in 0..16 {
                let short = uuid::Uuid::new_v4().simple().to_string();
                let id = format!("{ICLOUD_RESOURCE_PREFIX}{}", &short[..12]);
                if !existing_ids.contains(id.as_str()) {
                    candidate = id;
                    break;
                }
            }
            if candidate.is_empty() {
                return Err(CoreError::internal("无法生成唯一的 iCloud 账号 ID"));
            }
            let profile_rel = format!("{ICLOUD_PROFILE_ROOT}/{candidate}");
            let row = IcloudAccountRow {
                id: candidate,
                display_name,
                sort_order: next_sort,
                profile_rel,
                data_json,
                created_at: now,
                updated_at: now,
            };
            repo.upsert_icloud_account(&row)?;
            row
        };
        let account_id = row.id.clone();

        let worker = self.spawn_worker_from_row(row);
        {
            let mut map = self.workers.lock().unwrap();
            map.insert(account_id, Arc::clone(&worker));
        }
        if self.draining.load(Ordering::SeqCst) {
            worker.set_draining_with_restart(true, None);
        } else if let Some(handle) = self.scheduler_handle.get() {
            worker.start_scheduler_on(handle);
        }

        let state = worker.state();
        self.emit_changed();
        Ok(state)
    }

    pub fn rename_account(
        &self,
        account_id: &str,
        display_name: &str,
    ) -> Result<IcloudOverviewDto, CoreError> {
        self.ensure_not_draining()?;
        let display_name = validate_icloud_display_name(display_name)?;
        let worker = self.get_worker(account_id)?;

        if !worker.rename_and_persist(display_name)? {
            return Err(CoreError::not_found(format!(
                "iCloud 账号不存在：{}",
                worker.account_id()
            )));
        }

        self.emit_changed();
        Ok(self.overview())
    }

    pub fn remove_account(
        &self,
        account_id: &str,
        purge_profile: bool,
    ) -> Result<IcloudOverviewDto, CoreError> {
        self.ensure_not_draining()?;
        {
            let mut gate = self.delete_gate.lock().unwrap();
            match *gate {
                DeleteGate::Deleting(_) => {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "正在执行 iCloud 批量删除，请等待完成或先停止后再移除账号",
                        true,
                    ));
                }
                DeleteGate::Idle => *gate = DeleteGate::RemovingAccount(1),
                DeleteGate::RemovingAccount(ref mut n) => *n = n.saturating_add(1),
            }
        }
        let _gate_guard = AccountRemovalGateGuard {
            gate: Arc::clone(&self.delete_gate),
        };

        let worker = self.get_worker(account_id)?;
        let purge_dir = if purge_profile {
            Some(resolve_icloud_profile_dir(
                &self.data_dir,
                worker.profile_rel(),
            )?)
        } else {
            None
        };
        let _removal_guard = worker.try_lock_for_removal()?;
        // 要删 Profile 时先占住目录（与缓存清理、浏览器启动互斥），再删记录：
        // 记录一删，目录就成了孤儿，此时再和清理撞上只会留下删了一半的目录。
        let _profile_lease = match purge_dir.as_ref() {
            Some(dir) => Some(
                self.launcher
                    .profile_leases()
                    .try_acquire_for_removal(dir)
                    .ok_or_else(|| {
                        CoreError::new(
                            codes::RESOURCE_BUSY,
                            "该 iCloud 账号的 Profile 正在清理缓存、扫描或启动浏览器，请稍后再移除",
                            true,
                        )
                    })?,
            ),
            None => None,
        };

        let deleted = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏，无法移除 iCloud 账号"))?;
            repo.delete_icloud_account(worker.account_id())?
        };
        if !deleted {
            return Err(CoreError::not_found(format!(
                "iCloud 账号不存在：{}",
                worker.account_id()
            )));
        }

        worker.stop_permanently();
        {
            let mut map = self.workers.lock().unwrap();
            map.remove(worker.account_id());
        }
        drop(_removal_guard);
        self.emit_changed();

        if let Some(profile_dir) = purge_dir {
            match std::fs::symlink_metadata(&profile_dir) {
                Ok(meta) => {
                    let remove_res = if is_reparse_or_symlink(&meta) {
                        // 防御符号链接或 Windows 联接点逃逸：仅移除链接本身，绝不递归清理目标目录
                        if meta.is_dir() {
                            std::fs::remove_dir(&profile_dir)
                                .or_else(|_| std::fs::remove_file(&profile_dir))
                        } else {
                            std::fs::remove_file(&profile_dir)
                                .or_else(|_| std::fs::remove_dir(&profile_dir))
                        }
                    } else if meta.is_dir() {
                        std::fs::remove_dir_all(&profile_dir)
                    } else {
                        std::fs::remove_file(&profile_dir)
                    };
                    if let Err(err) = remove_res {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            return Err(CoreError::internal(format!(
                                "已移除账号记录，但清理磁盘 Profile 目录失败：{err}"
                            )));
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(CoreError::internal(format!(
                        "已移除账号记录，但读取磁盘 Profile 目录元数据失败：{err}"
                    )));
                }
            }
        }

        Ok(self.overview())
    }

    // -------------------------------------------------------------------------
    // 单账号路由操作
    // -------------------------------------------------------------------------

    pub async fn open(
        &self,
        account_id: &str,
        operation_id: Option<String>,
    ) -> Result<Value, CoreError> {
        self.ensure_not_draining()?;
        let worker = self.get_worker(account_id)?;
        worker.open(operation_id).await
    }

    pub async fn close(&self, account_id: &str) -> Result<Value, CoreError> {
        let worker = self.get_worker(account_id)?;
        worker.close().await
    }

    pub async fn sync(
        &self,
        account_id: &str,
        operation_id: Option<String>,
    ) -> Result<Value, CoreError> {
        self.ensure_not_draining()?;
        let worker = self.get_worker(account_id)?;
        worker.sync(operation_id).await
    }

    pub async fn create(
        &self,
        account_id: &str,
        operation_id: Option<String>,
    ) -> Result<Value, CoreError> {
        self.ensure_not_draining()?;
        let worker = self.get_worker(account_id)?;
        worker.create(operation_id).await
    }

    pub async fn run_now(
        &self,
        account_id: &str,
        operation_id: Option<String>,
    ) -> Result<Value, CoreError> {
        self.ensure_not_draining()?;
        let worker = self.get_worker(account_id)?;
        worker.run_now(operation_id).await
    }

    pub async fn tick_account(&self, account_id: &str) -> Result<(), CoreError> {
        let worker = self.get_worker(account_id)?;
        worker.tick().await;
        Ok(())
    }

    pub fn save_config(
        &self,
        account_id: &str,
        raw_input: &Value,
    ) -> Result<IcloudOverviewDto, CoreError> {
        self.ensure_not_draining()?;
        let worker = self.get_worker(account_id)?;
        worker.save_config(raw_input)?;
        Ok(self.overview())
    }

    pub fn stop(&self, account_id: &str) -> Result<IcloudOverviewDto, CoreError> {
        let worker = self.get_worker(account_id)?;
        worker.stop()?;
        Ok(self.overview())
    }

    pub fn acknowledge(&self, account_id: &str) -> Result<IcloudOverviewDto, CoreError> {
        self.ensure_not_draining()?;
        let worker = self.get_worker(account_id)?;
        worker.acknowledge()?;
        Ok(self.overview())
    }

    // -------------------------------------------------------------------------
    // 跨账号本地属性批量更新
    // -------------------------------------------------------------------------

    pub fn update_local(
        &self,
        input: &IcloudLocalUpdateInput,
    ) -> Result<IcloudOverviewDto, CoreError> {
        self.ensure_not_draining()?;
        if input.items.is_empty() || input.items.len() > 10_000 {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
        validate_local_update_patch(input.usage.as_deref(), input.local_note.as_deref())?;

        let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut seen_pairs: HashSet<(&str, &str)> = HashSet::with_capacity(input.items.len());
        for item in &input.items {
            let aid = item.account_id.trim();
            let eid = item.id.trim();
            if aid.is_empty() || eid.is_empty() || !seen_pairs.insert((aid, eid)) {
                return Err(CoreError::validation("无效的邮箱属性更新"));
            }
            grouped
                .entry(aid.to_string())
                .or_default()
                .push(eid.to_string());
        }

        // 第一阶段：跨账号整批前置校验（账号与所有邮箱 ID 全部有效才开始落盘）
        let mut resolved_targets: Vec<(Arc<IcloudAccountWorker>, Vec<String>)> =
            Vec::with_capacity(grouped.len());
        for (aid, ids) in grouped {
            let worker = self.get_worker(&aid)?;
            worker.verify_local_ids_exist(&ids)?;
            resolved_targets.push((worker, ids));
        }

        // 第二阶段：逐账号落盘；若中途持久化失败则仅回滚已触达邮箱的 usage/local_note，绝不覆写并发写入的 durable intent
        let mut committed: Vec<(Arc<IcloudAccountWorker>, Vec<LocalEmailRollback>)> =
            Vec::with_capacity(resolved_targets.len());
        for (worker, ids) in resolved_targets {
            match worker.apply_local_ids_without_emit(
                &ids,
                input.usage.as_deref(),
                input.local_note.as_deref(),
            ) {
                Ok(rollbacks) => committed.push((worker, rollbacks)),
                Err(err) => {
                    for (prev_worker, prev_fields) in committed.into_iter().rev() {
                        prev_worker.rollback_local_ids(&prev_fields);
                    }
                    return Err(err);
                }
            }
        }

        self.emit_changed();
        Ok(self.overview())
    }

    // -------------------------------------------------------------------------
    // 跨账号批量删除预分组（planDelete）、智能执行（delete）与取消（cancelDelete）
    // -------------------------------------------------------------------------

    pub fn plan_delete(&self, emails: &[String]) -> Result<IcloudPlanDeletePreviewDto, CoreError> {
        let addresses = validate_delete_emails(emails)?;
        Ok(self.plan_delete_from_addresses(&addresses))
    }

    fn plan_delete_from_addresses(&self, addresses: &[String]) -> IcloudPlanDeletePreviewDto {
        let workers = self.sorted_workers();
        let mut live_owner: HashMap<String, usize> = HashMap::new();
        let mut missing_owner: HashMap<String, usize> = HashMap::new();

        for (idx, worker) in workers.iter().enumerate() {
            let guard = worker.state.lock().unwrap();
            for row in &guard.data.emails {
                let low = row.email.trim().to_ascii_lowercase();
                if low.is_empty() {
                    continue;
                }
                if row.remote_state != "missing" {
                    live_owner.entry(low).or_insert(idx);
                } else {
                    missing_owner.entry(low).or_insert(idx);
                }
            }
        }

        let mut per_worker: Vec<Vec<String>> = vec![Vec::new(); workers.len()];
        let mut unmatched = Vec::new();
        for email in addresses {
            if let Some(&idx) = live_owner.get(email).or_else(|| missing_owner.get(email)) {
                per_worker[idx].push(email.clone());
            } else {
                unmatched.push(email.clone());
            }
        }

        let mut groups = Vec::new();
        for (worker, bucket) in workers.into_iter().zip(per_worker) {
            if !bucket.is_empty() {
                groups.push(IcloudPlanDeleteGroupDto {
                    account_id: worker.account_id().to_string(),
                    display_name: worker.display_name(),
                    emails: bucket,
                });
            }
        }

        IcloudPlanDeletePreviewDto {
            total: addresses.len() as u32,
            groups,
            unmatched,
        }
    }

    pub fn cancel_delete(&self) -> Result<IcloudOverviewDto, CoreError> {
        let mut progress_cb: Option<(DeleteProgressFn, IcloudDeleteProgress)> = None;
        let mut active_workers: Vec<Arc<IcloudAccountWorker>> = Vec::new();
        let mut cancel_msg = String::new();
        let mut changed = false;

        {
            let mut gate = self.delete_gate.lock().unwrap();
            if let DeleteGate::Deleting(ref mut sess) = *gate {
                if !sess.cancel_requested {
                    sess.cancel_requested = true;
                    sess.cancel_flag.store(true, Ordering::SeqCst);
                    sess.cancel_notify.notify_waiters();
                    changed = true;
                    cancel_msg = format!(
                        "正在停止批量删除（已处理 {} / {}），等待当前邮箱完成…",
                        sess.processed, sess.total
                    );
                    active_workers = sess.active_delete_workers.values().cloned().collect();
                    for active in sess.active_accounts.values_mut() {
                        active.stage = "cancelling".into();
                        active.retry_at = None;
                    }
                    if let Some(ref cb) = sess.on_progress {
                        let result = sess.build_compact_result(true);
                        let progress = if sess.total > 0 {
                            sess.processed as f64 / sess.total as f64
                        } else {
                            0.0
                        };
                        progress_cb = Some((
                            Arc::clone(cb),
                            IcloudDeleteProgress {
                                state: None,
                                stage: "cancelling".into(),
                                progress,
                                message: cancel_msg.clone(),
                                result,
                                blocks_update: None,
                            },
                        ));
                    }
                }
            }
        }

        for worker in active_workers {
            let mut st = worker.state.lock().unwrap();
            if let Some(ref mut del) = st.active_delete {
                del.cancel_requested = true;
                del.cancel_flag.store(true, Ordering::SeqCst);
                del.cancel_notify.notify_waiters();
                st.data.last_message = cancel_msg.clone();
            }
        }
        if let Some((cb, patch)) = progress_cb {
            cb(patch);
        }
        if changed {
            self.emit_changed();
        }
        Ok(self.overview())
    }

    pub async fn delete(
        &self,
        emails: &[String],
        sync_unmatched: Option<bool>,
        operation_id: Option<String>,
        on_progress: Option<DeleteProgressFn>,
    ) -> Result<Value, CoreError> {
        self.ensure_not_draining()?;
        // 整批前置校验，非法输入绝不启动任何浏览器
        let addresses = validate_delete_emails(emails)?;
        let total = addresses.len();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(Notify::new());
        let concurrency = self.delete_concurrency.max(1);

        {
            let mut gate = self.delete_gate.lock().unwrap();
            match *gate {
                DeleteGate::Deleting(_) => {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "已有 iCloud 批量删除任务正在执行，请等待完成或先停止",
                        true,
                    ));
                }
                DeleteGate::RemovingAccount(_) => {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "正在移除 iCloud 账号，请稍后再发起批量删除",
                        true,
                    ));
                }
                DeleteGate::Idle => {
                    *gate = DeleteGate::Deleting(Box::new(MultiDeleteSession {
                        cancel_flag: Arc::clone(&cancel_flag),
                        cancel_notify: Arc::clone(&cancel_notify),
                        cancel_requested: false,
                        total,
                        processed: 0,
                        count: 0,
                        skipped: 0,
                        failed: 0,
                        current_account_id: None,
                        current_account_name: None,
                        current_email: None,
                        execution_order: addresses.clone(),
                        resolved_emails: HashSet::with_capacity(total),
                        failed_emails: HashSet::new(),
                        active_accounts: BTreeMap::new(),
                        active_delete_workers: HashMap::new(),
                        last_item_error: None,
                        on_progress: on_progress.clone(),
                        last_progress_emit: None,
                    }));
                }
            }
        }
        let _delete_guard = MultiDeleteGuard {
            gate: Arc::clone(&self.delete_gate),
        };

        let emit_raw = |patch: IcloudDeleteProgress| {
            if let Some(ref cb) = on_progress {
                cb(patch);
            }
        };

        let mut plan = self.plan_delete_from_addresses(&addresses);

        // 1. 未命中缓存的邮箱在允许时并发同步所有已绑定且空闲的账号再二次匹配（有界并发，默认 6）
        if !plan.unmatched.is_empty() && sync_unmatched != Some(false) {
            let sync_targets: Vec<Arc<IcloudAccountWorker>> = self
                .sorted_workers()
                .into_iter()
                .filter(|w| {
                    w.is_bound()
                        && !w.is_busy()
                        && (!w.is_needs_login_state() || w.is_browser_open())
                })
                .collect();

            if !sync_targets.is_empty() {
                let target_count = sync_targets.len();
                let mut next_idx = 0usize;
                let mut synced_done = 0usize;
                let mut in_flight = FuturesUnordered::new();

                loop {
                    while in_flight.len() < concurrency
                        && next_idx < target_count
                        && !self.draining.load(Ordering::SeqCst)
                        && !cancel_flag.load(Ordering::SeqCst)
                        && !plan.unmatched.is_empty()
                    {
                        let worker = Arc::clone(&sync_targets[next_idx]);
                        let acc_id = worker.account_id().to_string();
                        let acc_name = worker.display_name();
                        next_idx += 1;

                        let (should_launch, patch) = {
                            let mut gate = self.delete_gate.lock().unwrap();
                            if let DeleteGate::Deleting(ref mut sess) = *gate {
                                if sess.cancel_requested || self.draining.load(Ordering::SeqCst) {
                                    (false, None)
                                } else {
                                    sess.current_account_id = Some(acc_id.clone());
                                    sess.current_account_name = Some(acc_name.clone());
                                    sess.current_email = None;
                                    sess.active_accounts.insert(
                                        acc_id.clone(),
                                        ActiveAccountProgress {
                                            account_id: acc_id.clone(),
                                            display_name: acc_name.clone(),
                                            stage: "syncing".into(),
                                            total: 0,
                                            processed: 0,
                                            count: 0,
                                            skipped: 0,
                                            failed: 0,
                                            current_email: None,
                                            retry_at: None,
                                        },
                                    );
                                    let active_n = sess.active_accounts.len();
                                    let msg = if active_n > 1 {
                                        format!(
                                            "正在并行同步 {active_n} 个账号以匹配未命中缓存的 {} 个邮箱（已完成 {synced_done} / {target_count}）",
                                            plan.unmatched.len()
                                        )
                                    } else {
                                        format!(
                                            "正在同步账号「{acc_name}」以匹配未命中缓存的 {} 个邮箱（{next_idx} / {target_count}）",
                                            plan.unmatched.len()
                                        )
                                    };
                                    (
                                        true,
                                        Some(IcloudDeleteProgress {
                                            state: None,
                                            stage: "syncing".into(),
                                            progress: 0.0,
                                            message: msg,
                                            result: sess.build_compact_result(false),
                                            blocks_update: None,
                                        }),
                                    )
                                }
                            } else {
                                (false, None)
                            }
                        };
                        if !should_launch {
                            break;
                        }
                        if let Some(p) = patch {
                            emit_raw(p);
                        }

                        let op_id_for_sync = operation_id.clone();
                        in_flight.push(async move {
                            let _ = worker.sync(op_id_for_sync).await;
                            acc_id
                        });
                    }

                    let Some(finished_acc_id) = in_flight.next().await else {
                        break;
                    };
                    synced_done += 1;
                    if !self.draining.load(Ordering::SeqCst) {
                        plan = self.plan_delete_from_addresses(&addresses);
                    }
                    let sync_done_patch = {
                        let mut gate = self.delete_gate.lock().unwrap();
                        if let DeleteGate::Deleting(ref mut sess) = *gate {
                            sess.active_accounts.remove(&finished_acc_id);
                            let will_spawn_more = in_flight.len() < concurrency
                                && next_idx < target_count
                                && !self.draining.load(Ordering::SeqCst)
                                && !cancel_flag.load(Ordering::SeqCst)
                                && !plan.unmatched.is_empty();
                            if !will_spawn_more && !sess.active_accounts.is_empty() {
                                let active_n = sess.active_accounts.len();
                                let msg = if active_n > 1 {
                                    format!(
                                        "正在并行同步 {active_n} 个账号以匹配未命中缓存的 {} 个邮箱（已完成 {synced_done} / {target_count}）",
                                        plan.unmatched.len()
                                    )
                                } else {
                                    let only_name = sess
                                        .active_accounts
                                        .values()
                                        .next()
                                        .map(|a| a.display_name.as_str())
                                        .unwrap_or("");
                                    format!(
                                        "正在同步账号「{only_name}」以匹配未命中缓存的 {} 个邮箱（已完成 {synced_done} / {target_count}）",
                                        plan.unmatched.len()
                                    )
                                };
                                Some(IcloudDeleteProgress {
                                    state: None,
                                    stage: if sess.cancel_requested {
                                        "cancelling"
                                    } else {
                                        "syncing"
                                    }
                                    .into(),
                                    progress: 0.0,
                                    message: msg,
                                    result: sess.build_compact_result(false),
                                    blocks_update: None,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    if let Some(p) = sync_done_patch {
                        emit_raw(p);
                    }
                }
            }
        }

        // 若在未命中同步阶段已收到排空/取消信号，排空优先报错，取消则立即收口并保留全部待删邮箱
        if self.draining.load(Ordering::SeqCst) {
            let patch = {
                let gate = self.delete_gate.lock().unwrap();
                if let DeleteGate::Deleting(ref sess) = *gate {
                    Some(IcloudDeleteProgress {
                        state: None,
                        stage: "cancelled".into(),
                        progress: 0.0,
                        message: "批量删除已停止".into(),
                        result: sess.build_compact_result(true),
                        blocks_update: Some(false),
                    })
                } else {
                    None
                }
            };
            if let Some(p) = patch {
                emit_raw(p);
            }
            return Err(CoreError::new(codes::CANCELLED, "批量删除已停止", false));
        }
        if cancel_flag.load(Ordering::SeqCst) {
            let cancel_msg = format!(
                "已停止批量删除：已删除 0 个，跳过 0 个，剩余 {} 个未处理",
                addresses.len()
            );
            let payload = json!({
                "ok": false,
                "cancelled": true,
                "count": 0,
                "skipped": 0,
                "failed": 0,
                "total": total,
                "processed": 0,
                "remainingEmails": addresses,
                "failedEmails": [],
                "unmatched": plan.unmatched,
                "accounts": [],
                "activeAccounts": [],
            });
            emit_raw(IcloudDeleteProgress {
                state: Some("cancelled".into()),
                stage: "cancelled".into(),
                progress: 0.0,
                message: cancel_msg,
                result: payload.clone(),
                blocks_update: Some(false),
            });
            return Ok(payload);
        }

        // 2. 构建统一执行队列（按账号分组顺序 + 最终未命中项），并以并发度 concurrency 并行删除不同账号
        let mut execution_order = Vec::with_capacity(total);
        for group in &plan.groups {
            execution_order.extend(group.emails.iter().cloned());
        }
        execution_order.extend(plan.unmatched.iter().cloned());
        {
            let mut gate = self.delete_gate.lock().unwrap();
            if let DeleteGate::Deleting(ref mut sess) = *gate {
                sess.execution_order = execution_order.clone();
                sess.active_accounts.clear();
            }
        }

        let gate_for_events = Arc::clone(&self.delete_gate);
        let user_cb_for_events = on_progress.clone();
        let make_worker_event_cb = move || -> WorkerDeleteEventFn {
            let gate_arc = Arc::clone(&gate_for_events);
            let user_cb = user_cb_for_events.clone();
            Arc::new(move |evt: WorkerDeleteEvent| {
                let patch_to_emit = {
                    let mut gate = gate_arc.lock().unwrap();
                    let DeleteGate::Deleting(ref mut sess) = *gate else {
                        return;
                    };
                    let mut force_emit = false;
                    let mut custom_stage: Option<&str> = None;
                    let msg: String;

                    match evt {
                        WorkerDeleteEvent::Syncing {
                            account_id,
                            display_name,
                            total: acc_total,
                        } => {
                            force_emit = true;
                            sess.current_account_id = Some(account_id.clone());
                            sess.current_account_name = Some(display_name.clone());
                            sess.current_email = None;
                            sess.active_accounts
                                .entry(account_id.clone())
                                .and_modify(|entry| {
                                    entry.display_name = display_name.clone();
                                    entry.stage = "syncing".into();
                                    entry.total = acc_total;
                                    entry.current_email = None;
                                    entry.retry_at = None;
                                })
                                .or_insert_with(|| ActiveAccountProgress {
                                    account_id,
                                    display_name: display_name.clone(),
                                    stage: "syncing".into(),
                                    total: acc_total,
                                    processed: 0,
                                    count: 0,
                                    skipped: 0,
                                    failed: 0,
                                    current_email: None,
                                    retry_at: None,
                                });
                            let active_n = sess.active_accounts.len();
                            let cooling_n = sess
                                .active_accounts
                                .values()
                                .filter(|a| a.stage == "cooldown")
                                .count();
                            let running_n = active_n.saturating_sub(cooling_n);
                            if active_n > 1 {
                                let names: Vec<&str> = sess
                                    .active_accounts
                                    .values()
                                    .filter(|a| a.stage != "cooldown")
                                    .map(|a| a.display_name.as_str())
                                    .collect();
                                let cool_suffix = if cooling_n > 0 {
                                    format!("，{cooling_n} 个冷却中")
                                } else {
                                    String::new()
                                };
                                msg = format!(
                                    "正在并行处理 {} 个账号（{}{}），已处理 {} / {}",
                                    running_n.max(1),
                                    names.join("、"),
                                    cool_suffix,
                                    sess.processed,
                                    sess.total
                                );
                            } else {
                                custom_stage = Some("syncing");
                                msg = format!(
                                    "正在同步账号「{}」列表，准备删除 {} 个邮箱",
                                    display_name, acc_total
                                );
                            }
                        }
                        WorkerDeleteEvent::Started {
                            account_id,
                            display_name,
                            total: acc_total,
                        } => {
                            force_emit = true;
                            sess.current_account_id = Some(account_id.clone());
                            sess.current_account_name = Some(display_name.clone());
                            sess.current_email = None;
                            if let Some(entry) = sess.active_accounts.get_mut(&account_id) {
                                entry.stage = "deleting".into();
                                entry.total = acc_total;
                                entry.retry_at = None;
                            }
                            let active_n = sess.active_accounts.len();
                            let cooling_n = sess
                                .active_accounts
                                .values()
                                .filter(|a| a.stage == "cooldown")
                                .count();
                            let running_n = active_n.saturating_sub(cooling_n);
                            msg = if active_n > 1 {
                                let cool_suffix = if cooling_n > 0 {
                                    format!("，{cooling_n} 个冷却中")
                                } else {
                                    String::new()
                                };
                                format!(
                                    "正在并行删除 {} 个账号{}，已删 {}，跳过 {}，失败 {}",
                                    running_n.max(1),
                                    cool_suffix,
                                    sess.count,
                                    sess.skipped,
                                    sess.failed
                                )
                            } else {
                                format!("开始在账号「{}」中删除 {} 个邮箱", display_name, acc_total)
                            };
                        }
                        WorkerDeleteEvent::ItemStarted {
                            account_id,
                            display_name,
                            email,
                            local_total,
                            local_processed,
                            local_count,
                            local_skipped,
                            local_failed,
                        } => {
                            sess.current_account_id = Some(account_id.clone());
                            sess.current_account_name = Some(display_name.clone());
                            sess.current_email = Some(email.clone());
                            if let Some(entry) = sess.active_accounts.get_mut(&account_id) {
                                entry.stage = "deleting".into();
                                entry.total = local_total;
                                entry.processed = local_processed;
                                entry.count = local_count;
                                entry.skipped = local_skipped;
                                entry.failed = local_failed;
                                entry.current_email = Some(email.clone());
                                entry.retry_at = None;
                            }
                            let active_n = sess.active_accounts.len();
                            let cooling_n = sess
                                .active_accounts
                                .values()
                                .filter(|a| a.stage == "cooldown")
                                .count();
                            let running_n = active_n.saturating_sub(cooling_n);
                            msg = if active_n > 1 {
                                let cool_suffix = if cooling_n > 0 {
                                    format!("，{cooling_n} 个冷却中")
                                } else {
                                    String::new()
                                };
                                format!(
                                    "并行处理 {} 个账号{}（最新 {}：{}）· 已删 {}，跳过 {}{}",
                                    running_n.max(1),
                                    cool_suffix,
                                    display_name,
                                    email,
                                    sess.count,
                                    sess.skipped,
                                    if sess.failed > 0 {
                                        format!("，失败 {}", sess.failed)
                                    } else {
                                        String::new()
                                    }
                                )
                            } else {
                                format!(
                                    "正在删除 {} / {}（{}）：{}（已删 {}，跳过 {}）",
                                    (sess.processed + sess.failed + 1).min(sess.total),
                                    sess.total,
                                    display_name,
                                    email,
                                    sess.count,
                                    sess.skipped
                                )
                            };
                        }
                        WorkerDeleteEvent::ItemResolved {
                            account_id,
                            display_name,
                            email,
                            deleted,
                            local_only,
                            local_total,
                            local_processed,
                            local_count,
                            local_skipped,
                            local_failed,
                        } => {
                            let newly_resolved = sess.resolved_emails.insert(email.clone());
                            if sess.failed_emails.remove(&email) {
                                sess.failed = sess.failed_emails.len();
                            }
                            if newly_resolved {
                                if deleted {
                                    sess.count += 1;
                                } else {
                                    sess.skipped += 1;
                                }
                                sess.processed = sess.count + sess.skipped;
                            }
                            sess.current_account_id = Some(account_id.clone());
                            sess.current_account_name = Some(display_name.clone());
                            sess.current_email = None;
                            if let Some(entry) = sess.active_accounts.get_mut(&account_id) {
                                entry.total = local_total;
                                entry.processed = local_processed;
                                entry.count = local_count;
                                entry.skipped = local_skipped;
                                entry.failed = local_failed;
                                entry.current_email = None;
                            }
                            // 大批量纯本地跳过严格节流，避免瞬间高频写 SQLite
                            if local_only
                                && sess.total > LARGE_BATCH_THRESHOLD
                                && sess
                                    .last_progress_emit
                                    .is_some_and(|t| t.elapsed() < LARGE_BATCH_PROGRESS_THROTTLE)
                            {
                                return;
                            }
                            let active_n = sess.active_accounts.len();
                            let cooling_n = sess
                                .active_accounts
                                .values()
                                .filter(|a| a.stage == "cooldown")
                                .count();
                            let running_n = active_n.saturating_sub(cooling_n);
                            msg = if active_n > 1 {
                                let cool_suffix = if cooling_n > 0 {
                                    format!("，{cooling_n} 个冷却中")
                                } else {
                                    String::new()
                                };
                                format!(
                                    "并行删除中（{} 个账号活跃{}）：已处理 {} / {}（已删 {}，跳过 {}{}）",
                                    running_n.max(1),
                                    cool_suffix,
                                    sess.processed,
                                    sess.total,
                                    sess.count,
                                    sess.skipped,
                                    if sess.failed > 0 {
                                        format!("，失败 {}", sess.failed)
                                    } else {
                                        String::new()
                                    }
                                )
                            } else {
                                format!(
                                    "已处理 {} / {}（{}：已删 {}，跳过 {}）",
                                    sess.processed,
                                    sess.total,
                                    display_name,
                                    sess.count,
                                    sess.skipped
                                )
                            };
                        }
                        WorkerDeleteEvent::ItemFailed {
                            account_id,
                            display_name,
                            email,
                            reason,
                            local_total,
                            local_processed,
                            local_count,
                            local_skipped,
                            local_failed,
                        } => {
                            force_emit = true;
                            sess.failed_emails.insert(email.clone());
                            sess.failed = sess.failed_emails.len();
                            sess.last_item_error =
                                Some((account_id.clone(), display_name.clone(), reason.clone()));
                            sess.current_account_id = Some(account_id.clone());
                            sess.current_account_name = Some(display_name.clone());
                            sess.current_email = None;
                            if let Some(entry) = sess.active_accounts.get_mut(&account_id) {
                                entry.total = local_total;
                                entry.processed = local_processed;
                                entry.count = local_count;
                                entry.skipped = local_skipped;
                                entry.failed = local_failed;
                                entry.current_email = None;
                            }
                            msg = format!(
                                "账号「{}」删除 {} 失败已自动跳过继续（{}）",
                                display_name, email, reason
                            );
                        }
                        WorkerDeleteEvent::CooldownWaiting {
                            account_id,
                            display_name,
                            retry_at,
                            reason,
                            local_total,
                            local_processed,
                            local_count,
                            local_skipped,
                            local_failed,
                        } => {
                            force_emit = true;
                            sess.current_account_id = Some(account_id.clone());
                            sess.current_account_name = Some(display_name.clone());
                            sess.current_email = None;
                            sess.active_accounts
                                .entry(account_id.clone())
                                .and_modify(|entry| {
                                    entry.display_name = display_name.clone();
                                    entry.stage = "cooldown".into();
                                    entry.total = local_total;
                                    entry.processed = local_processed;
                                    entry.count = local_count;
                                    entry.skipped = local_skipped;
                                    entry.failed = local_failed;
                                    entry.current_email = None;
                                    entry.retry_at = retry_at.clone();
                                })
                                .or_insert_with(|| ActiveAccountProgress {
                                    account_id: account_id.clone(),
                                    display_name: display_name.clone(),
                                    stage: "cooldown".into(),
                                    total: local_total,
                                    processed: local_processed,
                                    count: local_count,
                                    skipped: local_skipped,
                                    failed: local_failed,
                                    current_email: None,
                                    retry_at: retry_at.clone(),
                                });
                            let cooling_n = sess
                                .active_accounts
                                .values()
                                .filter(|a| a.stage == "cooldown")
                                .count();
                            let running_n = sess.active_accounts.len().saturating_sub(cooling_n);
                            msg = if running_n == 0 {
                                if cooling_n > 1 {
                                    format!(
                                        "{cooling_n} 个账号均触发限流，已进入冷却等待，冷却结束后将自动继续删除剩余 {} 个邮箱（已删 {}，跳过 {}）",
                                        sess.total.saturating_sub(sess.processed),
                                        sess.count,
                                        sess.skipped
                                    )
                                } else {
                                    format!(
                                        "账号「{display_name}」触发限流，已进入冷却等待，冷却结束后将自动继续（{reason}）"
                                    )
                                }
                            } else {
                                format!(
                                    "账号「{display_name}」已进入冷却等待（{running_n} 个账号仍在删除，{cooling_n} 个冷却中；已删 {}，跳过 {}）",
                                    sess.count, sess.skipped
                                )
                            };
                        }
                    }

                    if !force_emit
                        && sess.total > LARGE_BATCH_THRESHOLD
                        && sess
                            .last_progress_emit
                            .is_some_and(|t| t.elapsed() < LARGE_BATCH_PROGRESS_THROTTLE)
                    {
                        return;
                    }
                    sess.last_progress_emit = Some(Instant::now());

                    let stage = if sess.cancel_requested || sess.cancel_flag.load(Ordering::SeqCst)
                    {
                        "cancelling"
                    } else if let Some(st) = custom_stage {
                        st
                    } else if !sess.active_accounts.is_empty()
                        && sess.active_accounts.values().all(|a| a.stage == "cooldown")
                    {
                        "cooldown"
                    } else if !sess.active_accounts.is_empty()
                        && sess.active_accounts.values().all(|a| a.stage == "syncing")
                    {
                        "syncing"
                    } else {
                        "deleting"
                    };

                    Some(IcloudDeleteProgress {
                        state: None,
                        stage: stage.into(),
                        progress: sess.progress_ratio(),
                        message: msg,
                        result: sess.build_compact_result(false),
                        blocks_update: None,
                    })
                };

                if let (Some(cb), Some(patch)) = (user_cb.as_ref(), patch_to_emit) {
                    cb(patch);
                }
            }) as WorkerDeleteEventFn
        };

        let group_count = plan.groups.len();
        let mut account_results_by_idx: Vec<Option<Value>> = vec![None; group_count];
        let mut account_errors: Vec<(usize, String, String, CoreError)> = Vec::new();
        let mut next_group_idx = 0usize;
        let mut in_flight = FuturesUnordered::new();
        let slot_sem = Arc::new(Semaphore::new(concurrency));
        let mut pending_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;

        loop {
            if self.draining.load(Ordering::SeqCst) || cancel_flag.load(Ordering::SeqCst) {
                pending_permit = None;
            }
            while next_group_idx < group_count
                && !self.draining.load(Ordering::SeqCst)
                && !cancel_flag.load(Ordering::SeqCst)
            {
                let Some(permit) = pending_permit
                    .take()
                    .or_else(|| Arc::clone(&slot_sem).try_acquire_owned().ok())
                else {
                    break;
                };
                let group_idx = next_group_idx;
                next_group_idx += 1;
                let group = plan.groups[group_idx].clone();
                let worker = match self.get_worker(&group.account_id) {
                    Ok(w) => w,
                    Err(err) => {
                        pending_permit = Some(permit);
                        {
                            let mut gate = self.delete_gate.lock().unwrap();
                            if let DeleteGate::Deleting(ref mut sess) = *gate {
                                for em in &group.emails {
                                    if !sess.resolved_emails.contains(em.as_str()) {
                                        sess.failed_emails.insert(em.clone());
                                    }
                                }
                                sess.failed = sess.failed_emails.len();
                            }
                        }
                        account_results_by_idx[group_idx] = Some(json!({
                            "accountId": group.account_id,
                            "displayName": group.display_name,
                            "total": group.emails.len(),
                            "processed": 0,
                            "count": 0,
                            "skipped": 0,
                            "failed": group.emails.len(),
                            "error": err.message,
                        }));
                        account_errors.push((group_idx, group.account_id, group.display_name, err));
                        continue;
                    }
                };

                let registered = {
                    let mut gate = self.delete_gate.lock().unwrap();
                    if let DeleteGate::Deleting(ref mut sess) = *gate {
                        if sess.cancel_requested || self.draining.load(Ordering::SeqCst) {
                            false
                        } else {
                            sess.active_delete_workers
                                .insert(group.account_id.clone(), Arc::clone(&worker));
                            true
                        }
                    } else {
                        false
                    }
                };
                if !registered {
                    drop(permit);
                    break;
                }

                let op_id = operation_id.clone();
                let cancel_for_worker = Arc::clone(&cancel_flag);
                let cancel_notify_for_worker = Arc::clone(&cancel_notify);
                let sem_for_worker = Arc::clone(&slot_sem);
                let on_event = make_worker_event_cb();
                in_flight.push(async move {
                    let outcome = worker
                        .delete_batch_for_multi(
                            &group.emails,
                            op_id,
                            WorkerDeleteBatchContext {
                                cancel_flag: cancel_for_worker,
                                cancel_notify: cancel_notify_for_worker,
                                slot_semaphore: Some(sem_for_worker),
                                initial_permit: Some(permit),
                                on_event: Some(on_event),
                                on_standalone_progress: None,
                            },
                        )
                        .await;
                    (group_idx, group, outcome)
                });
            }

            if self.draining.load(Ordering::SeqCst) || cancel_flag.load(Ordering::SeqCst) {
                pending_permit = None;
            }

            let finished_item = if next_group_idx < group_count
                && !self.draining.load(Ordering::SeqCst)
                && !cancel_flag.load(Ordering::SeqCst)
                && !in_flight.is_empty()
            {
                let cancel_notified = cancel_notify.notified();
                tokio::pin!(cancel_notified);
                cancel_notified.as_mut().enable();
                if self.draining.load(Ordering::SeqCst) || cancel_flag.load(Ordering::SeqCst) {
                    continue;
                }
                tokio::select! {
                    biased;
                    done = in_flight.next() => done,
                    permit_res = Arc::clone(&slot_sem).acquire_owned() => {
                        if let Ok(permit) = permit_res {
                            pending_permit = Some(permit);
                        }
                        continue;
                    }
                    _ = &mut cancel_notified => {
                        continue;
                    }
                }
            } else {
                in_flight.next().await
            };

            let Some((group_idx, group, outcome_res)) = finished_item else {
                break;
            };

            let post_finish_patch = {
                let mut gate = self.delete_gate.lock().unwrap();
                let DeleteGate::Deleting(ref mut sess) = *gate else {
                    continue;
                };
                sess.active_delete_workers.remove(&group.account_id);
                let finished_active = sess.active_accounts.remove(&group.account_id);

                match outcome_res {
                    Ok(outcome) => {
                        for fe in &outcome.failed_emails {
                            if !sess.resolved_emails.contains(fe.as_str()) {
                                sess.failed_emails.insert(fe.clone());
                            }
                        }
                        // 若该账号触发熔断提前终止，将该账号未处理项记入失败集以便精确统计与重试
                        if let Some(ref reason) = outcome.account_error {
                            for rem in &outcome.remaining_emails {
                                if !sess.resolved_emails.contains(rem.as_str()) {
                                    sess.failed_emails.insert(rem.clone());
                                }
                            }
                            account_errors.push((
                                group_idx,
                                group.account_id.clone(),
                                group.display_name.clone(),
                                CoreError::internal(reason.clone()),
                            ));
                        }
                        sess.failed = sess.failed_emails.len();
                        let acc_failed = group.emails.len().saturating_sub(outcome.processed);
                        account_results_by_idx[group_idx] = Some(json!({
                            "accountId": group.account_id,
                            "displayName": group.display_name,
                            "total": group.emails.len(),
                            "processed": outcome.processed,
                            "count": outcome.count,
                            "skipped": outcome.skipped,
                            "failed": if outcome.cancelled { outcome.failed } else { acc_failed },
                            "error": outcome.account_error,
                        }));
                    }
                    Err(err) => {
                        // 单账号失败（如登录过期/429/浏览器故障）：隔离故障，绝不中断其他并行账号
                        let mut unresolved_in_group = 0usize;
                        for em in &group.emails {
                            if !sess.resolved_emails.contains(em.as_str()) {
                                sess.failed_emails.insert(em.clone());
                                unresolved_in_group += 1;
                            }
                        }
                        sess.failed = sess.failed_emails.len();
                        let fallback_processed =
                            group.emails.len().saturating_sub(unresolved_in_group);
                        let (acc_processed, acc_count, acc_skipped) = finished_active
                            .as_ref()
                            .map(|a| (a.processed, a.count, a.skipped))
                            .unwrap_or((fallback_processed, fallback_processed, 0));
                        account_results_by_idx[group_idx] = Some(json!({
                            "accountId": group.account_id,
                            "displayName": group.display_name,
                            "total": group.emails.len(),
                            "processed": acc_processed,
                            "count": acc_count,
                            "skipped": acc_skipped,
                            "failed": unresolved_in_group,
                            "error": err.message,
                        }));
                        account_errors.push((
                            group_idx,
                            group.account_id.clone(),
                            group.display_name.clone(),
                            err,
                        ));
                    }
                }

                sess.current_email = None;
                if !sess.active_accounts.is_empty() {
                    let cooling_n = sess
                        .active_accounts
                        .values()
                        .filter(|a| a.stage == "cooldown")
                        .count();
                    let running_n = sess.active_accounts.len().saturating_sub(cooling_n);
                    let next_stage =
                        if sess.cancel_requested || sess.cancel_flag.load(Ordering::SeqCst) {
                            "cancelling"
                        } else if running_n == 0 && cooling_n > 0 {
                            "cooldown"
                        } else if sess.active_accounts.values().all(|a| a.stage == "syncing") {
                            "syncing"
                        } else {
                            "deleting"
                        };
                    let msg = if running_n == 0 && cooling_n > 0 {
                        format!(
                            "账号「{}」已结束，其余 {} 个账号正在冷却等待自动继续（已删 {}，跳过 {}{}）",
                            group.display_name,
                            cooling_n,
                            sess.count,
                            sess.skipped,
                            if sess.failed > 0 {
                                format!("，失败 {}", sess.failed)
                            } else {
                                String::new()
                            }
                        )
                    } else {
                        let cool_suffix = if cooling_n > 0 {
                            format!("，{cooling_n} 个冷却中")
                        } else {
                            String::new()
                        };
                        format!(
                            "账号「{}」已结束，仍有 {} 个账号并行删除中{}（已删 {}，跳过 {}{}）",
                            group.display_name,
                            running_n.max(1),
                            cool_suffix,
                            sess.count,
                            sess.skipped,
                            if sess.failed > 0 {
                                format!("，失败 {}", sess.failed)
                            } else {
                                String::new()
                            }
                        )
                    };
                    Some(IcloudDeleteProgress {
                        state: None,
                        stage: next_stage.into(),
                        progress: sess.progress_ratio(),
                        message: msg,
                        result: sess.build_compact_result(false),
                        blocks_update: None,
                    })
                } else {
                    None
                }
            };

            if let Some(patch) = post_finish_patch {
                emit_raw(patch);
            }
        }

        let account_results: Vec<Value> = account_results_by_idx.into_iter().flatten().collect();
        account_errors.sort_by_key(|(idx, _, _, _)| *idx);

        // 3. 排空/停机优先返回 CANCELLED 错误，并在退出前刷新一次包含完整 remainingEmails 的进度快照
        if self.draining.load(Ordering::SeqCst) {
            let drain_patch = {
                let gate = self.delete_gate.lock().unwrap();
                if let DeleteGate::Deleting(ref sess) = *gate {
                    let mut result = sess.build_compact_result(true);
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert("unmatched".into(), json!(plan.unmatched));
                        obj.insert("accounts".into(), json!(account_results));
                    }
                    Some(IcloudDeleteProgress {
                        state: None,
                        stage: "cancelled".into(),
                        progress: if total > 0 {
                            sess.processed as f64 / total as f64
                        } else {
                            0.0
                        },
                        message: "批量删除已停止".into(),
                        result,
                        blocks_update: Some(false),
                    })
                } else {
                    None
                }
            };
            if let Some(p) = drain_patch {
                emit_raw(p);
            }
            return Err(CoreError::new(codes::CANCELLED, "批量删除已停止", false));
        }

        // 4. 中途取消收口：保留全部未解决（含未开始与已失败）邮箱
        if cancel_flag.load(Ordering::SeqCst) {
            let (
                total_count,
                total_skipped,
                total_failed,
                total_processed,
                remaining_emails,
                failed_emails,
            ) = {
                let gate = self.delete_gate.lock().unwrap();
                if let DeleteGate::Deleting(ref sess) = *gate {
                    (
                        sess.count,
                        sess.skipped,
                        sess.failed,
                        sess.processed,
                        sess.build_remaining_emails(),
                        sess.build_failed_emails(),
                    )
                } else {
                    (0, 0, 0, 0, addresses.clone(), Vec::new())
                }
            };
            if !remaining_emails.is_empty() {
                let cancel_msg = format!(
                    "已停止批量删除：已删除 {} 个，跳过 {} 个，剩余 {} 个未处理",
                    total_count,
                    total_skipped,
                    remaining_emails.len()
                );
                let payload = json!({
                    "ok": false,
                    "cancelled": true,
                    "count": total_count,
                    "skipped": total_skipped,
                    "failed": total_failed,
                    "total": total,
                    "processed": total_processed,
                    "remainingCount": remaining_emails.len(),
                    "remainingEmails": remaining_emails,
                    "failedEmails": failed_emails,
                    "unmatched": plan.unmatched,
                    "accounts": account_results,
                    "activeAccounts": [],
                });
                emit_raw(IcloudDeleteProgress {
                    state: Some("cancelled".into()),
                    stage: "cancelled".into(),
                    progress: if total > 0 {
                        total_processed as f64 / total as f64
                    } else {
                        0.0
                    },
                    message: cancel_msg,
                    result: payload.clone(),
                    blocks_update: Some(false),
                });
                return Ok(payload);
            }
        }

        // 5. 最终未命中任何账号的邮箱计为 skipped
        let (
            total_count,
            total_skipped,
            total_processed,
            remaining_emails,
            failed_emails,
            last_item_error,
        ) = {
            let mut gate = self.delete_gate.lock().unwrap();
            if let DeleteGate::Deleting(ref mut sess) = *gate {
                for em in &plan.unmatched {
                    if sess.resolved_emails.insert(em.clone()) {
                        sess.skipped += 1;
                    }
                }
                sess.processed = sess.count + sess.skipped;
                sess.failed = sess.failed_emails.len();
                (
                    sess.count,
                    sess.skipped,
                    sess.processed,
                    sess.build_remaining_emails(),
                    sess.build_failed_emails(),
                    sess.last_item_error.clone(),
                )
            } else {
                (
                    0,
                    plan.unmatched.len(),
                    plan.unmatched.len(),
                    Vec::new(),
                    Vec::new(),
                    None,
                )
            }
        };

        // 6. 若存在失败账号或失败邮箱：所有其他账号均已完整执行完毕，此处统一落终态进度（携带完整 remainingEmails）并返回错误供一键续删
        if !remaining_emails.is_empty() || !account_errors.is_empty() {
            let (first_acc_id, first_acc_name, final_err) = if account_errors.len() == 1 {
                let (_, aid, aname, err) = account_errors.remove(0);
                let normalized_err = if err.code == codes::CANCELLED {
                    CoreError::internal(err.message)
                } else {
                    err
                };
                (Some(aid), Some(aname), normalized_err)
            } else if !account_errors.is_empty() {
                let first_aid = account_errors[0].1.clone();
                let first_aname = account_errors[0].2.clone();
                let reasons: Vec<String> = account_errors
                    .iter()
                    .map(|(_, _, name, err)| format!("{}：{}", name, err.message))
                    .collect();
                let summary = format!(
                    "批量删除部分未完成：已删除 {} 个，跳过 {} 个，剩余 {} 个失败（{}）",
                    total_count,
                    total_skipped,
                    remaining_emails.len(),
                    reasons.join("；")
                );
                (
                    Some(first_aid),
                    Some(first_aname),
                    CoreError::internal(summary),
                )
            } else if let Some((aid, aname, reason)) = last_item_error {
                let summary = format!(
                    "部分邮箱删除失败：已删除 {} 个，跳过 {} 个，剩余 {} 个失败（{}：{}）",
                    total_count,
                    total_skipped,
                    remaining_emails.len(),
                    aname,
                    reason
                );
                (Some(aid), Some(aname), CoreError::internal(summary))
            } else {
                let summary = format!(
                    "部分邮箱删除失败：已删除 {} 个，跳过 {} 个，剩余 {} 个失败（已自动跳过继续，可直接重试剩余项）",
                    total_count,
                    total_skipped,
                    remaining_emails.len()
                );
                (None, None, CoreError::internal(summary))
            };

            let payload = json!({
                "ok": false,
                "count": total_count,
                "skipped": total_skipped,
                "failed": remaining_emails.len(),
                "total": total,
                "processed": total_processed,
                "remainingCount": remaining_emails.len(),
                "currentAccountId": first_acc_id,
                "currentAccountName": first_acc_name,
                "currentEmail": Value::Null,
                "remainingEmails": remaining_emails,
                "failedEmails": failed_emails,
                "unmatched": plan.unmatched,
                "accounts": account_results,
                "activeAccounts": [],
            });
            emit_raw(IcloudDeleteProgress {
                state: None,
                stage: "failed".into(),
                progress: if total > 0 {
                    total_processed as f64 / total as f64
                } else {
                    0.0
                },
                message: final_err.message.clone(),
                result: payload,
                blocks_update: Some(false),
            });
            return Err(final_err);
        }

        let done_msg = format!(
            "删除完成：已删除 {total_count} 个，跳过 {total_skipped} 个（本地和云端均未找到）"
        );
        let payload = json!({
            "ok": true,
            "count": total_count,
            "skipped": total_skipped,
            "failed": 0,
            "total": total,
            "processed": total_processed,
            "remainingCount": 0,
            "remainingEmails": [],
            "failedEmails": [],
            "unmatched": plan.unmatched,
            "accounts": account_results,
            "activeAccounts": [],
        });
        emit_raw(IcloudDeleteProgress {
            state: None,
            stage: "complete".into(),
            progress: 1.0,
            message: done_msg,
            result: payload.clone(),
            blocks_update: None,
        });
        Ok(payload)
    }
}

fn sorted_workers_snapshot(
    workers: &Arc<Mutex<BTreeMap<String, Arc<IcloudAccountWorker>>>>,
) -> Vec<Arc<IcloudAccountWorker>> {
    let mut list: Vec<Arc<IcloudAccountWorker>> =
        workers.lock().unwrap().values().cloned().collect();
    list.sort_by(|a, b| {
        a.sort_order()
            .cmp(&b.sort_order())
            .then_with(|| a.created_at().cmp(&b.created_at()))
            .then_with(|| a.account_id().cmp(b.account_id()))
    });
    list
}

fn build_overview(
    workers: &Arc<Mutex<BTreeMap<String, Arc<IcloudAccountWorker>>>>,
    global_config: &Arc<Mutex<IcloudGlobalConfig>>,
) -> IcloudOverviewDto {
    let accounts = sorted_workers_snapshot(workers)
        .into_iter()
        .map(|w| w.state())
        .collect();
    let global_config = global_config.lock().unwrap().to_dto();
    IcloudOverviewDto {
        accounts,
        global_config,
    }
}

fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn validate_local_update_patch(
    usage: Option<&str>,
    local_note: Option<&str>,
) -> Result<(), CoreError> {
    if let Some(u) = usage {
        if !matches!(u, "unknown" | "unused" | "used") {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
    }
    if let Some(note) = local_note {
        if note.chars().count() > 2000 {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
    }
    if usage.is_none() && local_note.is_none() {
        return Err(CoreError::validation("无效的邮箱属性更新"));
    }
    Ok(())
}

struct ExclusiveGuard {
    busy: Arc<AtomicBool>,
}

impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::SeqCst);
    }
}

fn busy_error() -> CoreError {
    CoreError::new(
        codes::RESOURCE_BUSY,
        "iCloud 正在处理另一项操作，请稍后重试",
        true,
    )
}

fn is_needs_login(data: &IcloudStoredData) -> bool {
    data.account_key.is_none() || matches!(data.status.as_str(), "needs_login" | "not_logged_in")
}

fn has_pending_reconcile(data: &IcloudStoredData) -> bool {
    data.pending_create.is_some() || data.pending_delete.is_some()
}

fn clear_expired_cooldown(data: &mut IcloudStoredData, now: i64) {
    if data.cooldown_until.is_some_and(|c| c <= now) {
        data.cooldown_until = None;
        if data.status == "cooldown" {
            data.status = "idle".into();
        }
    }
}

fn resolve_resting_status(
    data: &IcloudStoredData,
    cfg: &IcloudEffectiveConfig,
    now: i64,
) -> String {
    if data.account_key.is_none() {
        "not_logged_in".into()
    } else if has_pending_reconcile(data) {
        "uncertain".into()
    } else if is_email_cap_reached(&data.emails, cfg.max_email_count) {
        "cap_reached".into()
    } else if data.cooldown_until.unwrap_or(0) > now {
        "cooldown".into()
    } else {
        "idle".into()
    }
}

fn can_auto_reconcile(data: &IcloudStoredData, cfg: &IcloudEffectiveConfig) -> bool {
    cfg.enabled
        && !is_needs_login(data)
        && has_pending_reconcile(data)
        && data.next_run_at.is_some()
}

fn can_auto_schedule(data: &IcloudStoredData, cfg: &IcloudEffectiveConfig) -> bool {
    cfg.enabled
        && !is_needs_login(data)
        && !has_pending_reconcile(data)
        && !is_email_cap_reached(&data.emails, cfg.max_email_count)
}

fn compute_next_reconcile_at(
    data: &IcloudStoredData,
    cfg: &IcloudEffectiveConfig,
    now: i64,
) -> i64 {
    let shift = data.failures.max(1).saturating_sub(1).min(3);
    let retry_minutes = (5u32 << shift).min(cfg.interval_minutes);
    data.cooldown_until
        .unwrap_or(0)
        .max(now + i64::from(retry_minutes) * 60_000)
}

fn compute_next_schedule_at(data: &IcloudStoredData, cfg: &IcloudEffectiveConfig, now: i64) -> i64 {
    (now + i64::from(cfg.interval_minutes) * 60_000)
        .max(next_allowed_create_with_mode(data, &cfg.mode, now))
}

fn remember_cooldown(data: &mut IcloudStoredData, err: &IcloudError, now: i64) {
    if matches!(err.kind.as_str(), "rate_limit" | "limit") {
        let target = err.retry_at.unwrap_or(now + HOUR_MS);
        data.cooldown_until = Some(data.cooldown_until.unwrap_or(0).max(target));
    }
}

fn record_history(
    data: &mut IcloudStoredData,
    now: i64,
    action: &str,
    outcome: &str,
    message: &str,
) {
    let entry = IcloudHistoryEntryDto {
        at: ms_to_iso(Some(now)).unwrap_or_else(|| "1970-01-01T00:00:00Z".into()),
        action: action.to_string(),
        outcome: outcome.to_string(),
        message: message.to_string(),
    };
    data.history.insert(0, entry);
    data.history.truncate(50);
    data.last_message = message.to_string();
}

fn load_account_stored_data(
    repo: &Arc<Mutex<KeeperRepository>>,
    account_id: &str,
) -> IcloudStoredData {
    let raw = repo
        .lock()
        .ok()
        .and_then(|r| r.get_icloud_account(account_id).ok().flatten())
        .map(|row| row.data_json);
    match raw {
        Some(json_str) => serde_json::from_str::<IcloudStoredData>(&json_str).unwrap_or_default(),
        None => IcloudStoredData::default(),
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_account_row_persisted(
    repo: &Arc<Mutex<KeeperRepository>>,
    account_id: &str,
    display_name: &str,
    sort_order: i64,
    profile_rel: &str,
    created_at: i64,
    updated_at: i64,
    data: &IcloudStoredData,
) -> Result<(), IcloudError> {
    let json_str = serde_json::to_string(data)
        .map_err(|e| IcloudError::new("service", format!("序列化 iCloud 状态失败：{e}")))?;
    let r = repo
        .lock()
        .map_err(|_| IcloudError::new("service", "存储锁已损坏，未提交操作"))?;
    let updated = r
        .update_icloud_account_data_json(account_id, &json_str, updated_at)
        .map_err(|e| IcloudError::new("service", format!("写入 iCloud 持久化状态失败：{e}")))?;
    if !updated {
        r.upsert_icloud_account(&IcloudAccountRow {
            id: account_id.to_string(),
            display_name: display_name.to_string(),
            sort_order,
            profile_rel: profile_rel.to_string(),
            data_json: json_str,
            created_at,
            updated_at,
        })
        .map_err(|e| IcloudError::new("service", format!("初始化 iCloud 账号记录失败：{e}")))?;
    }
    Ok(())
}

fn is_fatal_account_delete_error(err: &IcloudError, explicit_stop: bool) -> bool {
    matches!(
        err.kind.as_str(),
        "auth" | "account" | "rate_limit" | "limit" | "storage" | "validation"
    ) || (err.kind == "cancelled" && explicit_stop)
}

async fn wait_for_delete_cooldown(
    duration: Duration,
    stopping: &AtomicBool,
    cancel_token: &CancellationToken,
    cancel_flag: &AtomicBool,
    cancel_notify: &Notify,
) -> Result<(), &'static str> {
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        let notified = cancel_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if stopping.load(Ordering::SeqCst) || cancel_token.is_cancelled() {
            return Err("draining");
        }
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled");
        }
        tokio::select! {
            _ = &mut sleep => {
                if stopping.load(Ordering::SeqCst) || cancel_token.is_cancelled() {
                    return Err("draining");
                }
                if cancel_flag.load(Ordering::SeqCst) {
                    return Err("cancelled");
                }
                return Ok(());
            }
            _ = &mut notified => {}
            _ = cancel_token.cancelled() => return Err("draining"),
        }
    }
}

async fn acquire_delete_slot_permit(
    sem: &Arc<Semaphore>,
    stopping: &AtomicBool,
    cancel_token: &CancellationToken,
    cancel_flag: &AtomicBool,
    cancel_notify: &Notify,
) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
    loop {
        let notified = cancel_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if stopping.load(Ordering::SeqCst) || cancel_token.is_cancelled() {
            return Err("draining");
        }
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled");
        }
        tokio::select! {
            res = Arc::clone(sem).acquire_owned() => {
                match res {
                    Ok(permit) => {
                        if stopping.load(Ordering::SeqCst) || cancel_token.is_cancelled() {
                            drop(permit);
                            return Err("draining");
                        }
                        if cancel_flag.load(Ordering::SeqCst) {
                            drop(permit);
                            return Err("cancelled");
                        }
                        return Ok(permit);
                    }
                    Err(_) => return Err("draining"),
                }
            }
            _ = &mut notified => {}
            _ = cancel_token.cancelled() => return Err("draining"),
        }
    }
}

fn reconcile_pending_after_sync(
    d: &mut IcloudStoredData,
    remote_count: usize,
    global: &IcloudGlobalConfig,
    now: i64,
) -> bool {
    let mut resolved = false;
    if let Some(remaining) = d.pending_delete.take() {
        let msg = format!("邮箱仍在云端：{}，可重新发起删除", remaining.email);
        record_history(d, now, "delete", "remaining", &msg);
        resolved = true;
    }
    if let Some(absent) = d.pending_create.take() {
        let email = absent.email.clone();
        d.remember_recent_submitted(absent, now);
        let msg = format!(
            "已同步 {} 个 iCloud 邮箱；云端未找到待核对地址 {}，已清除待核对标记",
            remote_count, email
        );
        record_history(d, now, "reconcile", "ok", &msg);
        resolved = true;
    }
    if resolved {
        let cfg = d.effective_config(global);
        d.status = resolve_resting_status(d, &cfg, now);
        if can_auto_schedule(d, &cfg) {
            d.next_run_at = Some(compute_next_schedule_at(d, &cfg, now));
        } else {
            d.next_run_at = None;
        }
    }
    resolved
}

fn save_account_stored_data(
    repo: &Arc<Mutex<KeeperRepository>>,
    account_id: &str,
    data: &IcloudStoredData,
    updated_at: i64,
) -> Result<(), IcloudError> {
    let r = repo
        .lock()
        .map_err(|_| IcloudError::new("storage", "存储锁已损坏，未提交操作"))?;
    save_account_stored_data_locked(&r, account_id, data, updated_at)
}

fn save_account_stored_data_locked(
    repo: &KeeperRepository,
    account_id: &str,
    data: &IcloudStoredData,
    updated_at: i64,
) -> Result<(), IcloudError> {
    let json_str = serde_json::to_string(data)
        .map_err(|e| IcloudError::new("storage", format!("序列化 iCloud 状态失败：{e}")))?;
    let updated = repo
        .update_icloud_account_data_json(account_id, &json_str, updated_at)
        .map_err(|e| IcloudError::new("storage", format!("写入 iCloud 持久化意图失败：{e}")))?;
    if !updated {
        return Err(IcloudError::new(
            "storage",
            format!("iCloud 账号 {account_id} 已不存在，未保存状态"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize};

    use crate::browser::icloud::browser::{BoxFuture, ICLOUD_PROFILE_REL, ICLOUD_RESOURCE_ID};
    use crate::cdp::HeadlessIdentityCache;
    use crate::dto::{IcloudEmailDto, IcloudUpdateLocalItem};
    use crate::network::ProxyManager;
    use crate::storage::sealing::{MasterKey, SealingBox};

    type DeleteScript = std::collections::VecDeque<Result<(), (IcloudError, bool)>>;
    type OnDeleteEnterFn = Arc<dyn Fn(&str) + Send + Sync>;

    struct MockRemote {
        account_key: String,
        equivalent_account_keys: Vec<String>,
        detected_site: Option<String>,
        emails: Vec<IcloudEmailDto>,
        launches: usize,
        launch_routes: Vec<(bool, Option<String>)>,
        closes: usize,
        creates: usize,
        syncs: usize,
        deletes: Vec<(String, String)>,
        create_error: Option<IcloudError>,
        hide_next_list_email: Option<String>,
        sync_error: Option<IcloudError>,
        sync_errors_queue: std::collections::VecDeque<IcloudError>,
        delete_scripts: HashMap<String, DeleteScript>,
        create_delay_ms: u64,
        sync_delay_ms: u64,
        delete_delay_ms: u64,
        on_create_enter: Option<Arc<dyn Fn() + Send + Sync>>,
        on_create_exit: Option<Arc<dyn Fn() + Send + Sync>>,
        on_sync_enter: Option<Arc<dyn Fn() + Send + Sync>>,
        on_sync_exit: Option<Arc<dyn Fn() + Send + Sync>>,
        on_delete_enter: Option<OnDeleteEnterFn>,
        on_delete_exit: Option<OnDeleteEnterFn>,
    }

    impl MockRemote {
        fn new(account_key: impl Into<String>, emails: Vec<IcloudEmailDto>) -> Self {
            Self {
                account_key: account_key.into(),
                equivalent_account_keys: Vec::new(),
                detected_site: None,
                emails,
                launches: 0,
                launch_routes: Vec::new(),
                closes: 0,
                creates: 0,
                syncs: 0,
                deletes: Vec::new(),
                create_error: None,
                hide_next_list_email: None,
                sync_error: None,
                sync_errors_queue: std::collections::VecDeque::new(),
                delete_scripts: HashMap::new(),
                create_delay_ms: 0,
                sync_delay_ms: 0,
                delete_delay_ms: 0,
                on_create_enter: None,
                on_create_exit: None,
                on_sync_enter: None,
                on_sync_exit: None,
                on_delete_enter: None,
                on_delete_exit: None,
            }
        }
    }

    struct MockDriver {
        remote: Arc<Mutex<MockRemote>>,
        hooks: IcloudBrowserHooks,
        clock: ClockFn,
        seq: AtomicU64,
    }

    impl IcloudBrowserDriver for MockDriver {
        fn launch<'a>(
            &'a self,
            config: IcloudStoredConfig,
            headed: bool,
            _operation_id: Option<String>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<(), IcloudError>> {
            Box::pin(async move {
                let mut remote = self.remote.lock().unwrap();
                remote.launches += 1;
                remote.launch_routes.push((headed, config.proxy_id));
                Ok(())
            })
        }

        fn open_login<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
            Box::pin(async { Ok(()) })
        }

        fn sync<'a>(&'a self) -> BoxFuture<'a, Result<IcloudListSnapshot, IcloudError>> {
            Box::pin(async move {
                let (delay_ms, on_sync, on_exit) = {
                    let r = self.remote.lock().unwrap();
                    (
                        r.sync_delay_ms,
                        r.on_sync_enter.clone(),
                        r.on_sync_exit.clone(),
                    )
                };
                if let Some(cb) = on_sync {
                    cb();
                }
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let snap_res = {
                    let mut r = self.remote.lock().unwrap();
                    r.syncs += 1;
                    if let Some(err) = r.sync_errors_queue.pop_front() {
                        Err(err)
                    } else if let Some(err) = r.sync_error.clone() {
                        Err(err)
                    } else {
                        let hidden = r.hide_next_list_email.take();
                        let emails: Vec<IcloudEmailDto> = r
                            .emails
                            .iter()
                            .filter(|e| hidden.as_deref() != Some(e.email.as_str()))
                            .cloned()
                            .collect();
                        Ok(IcloudListSnapshot {
                            account_key: r.account_key.clone(),
                            equivalent_account_keys: r.equivalent_account_keys.clone(),
                            emails,
                            sequence: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
                            detected_site: r.detected_site.clone(),
                        })
                    }
                };
                if let Some(cb) = on_exit {
                    cb();
                }
                let snap = snap_res?;
                (self.hooks.on_list)(snap.clone())?;
                Ok(snap)
            })
        }

        fn create<'a>(
            &'a self,
            config: IcloudStoredConfig,
            before_submit: Box<dyn FnOnce(String) -> Result<(), IcloudError> + Send>,
        ) -> BoxFuture<'a, Result<String, IcloudError>> {
            Box::pin(async move {
                let (next_id, delay_ms, enter_cb, exit_cb) = {
                    let r = self.remote.lock().unwrap();
                    (
                        r.creates + 1,
                        r.create_delay_ms,
                        r.on_create_enter.clone(),
                        r.on_create_exit.clone(),
                    )
                };
                if let Some(cb) = enter_cb {
                    cb();
                }
                let id = format!("new-{next_id}");
                let email = format!("new-{next_id}@icloud.com");
                let submit_res = before_submit(email.clone());
                if let Err(err) = submit_res {
                    if let Some(cb) = exit_cb {
                        cb();
                    }
                    return Err(err);
                }
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = {
                    let mut r = self.remote.lock().unwrap();
                    r.creates += 1;
                    if let Some(err) = r.create_error.take() {
                        if !err.creation_rejected {
                            // 模拟服务端提交已成功但回包丢失
                            r.emails.push(IcloudEmailDto {
                                id,
                                email: email.clone(),
                                label: config.label,
                                cloud_note: config.note,
                                local_note: String::new(),
                                usage: "unknown".into(),
                                remote_state: "active".into(),
                                created_at: ms_to_iso(Some((self.clock)())).unwrap(),
                            });
                        }
                        Err(err)
                    } else {
                        r.emails.push(IcloudEmailDto {
                            id,
                            email: email.clone(),
                            label: config.label,
                            cloud_note: config.note,
                            local_note: String::new(),
                            usage: "unknown".into(),
                            remote_state: "active".into(),
                            created_at: ms_to_iso(Some((self.clock)())).unwrap(),
                        });
                        Ok(email)
                    }
                };
                if let Some(cb) = exit_cb {
                    cb();
                }
                res
            })
        }

        fn delete<'a>(
            &'a self,
            row: IcloudEmailDto,
            before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send>,
        ) -> BoxFuture<'a, Result<(), IcloudError>> {
            Box::pin(async move {
                before_delete()?;
                let (delay_ms, on_enter, on_exit) = {
                    let r = self.remote.lock().unwrap();
                    (
                        r.delete_delay_ms,
                        r.on_delete_enter.clone(),
                        r.on_delete_exit.clone(),
                    )
                };
                if let Some(cb) = on_enter {
                    cb(&row.email);
                }
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = {
                    let mut r = self.remote.lock().unwrap();
                    let scripted = r
                        .delete_scripts
                        .get_mut(&row.email.to_ascii_lowercase())
                        .and_then(|q| q.pop_front());
                    match scripted {
                        Some(Err((err, deleted_on_server))) => {
                            if deleted_on_server {
                                r.deletes.push((row.id.clone(), row.remote_state.clone()));
                                r.emails.retain(|e| e.id != row.id);
                            }
                            Err(err)
                        }
                        _ => {
                            r.deletes.push((row.id.clone(), row.remote_state.clone()));
                            r.emails.retain(|e| e.id != row.id);
                            Ok(())
                        }
                    }
                };
                if let Some(cb) = on_exit {
                    cb(&row.email);
                }
                res
            })
        }

        fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
            Box::pin(async move {
                self.remote.lock().unwrap().closes += 1;
                Ok(())
            })
        }
    }

    fn make_test_worker(
        now_atom: Arc<AtomicI64>,
        remote: Arc<Mutex<MockRemote>>,
    ) -> Arc<IcloudAccountWorker> {
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("test")).unwrap(),
        ));
        let (events_tx, _) = broadcast::channel(64);
        let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
        let dir = std::env::temp_dir().join(format!("icloud-unit-{}", uuid::Uuid::new_v4()));
        let proxies = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            dir.clone(),
            dir.clone(),
            dir.clone(),
        ));
        let sealing = SealingBox::from_master_key(&MasterKey::generate());
        let launcher = Arc::new(BrowserLauncher::new(
            Arc::clone(&runs),
            Arc::new(HeadlessIdentityCache::default()),
            Arc::clone(&repo),
            sealing,
            proxies,
            dir.clone(),
        ));
        let clock: ClockFn = Arc::new(move || now_atom.load(Ordering::SeqCst));
        let clock_for_driver = Arc::clone(&clock);
        let remote_for_driver = Arc::clone(&remote);
        IcloudAccountWorker::new(IcloudAccountWorkerOptions {
            account_id: ICLOUD_RESOURCE_ID.into(),
            display_name: "默认 iCloud".into(),
            sort_order: 0,
            profile_rel: ICLOUD_PROFILE_REL.into(),
            created_at: (clock)(),
            initial_data: None,
            repo,
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir,
            endpoints: IcloudEndpointConfig::default(),
            global_config: None,
            background_semaphore: None,
            on_changed: None,
            clock: Some(clock),
            browser_factory: Some(Arc::new(move |hooks| {
                Arc::new(MockDriver {
                    remote: Arc::clone(&remote_for_driver),
                    hooks,
                    clock: Arc::clone(&clock_for_driver),
                    seq: AtomicU64::new(0),
                })
            })),
        })
    }

    struct MultiTestHarness {
        multi: Arc<IcloudMultiManager>,
        remotes: Arc<Mutex<HashMap<String, Arc<Mutex<MockRemote>>>>>,
        events_tx: broadcast::Sender<CoreEvent>,
        dir: PathBuf,
    }

    fn make_multi_harness(
        repo: Arc<Mutex<KeeperRepository>>,
        now_atom: Arc<AtomicI64>,
        max_background_concurrency: Option<usize>,
    ) -> MultiTestHarness {
        make_multi_harness_with_delete_concurrency(repo, now_atom, max_background_concurrency, None)
    }

    fn make_multi_harness_with_delete_concurrency(
        repo: Arc<Mutex<KeeperRepository>>,
        now_atom: Arc<AtomicI64>,
        max_background_concurrency: Option<usize>,
        max_delete_concurrency: Option<usize>,
    ) -> MultiTestHarness {
        let (events_tx, _) = broadcast::channel(128);
        let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
        let dir = std::env::temp_dir().join(format!("icloud-multi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxies = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            dir.clone(),
            dir.clone(),
            dir.clone(),
        ));
        let sealing = SealingBox::from_master_key(&MasterKey::generate());
        let launcher = Arc::new(BrowserLauncher::new(
            Arc::clone(&runs),
            Arc::new(HeadlessIdentityCache::default()),
            Arc::clone(&repo),
            sealing,
            proxies,
            dir.clone(),
        ));
        let clock: ClockFn = Arc::new(move || now_atom.load(Ordering::SeqCst));
        let remotes: Arc<Mutex<HashMap<String, Arc<Mutex<MockRemote>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let remotes_for_factory = Arc::clone(&remotes);
        let clock_for_factory = Arc::clone(&clock);
        let multi = IcloudMultiManager::new(IcloudMultiManagerOptions {
            repo: Arc::clone(&repo),
            browser_runs: runs,
            launcher,
            events_tx: events_tx.clone(),
            data_dir: dir.clone(),
            endpoints: IcloudEndpointConfig::default(),
            clock: Some(clock),
            browser_factory: Some(Arc::new(move |account_id, _profile_rel, hooks| {
                let remote = {
                    let mut map = remotes_for_factory.lock().unwrap();
                    Arc::clone(map.entry(account_id.to_string()).or_insert_with(|| {
                        Arc::new(Mutex::new(MockRemote::new(
                            format!("key-{account_id}"),
                            Vec::new(),
                        )))
                    }))
                };
                Arc::new(MockDriver {
                    remote,
                    hooks,
                    clock: Arc::clone(&clock_for_factory),
                    seq: AtomicU64::new(0),
                })
            })),
            max_background_concurrency,
            max_delete_concurrency,
        });
        MultiTestHarness {
            multi,
            remotes,
            events_tx,
            dir,
        }
    }

    #[tokio::test]
    async fn dropped_response_reconciles_by_list_only_with_zero_resend_and_guards_account_mix() {
        let now = Arc::new(AtomicI64::new(1_792_663_200_000));
        let remote = Arc::new(Mutex::new(MockRemote::new(
            "acct-a",
            vec![IcloudEmailDto {
                id: "old-1".into(),
                email: "old-1@icloud.com".into(),
                label: "G".into(),
                cloud_note: "云端".into(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: ms_to_iso(Some(1_792_650_000_000)).unwrap(),
            }],
        )));
        let mgr = make_test_worker(Arc::clone(&now), Arc::clone(&remote));

        // 1. 首次同步绑定账号并标记导入地址为 unknown
        mgr.sync(None).await.unwrap();
        assert_eq!(mgr.state().emails[0].usage, "unknown");
        assert!(mgr.state().bound);

        // 2. 丢回包：服务端提交成功但响应中断 -> 仅列表核对收敛且 creates == 1（零重发）
        {
            let mut r = remote.lock().unwrap();
            r.create_error = Some(IcloudError::new("uncertain", "连接中断"));
        }
        mgr.create(None).await.unwrap();
        assert_eq!(remote.lock().unwrap().creates, 1);
        assert_eq!(mgr.state().pending_email, None);
        assert_eq!(
            mgr.state()
                .emails
                .iter()
                .find(|e| e.email == "new-1@icloud.com")
                .unwrap()
                .usage,
            "unused"
        );

        // 3. 切换不同 Apple 账号 -> 拒绝混用并暂停自动申请
        remote.lock().unwrap().account_key = "acct-b".into();
        let err = mgr.sync(None).await.unwrap_err();
        assert!(err.message.contains("不同的 Apple 账号"));
        assert_eq!(mgr.state().status, "needs_login");
        assert!(!mgr.state().config.enabled);

        // 4. 恢复原账号并验证批量删除 active + inactive + absent
        remote.lock().unwrap().account_key = "acct-a".into();
        remote.lock().unwrap().emails.push(IcloudEmailDto {
            id: "inact-1".into(),
            email: "inact-1@icloud.com".into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unknown".into(),
            remote_state: "inactive".into(),
            created_at: ms_to_iso(Some(1_792_640_000_000)).unwrap(),
        });
        let del_res = mgr
            .delete(
                &[
                    "OLD-1@icloud.com".into(),
                    "old-1@icloud.com".into(),
                    "inact-1@icloud.com".into(),
                    "absent@icloud.com".into(),
                ],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(del_res["count"], 2);
        assert_eq!(del_res["skipped"], 1);
        assert_eq!(
            remote.lock().unwrap().deletes,
            vec![
                ("old-1".into(), "active".into()),
                ("inact-1".into(), "inactive".into()),
            ]
        );
    }

    #[tokio::test]
    async fn rate_limit_41015_sets_cooldown_and_manual_run_now_zero_success_preserves_schedule() {
        let now = Arc::new(AtomicI64::new(1_792_663_200_000));
        let remote = Arc::new(Mutex::new(MockRemote::new("acct-a", Vec::new())));
        let mgr = make_test_worker(Arc::clone(&now), Arc::clone(&remote));
        mgr.sync(None).await.unwrap();
        mgr.save_config(&json!({
            "enabled": true,
            "mode": "until_limit",
            "batchSize": 5,
            "intervalMinutes": 60,
            "label": "G",
            "note": "",
            "networkMode": "direct"
        }))
        .unwrap();

        // 触发 -41015 拒绝（creation_rejected = true）
        {
            let mut r = remote.lock().unwrap();
            r.create_error = Some(
                IcloudError::with_retry_at(
                    "limit",
                    "达到限额",
                    Some(now.load(Ordering::SeqCst) + 2 * HOUR_MS),
                )
                .rejected(),
            );
        }
        let res = mgr.run_now(None).await.unwrap();
        assert_eq!(res["limited"], true);
        assert_eq!(res["count"], 0);
        assert_eq!(mgr.state().pending_email, None);

        // 先设一次明确的冷却和排期，再手动 run_now 0 成功 -> 保留原冷却和排期
        {
            let mut r = remote.lock().unwrap();
            r.create_error = Some(
                IcloudError::with_retry_at(
                    "limit",
                    "达到限额",
                    Some(now.load(Ordering::SeqCst) + 2 * HOUR_MS),
                )
                .rejected(),
            );
        }
        now.fetch_add(HOUR_MS, Ordering::SeqCst);
        mgr.tick().await;
        assert_eq!(mgr.state().status, "cooldown");
        let prev_next = mgr.state().next_run_at.clone();
        let prev_cool = mgr.state().cooldown_until.clone();

        now.fetch_add(10 * 60_000, Ordering::SeqCst);
        {
            let mut r = remote.lock().unwrap();
            r.create_error = Some(
                IcloudError::with_retry_at(
                    "limit",
                    "仍在冷却",
                    Some(now.load(Ordering::SeqCst) + HOUR_MS),
                )
                .rejected(),
            );
        }
        let retry = mgr.run_now(None).await.unwrap();
        assert_eq!(retry["count"], 0);
        assert_eq!(mgr.state().next_run_at, prev_next);
        assert_eq!(mgr.state().cooldown_until, prev_cool);
    }

    #[tokio::test]
    async fn durable_intent_write_failure_aborts_create_and_delete_with_zero_remote_calls() {
        let now = Arc::new(AtomicI64::new(1_792_663_200_000));
        let remote = Arc::new(Mutex::new(MockRemote::new(
            "acct-a",
            vec![IcloudEmailDto {
                id: "old-1".into(),
                email: "old-1@icloud.com".into(),
                label: "L".into(),
                cloud_note: String::new(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: "2026-08-30T00:00:00Z".into(),
            }],
        )));

        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("test")).unwrap(),
        ));
        let (events_tx, _) = broadcast::channel(64);
        let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
        let dir = std::env::temp_dir().join(format!("icloud-ro-{}", uuid::Uuid::new_v4()));
        let proxies = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            dir.clone(),
            dir.clone(),
            dir.clone(),
        ));
        let sealing = SealingBox::from_master_key(&MasterKey::generate());
        let launcher = Arc::new(BrowserLauncher::new(
            Arc::clone(&runs),
            Arc::new(HeadlessIdentityCache::default()),
            Arc::clone(&repo),
            sealing,
            proxies,
            dir.clone(),
        ));
        let clock: ClockFn = Arc::new(move || now.load(Ordering::SeqCst));
        let clock_for_driver = Arc::clone(&clock);
        let remote_for_driver = Arc::clone(&remote);
        let mut events_rx = events_tx.subscribe();
        let mgr = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
            account_id: ICLOUD_RESOURCE_ID.into(),
            display_name: "默认 iCloud".into(),
            sort_order: 0,
            profile_rel: ICLOUD_PROFILE_REL.into(),
            created_at: (clock)(),
            initial_data: None,
            repo: Arc::clone(&repo),
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir,
            endpoints: IcloudEndpointConfig::default(),
            global_config: None,
            background_semaphore: None,
            on_changed: None,
            clock: Some(clock),
            browser_factory: Some(Arc::new(move |hooks| {
                Arc::new(MockDriver {
                    remote: Arc::clone(&remote_for_driver),
                    hooks,
                    clock: Arc::clone(&clock_for_driver),
                    seq: AtomicU64::new(0),
                })
            })),
        });
        mgr.sync(None).await.unwrap();

        // 只读数据库：create 前 pendingCreate 落盘失败必须中断提交且远端请求数为 0，内存意图被撤销
        repo.lock().unwrap().set_query_only_for_tests(true).unwrap();
        let create_res = mgr.create(None).await;
        assert!(create_res.is_err());
        assert_eq!(remote.lock().unwrap().creates, 0);
        assert!(mgr.snapshot_stored_data().pending_create.is_none());

        // 只读数据库：delete 前 pendingDelete 落盘失败必须中断删除且远端删除数为 0，内存意图被撤销
        let del_res = mgr.delete(&["old-1@icloud.com".into()], None, None).await;
        assert!(del_res.is_err());
        assert!(remote.lock().unwrap().deletes.is_empty());
        assert!(mgr.snapshot_stored_data().pending_delete.is_none());

        // 只读数据库：stop() 必须向上返回持久化错误，同时当前进程保持停止且清除排期
        let stop_res = mgr.stop();
        assert!(stop_res.is_err(), "stop 落盘失败必须明确向调用方报错");
        assert!(!mgr.state().config.enabled);
        assert!(mgr.state().next_run_at.is_none());

        // 恢复写权限预存 pendingCreate + uncertain，再切回只读验证独立 sync() 落盘失败必须报错并保留待核对状态
        repo.lock()
            .unwrap()
            .set_query_only_for_tests(false)
            .unwrap();
        {
            let mut st = mgr.state.lock().unwrap();
            st.data.pending_create = Some(PendingCreateIntent {
                email: "pending-ro@icloud.com".into(),
                at: mgr.now(),
                confirmed: false,
            });
            st.data.status = "uncertain".into();
        }
        mgr.try_persist_and_emit().unwrap();
        assert_eq!(
            mgr.state().pending_email.as_deref(),
            Some("pending-ro@icloud.com")
        );

        repo.lock().unwrap().set_query_only_for_tests(true).unwrap();
        let ro_sync = mgr.sync(None).await;
        assert!(ro_sync.is_err(), "独立 sync 核对结果未落盘时必须返回错误");
        assert_eq!(
            mgr.state().pending_email.as_deref(),
            Some("pending-ro@icloud.com"),
            "sync 落盘失败必须回滚保留待核对意图"
        );
        assert_eq!(mgr.state().status, "uncertain");
        repo.lock()
            .unwrap()
            .set_query_only_for_tests(false)
            .unwrap();
        while events_rx.try_recv().is_ok() {}
        mgr.sync(None)
            .await
            .expect("恢复写权限后独立 sync 应正常收敛");
        let extract_busy = |payload: &Value| -> Option<bool> {
            payload
                .get("accounts")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find(|a| {
                        a.get("accountId").and_then(Value::as_str) == Some(ICLOUD_RESOURCE_ID)
                    })
                })
                .and_then(|a| a.get("busy"))
                .and_then(Value::as_bool)
        };
        let mut sync_busy_events = Vec::new();
        while let Ok(evt) = events_rx.try_recv() {
            if evt.name == "icloud.changed" {
                if let Some(busy) = extract_busy(&evt.payload) {
                    sync_busy_events.push(busy);
                }
            }
        }
        assert_eq!(
            sync_busy_events.last().copied(),
            Some(false),
            "自动 sync 成功后必须发布 busy=false 终态事件：{sync_busy_events:?}"
        );

        // 手动保留窗口中的 sync 同样必须发布 busy=false 终态事件
        mgr.open(None).await.expect("打开手动窗口");
        while events_rx.try_recv().is_ok() {}
        mgr.sync(None).await.expect("手动窗口中 sync 应成功");
        let mut manual_sync_busy_events = Vec::new();
        while let Ok(evt) = events_rx.try_recv() {
            if evt.name == "icloud.changed" {
                if let Some(busy) = extract_busy(&evt.payload) {
                    manual_sync_busy_events.push(busy);
                }
            }
        }
        assert_eq!(
            manual_sync_busy_events.last().copied(),
            Some(false),
            "手动窗口 sync 成功后必须发布 busy=false 终态事件：{manual_sync_busy_events:?}"
        );
        mgr.shutdown().await;
        assert!(mgr.state().pending_email.is_none());
    }

    #[tokio::test]
    async fn round9_legacy_config_lengths_503_service_error_and_429_retry_after_300() {
        use crate::browser::icloud::classify_icloud_failure;
        use crate::storage::repository::OpenOptions;

        let now_val = 1_760_000_000_000i64;
        // 1. 文件型 SQLite 预置旧版已停用配置（61 字符标签、201 字符备注）：经多账号迁移启动后原样保留且不得重新启用或排期
        for (tag, label, note) in [
            ("label61", "L".repeat(61), String::new()),
            ("note201", "G".to_string(), "N".repeat(201)),
        ] {
            let dir =
                std::env::temp_dir().join(format!("icloud-r9-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let db_path = dir.join("keeper.db");
            let legacy_cfg = json!({
                "enabled": false,
                "mode": "single",
                "batchSize": 1,
                "intervalMinutes": 30,
                "label": label,
                "note": note,
                "networkMode": "system"
            });
            {
                let seed_repo = KeeperRepository::open(&OpenOptions::new(db_path.clone())).unwrap();
                let seed_state = json!({
                    "config": legacy_cfg,
                    "accountKey": "acc-r9",
                    "emails": [],
                    "attempts": [],
                    "pendingCreate": null,
                    "pendingDelete": null,
                    "status": "idle",
                    "nextRunAt": null,
                    "cooldownUntil": null,
                    "lastSyncAt": now_val,
                    "lastMessage": "",
                    "failures": 0,
                    "history": []
                });
                seed_repo
                    .save_icloud_state_json(&serde_json::to_string(&seed_state).unwrap())
                    .unwrap();
            }

            let repo = Arc::new(Mutex::new(
                KeeperRepository::open(&OpenOptions::new(db_path.clone())).unwrap(),
            ));
            let (events_tx, _) = broadcast::channel(64);
            let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
            let proxies = Arc::new(ProxyManager::new(
                Arc::clone(&repo),
                dir.clone(),
                dir.clone(),
                dir.clone(),
            ));
            let sealing = SealingBox::from_master_key(&MasterKey::generate());
            let launcher = Arc::new(BrowserLauncher::new(
                Arc::clone(&runs),
                Arc::new(HeadlessIdentityCache::default()),
                Arc::clone(&repo),
                sealing,
                proxies,
                dir.clone(),
            ));
            let multi = IcloudMultiManager::new(IcloudMultiManagerOptions {
                repo: Arc::clone(&repo),
                browser_runs: runs,
                launcher,
                events_tx,
                data_dir: dir.clone(),
                endpoints: IcloudEndpointConfig::default(),
                clock: Some(Arc::new(move || now_val)),
                browser_factory: None,
                max_background_concurrency: None,
                max_delete_concurrency: None,
            });
            let st = multi.account_state(ICLOUD_RESOURCE_ID).unwrap();
            assert!(!st.config.enabled, "{tag}: 已停用配置启动后不得被重新启用");
            assert_eq!(st.config.mode.as_deref(), Some("single"));
            assert_eq!(st.config.network_mode, "system");
            assert_eq!(st.config.label, label);
            assert_eq!(st.config.note, note);
            assert!(st.next_run_at.is_none(), "{tag}: 已停用配置不得生成排期");

            // 独立 SQLite 连接确认已迁移至 icloud_accounts 且落盘值仍为 enabled=false
            let verify_repo = KeeperRepository::open(&OpenOptions::new(db_path.clone())).unwrap();
            let row = verify_repo
                .get_icloud_account(ICLOUD_RESOURCE_ID)
                .unwrap()
                .expect("旧数据应自动迁移到 icloud_accounts");
            let raw_saved: Value = serde_json::from_str(&row.data_json).unwrap();
            assert_eq!(
                raw_saved
                    .pointer("/config/enabled")
                    .and_then(Value::as_bool),
                Some(false)
            );

            // 再次保存原配置同样应成功
            let resaved_overview = multi
                .save_config(ICLOUD_RESOURCE_ID, &legacy_cfg)
                .expect("合法 61 字标签 / 201 字备注配置应允许再次保存");
            let resaved = &resaved_overview.accounts[0];
            assert!(!resaved.config.enabled);
            assert_eq!(resaved.config.label, label);
            assert_eq!(resaved.config.note, note);
            multi.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        }

        // 2. 普通 503 不触发配额冷却；HTTP 429 Retry-After: 300 搭配 1 分钟间隔使 cooldownUntil 与 nextRunAt 均落在 +300s
        let now = Arc::new(AtomicI64::new(now_val));
        let remote = Arc::new(Mutex::new(MockRemote::new(
            "acc-r9-sync",
            vec![IcloudEmailDto {
                id: "id-1".into(),
                email: "old-1@icloud.com".into(),
                label: "G".into(),
                cloud_note: String::new(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: ms_to_iso(Some(now_val - 10_000)).unwrap(),
            }],
        )));
        let mgr = make_test_worker(Arc::clone(&now), Arc::clone(&remote));
        mgr.sync(None).await.unwrap();
        mgr.save_config(&json!({
            "enabled": true,
            "mode": "until_limit",
            "batchSize": 5,
            "intervalMinutes": 1,
            "label": "G",
            "note": "",
            "networkMode": "direct"
        }))
        .unwrap();

        // 2a. 普通 503 + "Something went wrong. Please try again later." -> 不产生冷却
        remote.lock().unwrap().sync_error = classify_icloud_failure(
            Some(503),
            Some(&json!({
                "success": false,
                "error": { "errorMessage": "Something went wrong. Please try again later." }
            })),
            None,
            now_val,
        );
        assert!(mgr.sync(None).await.is_err());
        assert_ne!(mgr.state().status, "cooldown");
        assert!(mgr.state().cooldown_until.is_none());

        // 2b. HTTP 429 + Retry-After: 300 搭配 1 分钟调度间隔 -> cooldownUntil 与 nextRunAt 均为 +300s（非 1 小时）
        remote.lock().unwrap().sync_error =
            classify_icloud_failure(Some(429), None, Some("300"), now_val);
        assert!(mgr.sync(None).await.is_err());
        let expected_300s = ms_to_iso(Some(now_val + 300_000));
        assert_eq!(mgr.state().status, "cooldown");
        assert_eq!(mgr.state().cooldown_until, expected_300s);
        assert_eq!(mgr.state().next_run_at, expected_300s);

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn automatic_round_option_a_continues_after_phantom_create_and_never_stops_scheduler() {
        #[derive(Clone)]
        enum MockCreateOutcome {
            OkPersisted,
            OkPhantom,
            Err(IcloudError),
        }

        struct ScriptedRemote {
            account_key: String,
            emails: Vec<IcloudEmailDto>,
            creates: usize,
            script: VecDeque<MockCreateOutcome>,
            sync_error: Option<IcloudError>,
        }

        struct ScriptedDriver {
            remote: Arc<Mutex<ScriptedRemote>>,
            hooks: IcloudBrowserHooks,
            clock: ClockFn,
            seq: AtomicU64,
        }

        impl IcloudBrowserDriver for ScriptedDriver {
            fn launch<'a>(
                &'a self,
                _config: IcloudStoredConfig,
                _headed: bool,
                _operation_id: Option<String>,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<(), IcloudError>> {
                Box::pin(async { Ok(()) })
            }

            fn open_login<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
                Box::pin(async { Ok(()) })
            }

            fn sync<'a>(&'a self) -> BoxFuture<'a, Result<IcloudListSnapshot, IcloudError>> {
                Box::pin(async move {
                    let snap = {
                        let r = self.remote.lock().unwrap();
                        if let Some(err) = r.sync_error.clone() {
                            return Err(err);
                        }
                        IcloudListSnapshot {
                            account_key: r.account_key.clone(),
                            equivalent_account_keys: Vec::new(),
                            emails: r.emails.clone(),
                            sequence: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
                            detected_site: None,
                        }
                    };
                    (self.hooks.on_list)(snap.clone())?;
                    Ok(snap)
                })
            }

            fn create<'a>(
                &'a self,
                config: IcloudStoredConfig,
                before_submit: Box<dyn FnOnce(String) -> Result<(), IcloudError> + Send>,
            ) -> BoxFuture<'a, Result<String, IcloudError>> {
                Box::pin(async move {
                    let next_id = self.remote.lock().unwrap().creates + 1;
                    let id = format!("script-{next_id}");
                    let email = format!("script-{next_id}@icloud.com");
                    before_submit(email.clone())?;
                    let mut r = self.remote.lock().unwrap();
                    r.creates += 1;
                    let outcome = r
                        .script
                        .pop_front()
                        .unwrap_or(MockCreateOutcome::OkPersisted);
                    match outcome {
                        MockCreateOutcome::OkPersisted => {
                            r.emails.push(IcloudEmailDto {
                                id,
                                email: email.clone(),
                                label: config.label,
                                cloud_note: config.note,
                                local_note: String::new(),
                                usage: "unknown".into(),
                                remote_state: "active".into(),
                                created_at: ms_to_iso(Some((self.clock)())).unwrap(),
                            });
                            Ok(email)
                        }
                        MockCreateOutcome::OkPhantom => Ok(email),
                        MockCreateOutcome::Err(err) => Err(err),
                    }
                })
            }

            fn delete<'a>(
                &'a self,
                _row: IcloudEmailDto,
                before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send>,
            ) -> BoxFuture<'a, Result<(), IcloudError>> {
                Box::pin(async move {
                    before_delete()?;
                    Ok(())
                })
            }

            fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
                Box::pin(async { Ok(()) })
            }

            fn last_reserve_summary(&self) -> Option<String> {
                Some("status=200 success=true resultHme=match id=ok active=true".into())
            }
        }

        let now = Arc::new(AtomicI64::new(1_796_777_000_000));
        let remote = Arc::new(Mutex::new(ScriptedRemote {
            account_key: "acct-opt-a".into(),
            emails: Vec::new(),
            creates: 0,
            script: VecDeque::from([
                MockCreateOutcome::OkPersisted,
                MockCreateOutcome::OkPhantom,
                MockCreateOutcome::OkPersisted,
                MockCreateOutcome::Err(
                    IcloudError::with_retry_at(
                        "limit",
                        "已达到限额",
                        Some(1_796_777_000_000 + HOUR_MS),
                    )
                    .rejected(),
                ),
            ]),
            sync_error: None,
        }));

        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("opt-a")).unwrap(),
        ));
        let (events_tx, _) = broadcast::channel(64);
        let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
        let dir = std::env::temp_dir().join(format!("icloud-opt-a-{}", uuid::Uuid::new_v4()));
        let proxies = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            dir.clone(),
            dir.clone(),
            dir.clone(),
        ));
        let sealing = SealingBox::from_master_key(&MasterKey::generate());
        let launcher = Arc::new(BrowserLauncher::new(
            Arc::clone(&runs),
            Arc::new(HeadlessIdentityCache::default()),
            Arc::clone(&repo),
            sealing,
            proxies,
            dir.clone(),
        ));
        let clock: ClockFn = Arc::new({
            let now = Arc::clone(&now);
            move || now.load(Ordering::SeqCst)
        });
        let clock_for_driver = Arc::clone(&clock);
        let remote_for_driver = Arc::clone(&remote);
        let mgr = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
            account_id: ICLOUD_RESOURCE_ID.into(),
            display_name: "默认 iCloud".into(),
            sort_order: 0,
            profile_rel: ICLOUD_PROFILE_REL.into(),
            created_at: (clock)(),
            initial_data: None,
            repo: Arc::clone(&repo),
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir.clone(),
            endpoints: IcloudEndpointConfig::default(),
            global_config: None,
            background_semaphore: None,
            on_changed: None,
            clock: Some(clock),
            browser_factory: Some(Arc::new(move |hooks| {
                Arc::new(ScriptedDriver {
                    remote: Arc::clone(&remote_for_driver),
                    hooks,
                    clock: Arc::clone(&clock_for_driver),
                    seq: AtomicU64::new(0),
                })
            })),
        });

        mgr.sync(None).await.unwrap();
        mgr.save_config(&json!({
            "enabled": true,
            "mode": "until_limit",
            "batchSize": 5,
            "intervalMinutes": 61,
            "label": "G",
            "note": "",
            "networkMode": "direct"
        }))
        .unwrap();

        let res = mgr.run_now(None).await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["count"], 2);
        assert_eq!(res["limited"], true);
        assert_eq!(res["unconfirmed"], 1);
        assert_eq!(mgr.state().status, "cooldown");
        assert!(mgr.state().pending_email.is_none());
        assert!(mgr.state().next_run_at.is_some());
        assert_eq!(mgr.snapshot_stored_data().recent_submitted.len(), 1);
        assert_eq!(
            mgr.snapshot_stored_data().recent_submitted[0].email,
            "script-2@icloud.com"
        );

        remote.lock().unwrap().emails.push(IcloudEmailDto {
            id: "late-2".into(),
            email: "script-2@icloud.com".into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unknown".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now.load(Ordering::SeqCst))).unwrap(),
        });
        mgr.sync(None).await.unwrap();
        assert!(mgr.snapshot_stored_data().recent_submitted.is_empty());
        assert_eq!(
            mgr.state()
                .emails
                .iter()
                .find(|e| e.email == "script-2@icloud.com")
                .unwrap()
                .usage,
            "unused"
        );

        now.fetch_add(2 * HOUR_MS, Ordering::SeqCst);
        {
            let mut r = remote.lock().unwrap();
            r.script = VecDeque::from([
                MockCreateOutcome::OkPersisted,
                MockCreateOutcome::OkPhantom,
                MockCreateOutcome::OkPhantom,
            ]);
        }
        let res2 = mgr.run_now(None).await.unwrap();
        assert_eq!(res2["ok"], true);
        assert_eq!(res2["count"], 1);
        assert_eq!(res2["unconfirmed"], 2);
        assert_eq!(mgr.state().status, "idle");
        assert!(mgr.state().pending_email.is_none());
        assert!(mgr.state().next_run_at.is_some());

        remote.lock().unwrap().sync_error = Some(IcloudError::new("format", "列表格式临时异常"));
        assert!(mgr.sync(None).await.is_err());
        assert_ne!(mgr.state().status, "paused");
        assert!(mgr.state().next_run_at.is_some());
        remote.lock().unwrap().sync_error = None;

        {
            let mut st = mgr.state.lock().unwrap();
            st.data.pending_create = Some(PendingCreateIntent {
                email: "stale-pending@icloud.com".into(),
                at: now.load(Ordering::SeqCst),
                confirmed: true,
            });
            st.data.status = "uncertain".into();
        }
        {
            let mut r = remote.lock().unwrap();
            r.script = VecDeque::from([
                MockCreateOutcome::OkPersisted,
                MockCreateOutcome::Err(
                    IcloudError::with_retry_at(
                        "limit",
                        "已达到限额",
                        Some(now.load(Ordering::SeqCst) + HOUR_MS),
                    )
                    .rejected(),
                ),
            ]);
        }
        let res3 = mgr.run_now(None).await.unwrap();
        assert_eq!(res3["count"], 1);
        assert!(mgr.state().pending_email.is_none());
        assert!(mgr.state().next_run_at.is_some());

        {
            let mut st = mgr.state.lock().unwrap();
            st.data.pending_delete = Some(PendingDeleteIntent {
                id: "missing-del".into(),
                email: "deleted@icloud.com".into(),
            });
        }
        mgr.record_failure("delete", &IcloudError::new("timeout", "删除超时"));
        assert_eq!(mgr.state().status, "uncertain");
        assert!(mgr.state().next_run_at.is_some());
        now.fetch_add(2 * HOUR_MS, Ordering::SeqCst);
        mgr.tick().await;
        assert!(mgr.snapshot_stored_data().pending_delete.is_none());
        assert_eq!(mgr.state().status, "idle");
        assert!(mgr.state().next_run_at.is_some());

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // Phase 2 多账号新增核心单测
    // -------------------------------------------------------------------------

    #[test]
    fn worker_notifications_do_not_queue_mailboxes_or_other_accounts() {
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("icloud-events")).unwrap(),
        ));
        let h = make_multi_harness(repo, Arc::new(AtomicI64::new(1_798_000_000_000)), None);
        let first = h.multi.add_account("测试一").unwrap();
        let second = h.multi.add_account("测试二").unwrap();
        let worker = h.multi.get_worker(&first.account_id).unwrap();
        let mut rx = h.events_tx.subscribe();
        worker.state.lock().unwrap().data.emails = (0..4000)
            .map(|i| IcloudEmailDto {
                id: i.to_string(),
                email: format!("test{i}@example.invalid"),
                label: "测试".into(),
                cloud_note: String::new(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: "2026-08-30T00:00:00Z".into(),
            })
            .collect();
        for _ in 0..100 {
            worker.emit_changed();
        }
        for _ in 0..100 {
            let event = rx.try_recv().unwrap();
            assert_eq!(event.name, "icloud.accountChanged");
            assert_eq!(event.payload, json!({ "accountId": first.account_id }));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(
            h.multi
                .account_state(&first.account_id)
                .unwrap()
                .emails
                .len(),
            4000
        );
        assert!(h
            .multi
            .account_state(&second.account_id)
            .unwrap()
            .emails
            .is_empty());
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn accounts_added_outside_tokio_run_automatically_after_manual_round() {
        let start = 1_798_000_000_000;
        let now = Arc::new(AtomicI64::new(start));
        let repo = KeeperRepository::open_in_memory(Some("icloud-sync-add")).unwrap();
        let h = make_multi_harness(Arc::new(Mutex::new(repo)), Arc::clone(&now), None);
        h.multi.start_scheduler();

        // 模拟桌面端同步新增账号的线程。spawn_blocking 会继承运行时，无法复现故障。
        let multi = Arc::clone(&h.multi);
        let ids = std::thread::spawn(move || {
            assert!(Handle::try_current().is_err());
            ["1", "2", "3"].map(|name| multi.add_account(name).unwrap().account_id)
        })
        .join()
        .unwrap();

        let interval = 61 * 60_000;
        for id in &ids {
            h.multi.sync(id, None).await.unwrap();
            h.multi
                .save_config(
                    id,
                    &json!({
                        "enabled": true, "mode": "single", "batchSize": 1,
                        "intervalMinutes": 61, "label": "G", "networkMode": "direct"
                    }),
                )
                .unwrap();
            h.multi.run_now(id, None).await.unwrap();
            let state = h.multi.account_state(id).unwrap();
            assert_eq!(state.emails.len(), 1);
            assert_eq!(state.next_run_at, ms_to_iso(Some(start + interval)));
        }

        // 推进模拟时钟，唤醒调度器重算等待时间，由定时任务自行触发下一轮。
        let mut events = h.events_tx.subscribe();
        now.fetch_add(interval, Ordering::SeqCst);
        for id in &ids {
            let worker = h.multi.get_worker(id).unwrap();
            assert!(worker.scheduler_running.load(Ordering::SeqCst));
            worker.schedule_notify.notify_one();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            for id in &ids {
                while h.multi.account_state(id).unwrap().next_run_at
                    != ms_to_iso(Some(start + 2 * interval))
                {
                    events.recv().await.unwrap();
                }
                assert_eq!(h.multi.account_state(id).unwrap().emails.len(), 2);
            }
        })
        .await
        .expect("新增账号应在到期后自动执行一轮并重新排期");
        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn scheduler_started_while_draining_can_resume_outside_tokio() {
        let repo = KeeperRepository::open_in_memory(Some("icloud-sync-resume")).unwrap();
        let now = Arc::new(AtomicI64::new(1_798_000_000_000));
        let h = make_multi_harness(Arc::new(Mutex::new(repo)), now, None);
        let account = h.multi.add_account("恢复排期").unwrap();
        let worker = h.multi.get_worker(&account.account_id).unwrap();
        h.multi.set_draining(true);
        h.multi.start_scheduler();
        assert!(!worker.scheduler_running.load(Ordering::SeqCst));

        let multi = Arc::clone(&h.multi);
        std::thread::spawn(move || multi.set_draining(false))
            .join()
            .unwrap();
        assert!(worker.scheduler_running.load(Ordering::SeqCst));
        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn legacy_migration_coexists_with_new_accounts_and_independent_scheduling_never_blocks() {
        let now_val = 1_798_000_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-sched")).unwrap(),
        ));
        // 1. 预置旧单账号表 icloud_state(id=1)
        let legacy_state = json!({
            "version": 1,
            "accountKey": "legacy-key",
            "config": {
                "enabled": true,
                "mode": "single",
                "batchSize": 1,
                "intervalMinutes": 30,
                "label": "旧主力",
                "note": "旧备注",
                "networkMode": "direct"
            },
            "status": "idle",
            "nextRunAt": now_val + 1_800_000,
            "cooldownUntil": null,
            "lastSyncAt": now_val - 60_000,
            "lastMessage": "已同步",
            "failures": 0,
            "attempts": [],
            "emails": [{
                "id": "legacy-1",
                "email": "legacy-1@icloud.com",
                "label": "旧主力",
                "cloudNote": "云",
                "localNote": "已留存本地备注",
                "usage": "used",
                "remoteState": "active",
                "createdAt": "2026-08-30T00:00:00Z"
            }],
            "history": []
        });
        repo.lock()
            .unwrap()
            .save_icloud_state_json(&serde_json::to_string(&legacy_state).unwrap())
            .unwrap();

        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), Some(2));
        // 自动迁移为 icloud_primary 且本地备注、配置零丢失
        let init_overview = h.multi.overview();
        assert_eq!(init_overview.accounts.len(), 1);
        assert_eq!(init_overview.accounts[0].account_id, ICLOUD_RESOURCE_ID);
        assert_eq!(init_overview.accounts[0].display_name, "默认 iCloud");
        assert_eq!(init_overview.accounts[0].profile_rel, ICLOUD_PROFILE_REL);
        assert_eq!(init_overview.accounts[0].emails.len(), 1);
        assert_eq!(
            init_overview.accounts[0].emails[0].local_note,
            "已留存本地备注"
        );

        // 2. 新增第二个与第三个账号并重命名
        let acc2 = h.multi.add_account("美区主力").unwrap();
        assert!(acc2.account_id.starts_with(ICLOUD_RESOURCE_PREFIX));
        assert_eq!(
            acc2.profile_rel,
            format!("{ICLOUD_PROFILE_ROOT}/{}", acc2.account_id)
        );
        let acc3 = h.multi.add_account("日区备用").unwrap();
        let renamed = h
            .multi
            .rename_account(&acc2.account_id, "美区主力-改")
            .unwrap();
        assert_eq!(renamed.accounts.len(), 3);
        assert_eq!(
            renamed
                .accounts
                .iter()
                .find(|a| a.account_id == acc2.account_id)
                .unwrap()
                .display_name,
            "美区主力-改"
        );

        // 配置三个账号各自的远端驱动并绑定
        {
            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(
                ICLOUD_RESOURCE_ID.into(),
                Arc::new(Mutex::new(MockRemote::new("legacy-key", vec![]))),
            );
            remotes.insert(
                acc2.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new("us-key", vec![]))),
            );
            remotes.insert(
                acc3.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new("jp-key", vec![]))),
            );
        }
        h.multi.sync(&acc2.account_id, None).await.unwrap();
        h.multi.sync(&acc3.account_id, None).await.unwrap();

        for aid in [&acc2.account_id, &acc3.account_id] {
            h.multi
                .save_config(
                    aid,
                    &json!({
                        "enabled": true,
                        "mode": "single",
                        "batchSize": 1,
                        "intervalMinutes": 30,
                        "label": "G",
                        "note": "",
                        "networkMode": "direct"
                    }),
                )
                .unwrap();
        }

        // 3. 账号 1 触发限额冷却，但账号 2 的独立调度完全不受影响
        h.remotes
            .lock()
            .unwrap()
            .get(ICLOUD_RESOURCE_ID)
            .unwrap()
            .lock()
            .unwrap()
            .create_error = Some(
            IcloudError::with_retry_at("limit", "主账号限额", Some(now_val + 2 * HOUR_MS))
                .rejected(),
        );
        h.multi.tick_account(ICLOUD_RESOURCE_ID).await.unwrap();
        assert_eq!(
            h.multi.account_state(ICLOUD_RESOURCE_ID).unwrap().status,
            "cooldown"
        );
        // 账号 2 仍能正常自动申请
        h.multi.tick_account(&acc2.account_id).await.unwrap();
        assert_eq!(
            h.multi.account_state(&acc2.account_id).unwrap().status,
            "idle"
        );
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc2.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .creates,
            1
        );

        // 4. 后台并发信号量（permits = 2）：3 个账号同时 tick 时最大并发不超过 2，且手动 open 不受信号量阻塞
        let active_bg = Arc::new(AtomicUsize::new(0));
        let max_bg = Arc::new(AtomicUsize::new(0));
        now.fetch_add(3 * HOUR_MS, Ordering::SeqCst);
        for aid in [
            ICLOUD_RESOURCE_ID,
            acc2.account_id.as_str(),
            acc3.account_id.as_str(),
        ] {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(aid).unwrap().lock().unwrap();
            r.create_delay_ms = 120;
            let active_in = Arc::clone(&active_bg);
            let max_in = Arc::clone(&max_bg);
            r.on_create_enter = Some(Arc::new(move || {
                let cur = active_in.fetch_add(1, Ordering::SeqCst) + 1;
                max_in.fetch_max(cur, Ordering::SeqCst);
            }));
            let active_out = Arc::clone(&active_bg);
            r.on_create_exit = Some(Arc::new(move || {
                active_out.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        // 再建第 4 个账号验证在 2 个后台 permit 全满期间手动 open 仍可立即完成
        let acc4 = h.multi.add_account("手动登录号").unwrap();
        let m1 = Arc::clone(&h.multi);
        let m2 = Arc::clone(&h.multi);
        let m3 = Arc::clone(&h.multi);
        let id2 = acc2.account_id.clone();
        let id3 = acc3.account_id.clone();
        let t1 = tokio::spawn(async move { m1.tick_account(ICLOUD_RESOURCE_ID).await.unwrap() });
        let t2 = tokio::spawn(async move { m2.tick_account(&id2).await.unwrap() });
        let t3 = tokio::spawn(async move { m3.tick_account(&id3).await.unwrap() });

        tokio::time::sleep(Duration::from_millis(25)).await;
        // 手动 open 不走后台信号量
        h.multi.open(&acc4.account_id, None).await.unwrap();
        assert!(
            h.multi
                .account_state(&acc4.account_id)
                .unwrap()
                .browser_open
        );
        // 打开浏览器的账号拒绝移除
        assert_eq!(
            h.multi
                .remove_account(&acc4.account_id, true)
                .unwrap_err()
                .code,
            codes::RESOURCE_BUSY
        );
        h.multi.close(&acc4.account_id).await.unwrap();

        t1.await.unwrap();
        t2.await.unwrap();
        t3.await.unwrap();

        assert!(
            max_bg.load(Ordering::SeqCst) <= 2,
            "后台同时运行浏览器不得超过信号量上限 2，实际 {}",
            max_bg.load(Ordering::SeqCst)
        );
        assert_eq!(
            max_bg.load(Ordering::SeqCst),
            2,
            "多账号并发 tick 应充分利用 2 个并发槽位"
        );

        // 5. 关闭浏览器后移除账号并验证 purge_profile 清理磁盘目录
        let acc4_dir = resolve_icloud_profile_dir(&h.dir, &acc4.profile_rel).unwrap();
        std::fs::create_dir_all(&acc4_dir).unwrap();
        std::fs::write(acc4_dir.join("marker.txt"), "ok").unwrap();
        let after_remove = h.multi.remove_account(&acc4.account_id, true).unwrap();
        assert_eq!(after_remove.accounts.len(), 3);
        assert!(
            !acc4_dir.exists(),
            "purge_profile=true 必须清理磁盘 Profile 目录"
        );

        // 6. 跨账号 update_local 按 account_id 分组落盘并推送单次 icloud.changed
        let mut rx = h.events_tx.subscribe();
        let e1 = h.multi.account_state(ICLOUD_RESOURCE_ID).unwrap().emails[0]
            .id
            .clone();
        let e2 = h.multi.account_state(&acc2.account_id).unwrap().emails[0]
            .id
            .clone();
        let updated = h
            .multi
            .update_local(&IcloudLocalUpdateInput {
                items: vec![
                    IcloudUpdateLocalItem {
                        account_id: ICLOUD_RESOURCE_ID.into(),
                        id: e1.clone(),
                    },
                    IcloudUpdateLocalItem {
                        account_id: acc2.account_id.clone(),
                        id: e2.clone(),
                    },
                ],
                usage: Some("used".into()),
                local_note: Some("跨账号统一备注".into()),
            })
            .unwrap();
        assert_eq!(
            updated
                .accounts
                .iter()
                .find(|a| a.account_id == ICLOUD_RESOURCE_ID)
                .unwrap()
                .emails
                .iter()
                .find(|e| e.id == e1)
                .unwrap()
                .local_note,
            "跨账号统一备注"
        );
        assert_eq!(
            updated
                .accounts
                .iter()
                .find(|a| a.account_id == acc2.account_id)
                .unwrap()
                .emails
                .iter()
                .find(|e| e.id == e2)
                .unwrap()
                .usage,
            "used"
        );
        let mut changed_count = 0usize;
        while let Ok(evt) = rx.try_recv() {
            if evt.name == "icloud.changed" {
                changed_count += 1;
            }
        }
        assert_eq!(
            changed_count, 1,
            "跨账号 update_local 应聚合推送一次 icloud.changed"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn cross_account_plan_delete_sync_unmatched_and_cancel_preserves_remaining_emails() {
        let now_val = 1_798_100_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-del")).unwrap(),
        ));
        let h = make_multi_harness_with_delete_concurrency(
            Arc::clone(&repo),
            Arc::clone(&now),
            Some(2),
            Some(1),
        );

        let acc_a = h.multi.add_account("国区账号").unwrap();
        let acc_b = h.multi.add_account("美区账号").unwrap();
        let acc_unbound = h.multi.add_account("未登录号").unwrap();

        let mk_email = |id: &str, email: &str, state: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: state.into(),
            created_at: ms_to_iso(Some(now_val - 5_000)).unwrap(),
        };

        {
            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(
                acc_a.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "key-a",
                    vec![
                        mk_email("a-1", "a1@icloud.com", "active"),
                        mk_email("a-2", "a2@icloud.com", "inactive"),
                    ],
                ))),
            );
            remotes.insert(
                acc_b.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "key-b",
                    vec![mk_email("b-1", "b1@icloud.com", "active")],
                ))),
            );
            remotes.insert(
                acc_unbound.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new("key-unbound", vec![]))),
            );
        }

        // 先同步 A 和 B 建立本地缓存；acc_unbound 保持未绑定
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        // 在云端 B 新增一个本地尚未缓存的邮箱 b-fresh@icloud.com
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .emails
            .push(mk_email("b-fresh", "b-fresh@icloud.com", "active"));

        // 1. plan_delete 仅基于本地缓存预分组，去重并保持归属
        let preview = h
            .multi
            .plan_delete(&[
                " A1@icloud.com ".into(),
                "a1@icloud.com".into(),
                "b-fresh@icloud.com".into(),
                "ghost@icloud.com".into(),
            ])
            .unwrap();
        assert_eq!(preview.total, 3);
        assert_eq!(preview.groups.len(), 1);
        assert_eq!(preview.groups[0].account_id, acc_a.account_id);
        assert_eq!(preview.groups[0].display_name, "国区账号");
        assert_eq!(preview.groups[0].emails, vec!["a1@icloud.com"]);
        assert_eq!(
            preview.unmatched,
            vec!["b-fresh@icloud.com", "ghost@icloud.com"]
        );

        // 2. 执行跨账号删除（sync_unmatched 默认开启）：自动同步已绑定空闲账号匹配 b-fresh，不触碰未绑定账号
        let progresses: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let prog_cb: DeleteProgressFn = {
            let p = Arc::clone(&progresses);
            Arc::new(move |patch| {
                p.lock().unwrap().push(patch);
            })
        };
        let res = h
            .multi
            .delete(
                &[
                    "a1@icloud.com".into(),
                    "b-fresh@icloud.com".into(),
                    "ghost@icloud.com".into(),
                ],
                None,
                None,
                Some(prog_cb),
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["count"], 2);
        assert_eq!(res["skipped"], 1);
        assert_eq!(res["remainingEmails"], json!([]));
        assert_eq!(res["unmatched"], json!(["ghost@icloud.com"]));
        // 核对各账号实际删除记录与未绑定账号零同步
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_a.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .deletes,
            vec![("a-1".into(), "active".into())]
        );
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_b.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .deletes,
            vec![("b-fresh".into(), "active".into())]
        );
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_unbound.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .syncs,
            0,
            "未绑定账号不应参与未命中自动同步"
        );
        // 进度事件应携带 currentAccountName 与 currentEmail
        {
            let patches = progresses.lock().unwrap();
            assert!(patches.iter().any(|p| {
                p.result.get("currentAccountName").and_then(Value::as_str) == Some("国区账号")
                    && p.result.get("currentEmail").and_then(Value::as_str) == Some("a1@icloud.com")
            }));
            assert!(patches.iter().any(|p| {
                p.result.get("currentAccountName").and_then(Value::as_str) == Some("美区账号")
                    && p.result.get("currentEmail").and_then(Value::as_str)
                        == Some("b-fresh@icloud.com")
            }));
        }

        // 3. sync_unmatched = Some(false) 时不触发同步，远端新增的未缓存邮箱保持 skipped
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .emails
            .push(mk_email("b-uncached", "b-uncached@icloud.com", "active"));
        let syncs_before = h
            .remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .syncs;
        let res_no_sync = h
            .multi
            .delete(&["b-uncached@icloud.com".into()], Some(false), None, None)
            .await
            .unwrap();
        assert_eq!(res_no_sync["count"], 0);
        assert_eq!(res_no_sync["skipped"], 1);
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_b.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .syncs,
            syncs_before
        );

        // 4. 跨账号批量删除中途 cancel_delete：在账号 A 删除第 1 个邮箱期间取消 -> 收尾当前邮箱后中断，不处理账号 A 第 2 个及账号 B，完整保留 remainingEmails
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .emails
            .push(mk_email("a-3", "a3@icloud.com", "active"));
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        let multi_for_cancel = Arc::clone(&h.multi);
        {
            let remotes = h.remotes.lock().unwrap();
            let mut ra = remotes.get(&acc_a.account_id).unwrap().lock().unwrap();
            ra.deletes.clear();
            ra.on_delete_enter = Some(Arc::new(move |email| {
                if email == "a2@icloud.com" {
                    let _ = multi_for_cancel.cancel_delete();
                }
            }));
            let mut rb = remotes.get(&acc_b.account_id).unwrap().lock().unwrap();
            rb.deletes.clear();
        }

        let cancel_patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cancel_cb: DeleteProgressFn = {
            let p = Arc::clone(&cancel_patches);
            Arc::new(move |patch| {
                p.lock().unwrap().push(patch);
            })
        };
        let cancel_res = h
            .multi
            .delete(
                &[
                    "a2@icloud.com".into(),
                    "a3@icloud.com".into(),
                    "b1@icloud.com".into(),
                ],
                Some(false),
                None,
                Some(cancel_cb),
            )
            .await
            .unwrap();
        assert_eq!(cancel_res["ok"], false);
        assert_eq!(cancel_res["cancelled"], true);
        assert_eq!(cancel_res["count"], 1);
        assert_eq!(cancel_res["processed"], 1);
        assert_eq!(cancel_res["total"], 3);
        assert_eq!(
            cancel_res["remainingEmails"],
            json!(["a3@icloud.com", "b1@icloud.com"])
        );
        // 账号 B 绝不应被触发删除
        assert!(h
            .remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .deletes
            .is_empty());
        // 终态进度应标记 cancelled 且 blocks_update = Some(false)
        let last_patch = cancel_patches.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last_patch.state.as_deref(), Some("cancelled"));
        assert_eq!(last_patch.stage, "cancelled");
        assert_eq!(last_patch.blocks_update, Some(false));
        assert_eq!(
            last_patch.result["remainingEmails"],
            json!(["a3@icloud.com", "b1@icloud.com"])
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn multi_manager_handles_sync_fault_tolerance_cancel_during_sync_atomicity_and_no_resurrection(
    ) {
        let now_val = 1_798_200_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-edge")).unwrap(),
        ));
        let h = make_multi_harness_with_delete_concurrency(
            Arc::clone(&repo),
            Arc::clone(&now),
            Some(2),
            Some(1),
        );

        let acc_a = h.multi.add_account("账号 A").unwrap();
        let acc_b = h.multi.add_account("账号 B").unwrap();

        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 1_000)).unwrap(),
        };

        {
            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(
                acc_a.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "edge-a",
                    vec![mk_email("ea-1", "ea1@icloud.com")],
                ))),
            );
            remotes.insert(
                acc_b.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "edge-b",
                    vec![mk_email("eb-1", "eb1@icloud.com")],
                ))),
            );
        }
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        // 1. 仅停止账号 A：账号 B 的 enabled 与 next_run_at 不受影响
        h.multi.stop(&acc_a.account_id).unwrap();
        assert!(
            !h.multi
                .account_state(&acc_a.account_id)
                .unwrap()
                .config
                .enabled
        );
        assert!(
            h.multi
                .account_state(&acc_b.account_id)
                .unwrap()
                .config
                .enabled
        );
        assert!(h
            .multi
            .account_state(&acc_b.account_id)
            .unwrap()
            .next_run_at
            .is_some());

        // 2. 跨账号 update_local 原子校验：B 的 ID 无效时，A 不得被部分写入
        let bad_update = h.multi.update_local(&IcloudLocalUpdateInput {
            items: vec![
                IcloudUpdateLocalItem {
                    account_id: acc_a.account_id.clone(),
                    id: "ea-1".into(),
                },
                IcloudUpdateLocalItem {
                    account_id: acc_b.account_id.clone(),
                    id: "non-existent".into(),
                },
            ],
            usage: Some("used".into()),
            local_note: Some("不应落盘".into()),
        });
        assert!(bad_update.is_err());
        assert_eq!(
            h.multi.account_state(&acc_a.account_id).unwrap().emails[0].usage,
            "unknown"
        );
        assert_eq!(
            h.multi.account_state(&acc_a.account_id).unwrap().emails[0].local_note,
            ""
        );

        // 3. sync_unmatched 容错：账号 A 同步报超时失败，仍继续同步账号 B 并匹配删除未缓存邮箱
        {
            let remotes = h.remotes.lock().unwrap();
            remotes
                .get(&acc_a.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .sync_error = Some(IcloudError::new("timeout", "A 同步超时"));
            remotes
                .get(&acc_b.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .emails
                .push(mk_email("eb-late", "eb-late@icloud.com"));
        }
        let fault_res = h
            .multi
            .delete(&["eb-late@icloud.com".into()], None, None, None)
            .await
            .unwrap();
        assert_eq!(fault_res["ok"], true);
        assert_eq!(fault_res["count"], 1);
        assert_eq!(fault_res["skipped"], 0);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .sync_error = None;

        // 4. sync_unmatched 期间收到 cancel_delete：立即中止后续账号同步并保留全部 remainingEmails
        let b_syncs_before = h
            .remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .syncs;
        let multi_for_cancel = Arc::clone(&h.multi);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .on_sync_enter = Some(Arc::new(move || {
            let _ = multi_for_cancel.cancel_delete();
        }));
        let cancel_sync_res = h
            .multi
            .delete(
                &[
                    "unmatched-1@icloud.com".into(),
                    "unmatched-2@icloud.com".into(),
                ],
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(cancel_sync_res["ok"], false);
        assert_eq!(cancel_sync_res["cancelled"], true);
        assert_eq!(
            cancel_sync_res["remainingEmails"],
            json!(["unmatched-1@icloud.com", "unmatched-2@icloud.com"])
        );
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_b.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .syncs,
            b_syncs_before,
            "sync_unmatched 中途取消后不应再同步后续账号"
        );
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .on_sync_enter = None;

        // 5. 并发发起第二个跨账号 delete 必须返回 RESOURCE_BUSY
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .delete_delay_ms = 120;
        let m_bg = Arc::clone(&h.multi);
        let first_del = tokio::spawn(async move {
            m_bg.delete(&["eb1@icloud.com".into()], Some(false), None, None)
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second_err = h
            .multi
            .delete(&["ea1@icloud.com".into()], Some(false), None, None)
            .await
            .unwrap_err();
        assert_eq!(second_err.code, codes::RESOURCE_BUSY);
        first_del.await.unwrap().unwrap();

        // 6. purge_profile=false 保留磁盘目录；移除全部账号后重启不复活旧账号
        let dir_a = resolve_icloud_profile_dir(&h.dir, &acc_a.profile_rel).unwrap();
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::write(dir_a.join("keep.txt"), "keep").unwrap();
        h.multi.remove_account(&acc_a.account_id, false).unwrap();
        assert!(
            dir_a.exists(),
            "purge_profile=false 必须保留磁盘 Profile 目录"
        );
        h.multi.remove_account(&acc_b.account_id, true).unwrap();
        assert!(h.multi.overview().accounts.is_empty());
        h.multi.shutdown().await;

        let h2 = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), Some(2));
        assert!(
            h2.multi.overview().accounts.is_empty(),
            "清空全部账号后重启不得复活旧账号"
        );
        h2.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
        let _ = std::fs::remove_dir_all(&h2.dir);
    }

    #[tokio::test]
    async fn review_regression_cancel_delete_live_progress_and_semaphore_wait_wakes_on_stop_or_drain(
    ) {
        let now_val = 1_798_300_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-review-reg")).unwrap(),
        ));
        // 并发信号量设为 1，便于精确测试排队等待唤醒与单并发取消游标
        let h = make_multi_harness_with_delete_concurrency(
            Arc::clone(&repo),
            Arc::clone(&now),
            Some(1),
            Some(1),
        );

        let acc_a = h.multi.add_account("主号 A").unwrap();
        let acc_b = h.multi.add_account("副号 B").unwrap();

        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 2_000)).unwrap(),
        };

        {
            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(
                acc_a.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "rev-a",
                    vec![
                        mk_email("ra-1", "ra1@icloud.com"),
                        mk_email("ra-2", "ra2@icloud.com"),
                        mk_email("ra-3", "ra3@icloud.com"),
                    ],
                ))),
            );
            remotes.insert(
                acc_b.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "rev-b",
                    vec![mk_email("rb-1", "rb1@icloud.com")],
                ))),
            );
        }
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        // 1. 在账号 A 删除第 2 个邮箱（ra2）时触发 cancel_delete：
        //    - cancelling 补丁必须携带实时 processed=1, count=1, currentEmail="ra2@icloud.com", remainingEmails=["ra2","ra3","rb1"]
        //    - 批量删除期间 is_delete_active / is_any_active 为 true，且 remove_account 返回 RESOURCE_BUSY
        let multi_for_hook = Arc::clone(&h.multi);
        let acc_b_id_for_hook = acc_b.account_id.clone();
        let saw_active_and_busy = Arc::new(AtomicBool::new(false));
        let saw_flag = Arc::clone(&saw_active_and_busy);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .on_delete_enter = Some(Arc::new(move |email| {
            if email == "ra2@icloud.com" {
                let remove_err = multi_for_hook
                    .remove_account(&acc_b_id_for_hook, false)
                    .unwrap_err();
                if multi_for_hook.is_delete_active()
                    && multi_for_hook.is_any_active()
                    && remove_err.code == codes::RESOURCE_BUSY
                {
                    saw_flag.store(true, Ordering::SeqCst);
                }
                let _ = multi_for_hook.cancel_delete();
            }
        }));

        let patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cb: DeleteProgressFn = {
            let p = Arc::clone(&patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };
        let res = h
            .multi
            .delete(
                &[
                    "ra1@icloud.com".into(),
                    "ra2@icloud.com".into(),
                    "ra3@icloud.com".into(),
                    "rb1@icloud.com".into(),
                ],
                Some(false),
                None,
                Some(cb),
            )
            .await
            .unwrap();
        assert!(saw_active_and_busy.load(Ordering::SeqCst));
        assert!(!h.multi.is_delete_active());
        assert_eq!(res["cancelled"], true);
        assert_eq!(res["processed"], 2);
        assert_eq!(res["count"], 2);
        assert_eq!(
            res["remainingEmails"],
            json!(["ra3@icloud.com", "rb1@icloud.com"])
        );

        let cancelling_patch = patches
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.stage == "cancelling" && p.message.contains("正在停止批量删除"))
            .cloned()
            .expect("cancel_delete 必须推送 cancelling 进度补丁");
        assert_eq!(cancelling_patch.result["processed"], 1);
        assert_eq!(cancelling_patch.result["count"], 1);
        assert_eq!(cancelling_patch.result["skipped"], 0);
        assert_eq!(cancelling_patch.result["currentAccountName"], "主号 A");
        assert_eq!(cancelling_patch.result["currentEmail"], "ra2@icloud.com");
        assert_eq!(
            cancelling_patch.result["remainingEmails"],
            json!(["ra2@icloud.com", "ra3@icloud.com", "rb1@icloud.com"])
        );

        // 2. 后台信号量（permits=1）被账号 A 长时间占用时，账号 B 的 tick 排队等待：
        //    对账号 B 调用 stop() 必须立即唤醒退出排队，无需等待账号 A 释放信号量
        for aid in [&acc_a.account_id, &acc_b.account_id] {
            h.multi
                .save_config(
                    aid,
                    &json!({
                        "enabled": true,
                        "mode": "single",
                        "batchSize": 1,
                        "intervalMinutes": 30,
                        "label": "G",
                        "note": "",
                        "networkMode": "direct"
                    }),
                )
                .unwrap();
        }
        now.fetch_add(HOUR_MS, Ordering::SeqCst);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .create_delay_ms = 350;

        let m_a = Arc::clone(&h.multi);
        let id_a = acc_a.account_id.clone();
        let t_a = tokio::spawn(async move { m_a.tick_account(&id_a).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let m_b = Arc::clone(&h.multi);
        let id_b = acc_b.account_id.clone();
        let t_b = tokio::spawn(async move { m_b.tick_account(&id_b).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 此时账号 A 仍在持锁，立即停止账号 B -> t_b 必须在极短时间内退出且 creates == 0
        h.multi.stop(&acc_b.account_id).unwrap();
        tokio::time::timeout(Duration::from_millis(120), t_b)
            .await
            .expect("stop() 必须立即唤醒等待信号量的后台 tick")
            .unwrap();
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_b.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .creates,
            0
        );
        t_a.await.unwrap();

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn review2_regression_field_rollback_account_b_failure_sync_cancel_message_and_concurrent_add(
    ) {
        let now_val = 1_798_400_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-review2")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), Some(2));

        // 1. 并发 add_account 必须生成严格递增且互不重复的 sort_order 与唯一 account_id
        let mut add_handles = Vec::new();
        for idx in 0..4 {
            let m = Arc::clone(&h.multi);
            add_handles.push(tokio::task::spawn_blocking(move || {
                m.add_account(&format!("并发号 {idx}")).unwrap()
            }));
        }
        let mut added = Vec::new();
        for handle in add_handles {
            added.push(handle.await.unwrap());
        }
        added.sort_by_key(|a| a.sort_order);
        let orders: Vec<i32> = added.iter().map(|a| a.sort_order).collect();
        assert_eq!(orders, vec![0, 1, 2, 3]);

        let acc_a = added[0].clone();
        let acc_b = added[1].clone();
        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unknown".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 2_000)).unwrap(),
        };
        {
            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(
                acc_a.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "r2-a",
                    vec![mk_email("r2a-1", "r2a1@icloud.com")],
                ))),
            );
            remotes.insert(
                acc_b.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "r2-b",
                    vec![mk_email("r2b-1", "r2b1@icloud.com")],
                ))),
            );
        }
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        // 2. 字段级回滚：只读数据库下 update_local 失败仅回滚 usage/local_note，绝不破坏已有 pending_create
        let worker_a = h.multi.get_worker(&acc_a.account_id).unwrap();
        {
            let mut st = worker_a.state.lock().unwrap();
            st.data.pending_create = Some(PendingCreateIntent {
                email: "keep-intent@icloud.com".into(),
                at: now_val,
                confirmed: false,
            });
        }
        repo.lock().unwrap().set_query_only_for_tests(true).unwrap();
        let ro_err = h.multi.update_local(&IcloudLocalUpdateInput {
            items: vec![IcloudUpdateLocalItem {
                account_id: acc_a.account_id.clone(),
                id: "r2a-1".into(),
            }],
            usage: Some("used".into()),
            local_note: Some("只读应回滚".into()),
        });
        assert!(ro_err.is_err());
        assert_eq!(
            h.multi.account_state(&acc_a.account_id).unwrap().emails[0].usage,
            "unknown"
        );
        assert_eq!(
            h.multi.account_state(&acc_a.account_id).unwrap().emails[0].local_note,
            ""
        );
        assert_eq!(
            worker_a
                .snapshot_stored_data()
                .pending_create
                .as_ref()
                .map(|p| p.email.as_str()),
            Some("keep-intent@icloud.com"),
            "update_local 失败回滚不得覆盖其他并发字段"
        );
        repo.lock()
            .unwrap()
            .set_query_only_for_tests(false)
            .unwrap();
        worker_a.state.lock().unwrap().data.pending_create = None;

        // 3. sync_unmatched 期间 cancel_delete：不得在非删除中的 worker 上残留“正在停止批量删除”的 last_message
        let multi_for_cancel = Arc::clone(&h.multi);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .on_sync_enter = Some(Arc::new(move || {
            let _ = multi_for_cancel.cancel_delete();
        }));
        let cancelled = h
            .multi
            .delete(&["ghost-sync@icloud.com".into()], None, None, None)
            .await
            .unwrap();
        assert_eq!(cancelled["cancelled"], true);
        assert!(
            !h.multi
                .account_state(&acc_a.account_id)
                .unwrap()
                .last_message
                .contains("正在停止批量删除"),
            "sync_unmatched 阶段取消不应覆写同步账号的 last_message"
        );
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .on_sync_enter = None;

        // 4. 账号 A 删除成功后账号 B 同步失败：最后进度补丁必须保留 A 的已完成进度与仅剩 B 的 remainingEmails
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .sync_error = Some(IcloudError::new("auth", "账号 B 登录已失效"));
        let patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cb: DeleteProgressFn = {
            let p = Arc::clone(&patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };
        let err = h
            .multi
            .delete(
                &["r2a1@icloud.com".into(), "r2b1@icloud.com".into()],
                Some(false),
                None,
                Some(cb),
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("登录已失效"));
        let last = patches.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.result["processed"], 1);
        assert_eq!(last.result["count"], 1);
        assert_eq!(last.result["currentAccountId"], acc_b.account_id);
        assert_eq!(last.result["remainingEmails"], json!(["r2b1@icloud.com"]));

        // 5. 排空期即使账号未启用，独立 worker.run_now() 仍应优先返回 AGENT_DRAINING
        h.multi.stop(&acc_a.account_id).unwrap();
        h.multi.set_draining(true);
        assert_eq!(
            worker_a.run_now(None).await.unwrap_err().code,
            codes::AGENT_DRAINING
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn review3_regression_draining_mid_tick_linearized_writes_stale_close_and_drain_delete() {
        let now_val = 1_798_500_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-review3")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), Some(2));

        let acc_a = h.multi.add_account("三审主号").unwrap();
        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unknown".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 2_000)).unwrap(),
        };
        {
            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(
                acc_a.account_id.clone(),
                Arc::new(Mutex::new(MockRemote::new(
                    "r3-a",
                    vec![mk_email("r3a-1", "r3a1@icloud.com")],
                ))),
            );
        }
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi
            .save_config(
                &acc_a.account_id,
                &json!({
                    "enabled": true,
                    "mode": "single",
                    "batchSize": 1,
                    "intervalMinutes": 30,
                    "label": "G",
                    "note": "",
                    "networkMode": "direct"
                }),
            )
            .unwrap();

        // 1. 调度器在途执行 tick() 期间触发 set_draining(true)：不得粗暴 abort 泄漏浏览器，须收尾并停泊等待恢复
        now.fetch_add(HOUR_MS, Ordering::SeqCst);
        let entered = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        {
            let remotes = h.remotes.lock().unwrap();
            let mut ra = remotes.get(&acc_a.account_id).unwrap().lock().unwrap();
            ra.create_delay_ms = 120;
            let m_drain = Arc::clone(&h.multi);
            let entered_flag = Arc::clone(&entered);
            ra.on_create_enter = Some(Arc::new(move || {
                entered_flag.store(true, Ordering::SeqCst);
                // 20ms 后触发 set_draining(true)，精确命中 browser.create().await 挂起窗口，验证不会粗暴 abort 泄漏浏览器
                let m = Arc::clone(&m_drain);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    m.set_draining(true);
                });
            }));
            let exited_flag = Arc::clone(&exited);
            ra.on_create_exit = Some(Arc::new(move || {
                exited_flag.store(true, Ordering::SeqCst);
            }));
        }
        h.multi.start_scheduler();
        let worker_a = h.multi.get_worker(&acc_a.account_id).unwrap();

        // 等待调度器触发 tick -> create 进入并完整收尾（最长 3s）
        let mut converged = false;
        for _ in 0..60 {
            if exited.load(Ordering::SeqCst) && !worker_a.is_busy() {
                converged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(entered.load(Ordering::SeqCst), "调度器应已进入 tick 创建");
        assert!(
            converged,
            "set_draining(true) 不得粗暴 abort 在途 tick，必须优雅收尾"
        );
        assert!(
            worker_a.worker.lock().await.is_none(),
            "优雅收尾后不得泄漏 owned worker 浏览器句柄"
        );
        assert!(
            worker_a.scheduler_running.load(Ordering::SeqCst),
            "排空期调度器应停泊保持存活以便无竞态恢复"
        );
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc_a.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .creates,
            1
        );

        // 恢复排空并清理回调
        {
            let remotes = h.remotes.lock().unwrap();
            let mut ra = remotes.get(&acc_a.account_id).unwrap().lock().unwrap();
            ra.create_delay_ms = 0;
            ra.on_create_enter = None;
            ra.on_create_exit = None;
        }
        h.multi.set_draining(false);
        assert!(worker_a.scheduler_running.load(Ordering::SeqCst));

        // 2. 并发 rename_account 必须严格线性化，内存 display_name 与 SQLite 记录绝不分叉
        let mut rename_handles = Vec::new();
        for idx in 0..8 {
            let m = Arc::clone(&h.multi);
            let aid = acc_a.account_id.clone();
            rename_handles.push(tokio::task::spawn_blocking(move || {
                m.rename_account(&aid, &format!("并发重命名-{idx}"))
                    .unwrap()
            }));
        }
        for handle in rename_handles {
            handle.await.unwrap();
        }
        let mem_name = h
            .multi
            .account_state(&acc_a.account_id)
            .unwrap()
            .display_name;
        let db_name = repo
            .lock()
            .unwrap()
            .get_icloud_account(&acc_a.account_id)
            .unwrap()
            .unwrap()
            .display_name;
        assert_eq!(mem_name, db_name, "并发重命名后内存与数据库显示名必须一致");

        // 3. 并发 update_local 与 create(before_submit) 序列化落盘，互不覆盖持久状态
        now.fetch_add(2 * HOUR_MS, Ordering::SeqCst);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .create_delay_ms = 60;
        let m_create = Arc::clone(&h.multi);
        let aid_c = acc_a.account_id.clone();
        let create_task = tokio::spawn(async move { m_create.create(&aid_c, None).await });
        for step in 0..10 {
            let _ = h.multi.update_local(&IcloudLocalUpdateInput {
                items: vec![IcloudUpdateLocalItem {
                    account_id: acc_a.account_id.clone(),
                    id: "r3a-1".into(),
                }],
                usage: Some("used".into()),
                local_note: Some(format!("note-{step}")),
            });
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        create_task.await.unwrap().unwrap();
        let persisted: IcloudStoredData = serde_json::from_str(
            &repo
                .lock()
                .unwrap()
                .get_icloud_account(&acc_a.account_id)
                .unwrap()
                .unwrap()
                .data_json,
        )
        .unwrap();
        let updated_row = persisted
            .emails
            .iter()
            .find(|e| e.id == "r3a-1")
            .expect("r3a-1 必须存在于持久化列表中");
        assert_eq!(updated_row.usage, "used");
        assert_eq!(updated_row.local_note, "note-9");
        assert!(
            persisted.emails.len() >= 3,
            "并发 update_local 不得丢失同时创建成功的邮箱"
        );

        // 4. 旧浏览器实例触发延迟 on_closed 不得误关新打开的手动浏览器
        type CloseHookList = Arc<Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>>;
        let captured_closes: CloseHookList = Arc::new(Mutex::new(Vec::new()));
        let closes_for_factory = Arc::clone(&captured_closes);
        let clock_standalone: ClockFn = Arc::new(move || now_val);
        let remote_standalone = Arc::new(Mutex::new(MockRemote::new("r3-manual", vec![])));
        let remote_for_factory = Arc::clone(&remote_standalone);
        let clock_for_factory = Arc::clone(&clock_standalone);
        let standalone_repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("r3-stale-close")).unwrap(),
        ));
        let (tx_s, _) = broadcast::channel(32);
        let browser_runs_s = Arc::new(BrowserRunRegistry::new(tx_s.clone()));
        let dir_s = std::env::temp_dir().join(format!("icloud-r3-stale-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir_s).unwrap();
        let proxies_s = Arc::new(ProxyManager::new(
            Arc::clone(&standalone_repo),
            dir_s.clone(),
            dir_s.clone(),
            dir_s.clone(),
        ));
        let launcher_s = Arc::new(BrowserLauncher::new(
            Arc::clone(&browser_runs_s),
            Arc::new(HeadlessIdentityCache::default()),
            Arc::clone(&standalone_repo),
            SealingBox::from_master_key(&MasterKey::generate()),
            proxies_s,
            dir_s.clone(),
        ));
        let manual_worker = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
            account_id: "icloud_manual_test".into(),
            display_name: "手动窗口测试".into(),
            sort_order: 0,
            profile_rel: "icloud-profiles/icloud_manual_test".into(),
            created_at: now_val,
            initial_data: None,
            repo: standalone_repo,
            browser_runs: browser_runs_s,
            launcher: launcher_s,
            events_tx: tx_s,
            data_dir: dir_s.clone(),
            endpoints: IcloudEndpointConfig::default(),
            global_config: None,
            background_semaphore: None,
            on_changed: None,
            clock: Some(clock_standalone),
            browser_factory: Some(Arc::new(move |hooks| {
                closes_for_factory
                    .lock()
                    .unwrap()
                    .push(Arc::clone(&hooks.on_closed));
                Arc::new(MockDriver {
                    remote: Arc::clone(&remote_for_factory),
                    hooks,
                    clock: Arc::clone(&clock_for_factory),
                    seq: AtomicU64::new(0),
                })
            })),
        });
        manual_worker.open(None).await.unwrap();
        manual_worker.close().await.unwrap();
        manual_worker.open(None).await.unwrap();
        assert!(manual_worker.is_browser_open());
        let hooks_snapshot = captured_closes.lock().unwrap().clone();
        assert_eq!(hooks_snapshot.len(), 2);
        // 触发第 1 个已关闭旧浏览器的 on_closed：不得误关第 2 个新手动窗口
        (hooks_snapshot[0])();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            manual_worker.is_browser_open(),
            "旧浏览器延迟触发的 on_closed 不得误关新手动窗口"
        );
        // 触发第 2 个当前手动浏览器的 on_closed：应正确释放句柄
        (hooks_snapshot[1])();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !manual_worker.is_browser_open(),
            "当前手动浏览器的 on_closed 应正确关闭并复位 browser_open"
        );
        manual_worker.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir_s);

        // 5. 批量删除预同步阶段触发 cancel_all_sync（同时置 draining + cancel_flag）：必须返回 CANCELLED 错误而非 Ok(cancelled)
        let m_stop_all = Arc::clone(&h.multi);
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_a.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .on_sync_enter = Some(Arc::new(move || {
            m_stop_all.cancel_all_sync();
        }));
        let drain_del_err = h
            .multi
            .delete(&["r3a1@icloud.com".into()], Some(false), None, None)
            .await
            .unwrap_err();
        assert_eq!(
            drain_del_err.code,
            codes::CANCELLED,
            "排空/停机信号优先于 cancel_flag，应返回 CANCELLED 错误"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn icloud_proxy_binding_is_per_account_for_login_automatic_create_and_bulk_delete() {
        let now = Arc::new(AtomicI64::new(1_798_300_000_000));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("icloud-proxy")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);
        let mut store = repo.lock().unwrap().read_proxy_store().unwrap();
        for (index, id) in ["node-a", "node-b", "disabled"].into_iter().enumerate() {
            store.nodes.push(crate::network::StoredProxyNode {
                id: id.into(),
                sort_order: index as i32,
                name: id.into(),
                custom_name: None,
                source_id: None,
                port_slot: Some(index as u32),
                raw: json!({"type":"http", "server":"127.0.0.1", "port":8080}),
                enabled: id != "disabled",
                missing: false,
                direct_outbound: false,
            });
        }
        repo.lock().unwrap().write_proxy_store(&store).unwrap();
        let manager = &h.multi;
        for invalid in ["disabled", "deleted", "  "] {
            assert!(manager
                .add_account_with_options("无效", None, Some(invalid))
                .is_err());
        }
        let a = manager
            .add_account_with_options("账号 A", Some("global"), Some("node-a"))
            .unwrap();
        let b = manager.add_account("账号 B").unwrap();
        let mut cfg = json!({
            "enabled": true, "mode": "single", "intervalMinutes": 1, "label": "G",
            "networkMode": "direct"
        });
        // 旧客户端只更新申请策略时保留绑定。
        manager.save_config(&a.account_id, &cfg).unwrap();
        assert_eq!(
            load_account_stored_data(&repo, &a.account_id)
                .parsed_config()
                .proxy_id
                .as_deref(),
            Some("node-a")
        );
        cfg["proxyId"] = json!("disabled");
        assert!(manager.save_config(&b.account_id, &cfg).is_err());
        cfg["proxyId"] = json!("node-b");
        manager.save_config(&b.account_id, &cfg).unwrap();
        {
            let db = repo.lock().unwrap();
            assert_eq!(
                db.list_referenced_proxy_ids(&store.network).unwrap(),
                HashSet::from(["node-a".into(), "node-b".into()])
            );
            assert_eq!(
                db.binding_labels_for_proxy("node-a", &store.network)
                    .unwrap(),
                ["iCloud 账号「账号 A」"]
            );
        }

        manager.open(&a.account_id, None).await.unwrap();
        let err = manager.save_config(&a.account_id, &cfg).unwrap_err();
        assert!(err.message.contains("出口节点"));
        manager.sync(&a.account_id, None).await.unwrap();
        manager.close(&a.account_id).await.unwrap();
        manager.sync(&b.account_id, None).await.unwrap();
        let remote_a = Arc::clone(&h.remotes.lock().unwrap()[&a.account_id]);
        let remote_b = Arc::clone(&h.remotes.lock().unwrap()[&b.account_id]);
        // 让两个模拟账号分别申请 new-1 和 new-2，随后一次跨账号删除。
        remote_b.lock().unwrap().creates = 1;
        now.fetch_add(61_000, Ordering::SeqCst);
        manager.tick_account(&a.account_id).await.unwrap();
        manager.create(&b.account_id, None).await.unwrap();
        manager
            .delete(
                &["new-1@icloud.com".into(), "new-2@icloud.com".into()],
                Some(false),
                None,
                None,
            )
            .await
            .unwrap();
        for (remote, node, headed) in [(&remote_a, "node-a", true), (&remote_b, "node-b", false)] {
            let r = remote.lock().unwrap();
            assert_eq!(r.deletes.len(), 1);
            assert_eq!(
                r.launch_routes,
                [
                    (headed, Some(node.into())),
                    (false, Some(node.into())),
                    (false, Some(node.into()))
                ]
            );
        }

        // 订阅不再包含节点时，保留失效记录，启动失败且不能落回直连。
        store.nodes.retain(|n| n.id != "node-a");
        repo.lock().unwrap().write_proxy_store(&store).unwrap();
        assert!(repo
            .lock()
            .unwrap()
            .read_proxy_store()
            .unwrap()
            .nodes
            .iter()
            .any(|n| n.id == "node-a" && n.missing && !n.enabled));
        let binding = load_account_stored_data(&repo, &a.account_id).parsed_config();
        let cancel = CancellationToken::new();
        let failed = manager
            .launcher
            .prepare_icloud_spec(
                &a.account_id,
                (&a.profile_rel, None),
                &binding,
                true,
                None,
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(failed.code, codes::PROXY_UNAVAILABLE);

        cfg["proxyId"] = Value::Null;
        manager.save_config(&a.account_id, &cfg).unwrap();
        let direct = load_account_stored_data(&repo, &a.account_id).parsed_config();
        assert!(direct.proxy_id.is_none());
        let spec = manager
            .launcher
            .prepare_icloud_spec(
                &a.account_id,
                (&a.profile_rel, None),
                &direct,
                false,
                None,
                &cancel,
            )
            .await
            .unwrap();
        let args = crate::browser::launcher::build_interactive_args(&spec, 9222);
        assert!(!args.iter().any(|arg| arg.contains("proxy")));
        assert_eq!(
            repo.lock()
                .unwrap()
                .list_referenced_proxy_ids(&store.network)
                .unwrap(),
            HashSet::from(["node-b".into()])
        );
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn icloud_site_config_creation_guard_and_auto_detection() {
        let now_val = 1_798_300_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("site-compat")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), Some(2));

        // 1. 默认添加账号站点为 cn；显式指定 global 时保存为 global；非法站点直接拒绝
        let acc_cn = h.multi.add_account("国区默认号").unwrap();
        assert_eq!(acc_cn.config.site.as_deref(), Some("cn"));

        let acc_global = h
            .multi
            .add_account_with_site("美区国际号", Some("global"))
            .unwrap();
        assert_eq!(acc_global.config.site.as_deref(), Some("global"));

        let bad_err = h
            .multi
            .add_account_with_site("非法站点号", Some("jp"))
            .unwrap_err();
        assert_eq!(bad_err.code, codes::VALIDATION_FAILED);

        {
            let mut remote = MockRemote::new("global-account-key", vec![]);
            remote.detected_site = Some("global".into());
            h.remotes
                .lock()
                .unwrap()
                .insert(acc_cn.account_id.clone(), Arc::new(Mutex::new(remote)));
        }

        let base_cfg = |label: &str, site: Option<&str>| {
            let mut v = json!({
                "enabled": false,
                "intervalMinutes": 30,
                "label": label,
                "note": "",
                "networkMode": "direct",
            });
            if let Some(s) = site {
                v.as_object_mut().unwrap().insert("site".into(), json!(s));
            }
            v
        };

        // 2. 浏览器打开状态下禁止修改访问站点，关闭后允许切换并持久化
        h.multi.open(&acc_cn.account_id, None).await.unwrap();
        let open_err = h
            .multi
            .save_config(&acc_cn.account_id, &base_cfg("GptAccount", Some("global")))
            .unwrap_err();
        assert_eq!(open_err.code, codes::VALIDATION_FAILED);
        assert!(open_err.message.contains("访问站点"));

        h.multi.close(&acc_cn.account_id).await.unwrap();
        h.multi
            .save_config(&acc_cn.account_id, &base_cfg("GptAccount", Some("global")))
            .unwrap();
        let switched = h.multi.account_state(&acc_cn.account_id).unwrap();
        assert_eq!(switched.config.site.as_deref(), Some("global"));
        // 仅改其他配置字段且省略 site 时保留当前站点值
        h.multi
            .save_config(&acc_cn.account_id, &base_cfg("国际测试", None))
            .unwrap();
        let preserved = h.multi.account_state(&acc_cn.account_id).unwrap();
        assert_eq!(preserved.config.site.as_deref(), Some("global"));
        assert_eq!(preserved.config.label, "国际测试");

        // 切回 cn 供后续自动探测测试
        h.multi
            .save_config(&acc_cn.account_id, &base_cfg("国际测试", Some("cn")))
            .unwrap();

        // 3. 同步结果带有 detected_site="global" 时自动纠偏并落盘
        h.multi.sync(&acc_cn.account_id, None).await.unwrap();
        let synced = h.multi.account_state(&acc_cn.account_id).unwrap();
        assert_eq!(synced.config.site.as_deref(), Some("global"));

        // 4. 登录错账号（account_key 不匹配）时必须在改写 site 之前拒绝
        {
            let remotes = h.remotes.lock().unwrap();
            let mut remote = remotes.get(&acc_cn.account_id).unwrap().lock().unwrap();
            remote.account_key = "different-account-key".into();
            remote.detected_site = Some("cn".into());
        }
        let mismatch_err = h.multi.sync(&acc_cn.account_id, None).await.unwrap_err();
        assert!(mismatch_err.message.contains("不同的 Apple 账号"));
        let after_mismatch = h.multi.account_state(&acc_cn.account_id).unwrap();
        assert_eq!(
            after_mismatch.config.site.as_deref(),
            Some("global"),
            "账号指纹不匹配时不得覆盖已保存的访问站点"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn same_dsid_switching_between_global_and_cn_recovers_needs_login_and_migrates_account_key(
    ) {
        use crate::browser::icloud::model::{compute_account_key, compute_equivalent_account_keys};

        let now = Arc::new(AtomicI64::new(1_798_350_000_000));
        let dsid = "19405949252";
        let global_host = "p169-maildomainws.icloud.com";
        let cn_host = "p214-maildomainws.icloud.com.cn";
        let global_key = compute_account_key(global_host, dsid);
        let cn_key = compute_account_key(cn_host, dsid);
        assert_ne!(global_key, cn_key);

        let initial_email = IcloudEmailDto {
            id: "hme-1".into(),
            email: "existing@icloud.com".into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unknown".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(1_792_650_000_000)).unwrap(),
        };

        let remote = Arc::new(Mutex::new(MockRemote::new(
            global_key.clone(),
            vec![initial_email.clone()],
        )));
        remote.lock().unwrap().detected_site = Some("global".into());
        remote.lock().unwrap().equivalent_account_keys =
            compute_equivalent_account_keys(global_host, dsid);

        let mgr = make_test_worker(Arc::clone(&now), Arc::clone(&remote));

        // 1. 先在国际版同步绑定，并写入本地备注与使用状态
        mgr.sync(None).await.unwrap();
        mgr.update_local_ids(&["hme-1".into()], Some("used"), Some("保留备注"))
            .unwrap();
        assert_eq!(mgr.state().status, "idle");
        assert_eq!(mgr.state().config.site.as_deref(), Some("global"));
        assert_eq!(
            mgr.snapshot_stored_data().account_key.as_deref(),
            Some(global_key.as_str())
        );

        // 2. 模拟掉登录（needs_login）后，用户在浏览器登录同一 Apple ID 的中国大陆版，并把配置改为 cn
        mgr.record_failure("sync", &IcloudError::new("auth", "需要登录"));
        assert_eq!(mgr.state().status, "needs_login");
        mgr.save_config(&json!({
            "enabled": false,
            "mode": "until_limit",
            "batchSize": 5,
            "intervalMinutes": 61,
            "label": "G",
            "note": "",
            "networkMode": "direct",
            "site": "cn"
        }))
        .unwrap();
        assert_eq!(mgr.state().status, "needs_login");

        // 3. 模拟打开浏览器后页面自动触发被动 /hme/list（is_busy == false），返回同一 dsid 的 cn 指纹
        let passive_cn_snap = IcloudListSnapshot {
            account_key: cn_key.clone(),
            equivalent_account_keys: compute_equivalent_account_keys(cn_host, dsid),
            emails: vec![initial_email.clone()],
            sequence: 10,
            detected_site: Some("cn".into()),
        };
        mgr.accept_list(&passive_cn_snap).unwrap();
        let after_cn = mgr.state();
        assert_eq!(
            after_cn.status, "idle",
            "同一 dsid 切换中国大陆版后应立即变为就绪"
        );
        assert_eq!(after_cn.config.site.as_deref(), Some("cn"));
        assert!(
            after_cn.last_message.contains("中国大陆版"),
            "被动登录同步应更新状态提示而非残留旧报错：{}",
            after_cn.last_message
        );
        assert_eq!(
            mgr.snapshot_stored_data().account_key.as_deref(),
            Some(cn_key.as_str()),
            "accountKey 应平滑迁移为当前站点的指纹"
        );
        assert_eq!(after_cn.emails[0].usage, "used");
        assert_eq!(after_cn.emails[0].local_note, "保留备注");

        // 4. 反向切回国际版（通过 sync()）也应平滑通过并自动校准 site 与 accountKey
        {
            let mut r = remote.lock().unwrap();
            r.account_key = global_key.clone();
            r.equivalent_account_keys = compute_equivalent_account_keys(global_host, dsid);
            r.detected_site = Some("global".into());
        }
        mgr.sync(None).await.unwrap();
        assert_eq!(mgr.state().status, "idle");
        assert_eq!(mgr.state().config.site.as_deref(), Some("global"));
        assert_eq!(
            mgr.snapshot_stored_data().account_key.as_deref(),
            Some(global_key.as_str())
        );

        // 5. 换成不同 dsid 的其他 Apple ID（即使带了对侧等价指纹）仍必须被严格拦截
        let other_dsid = "99999999999";
        {
            let mut r = remote.lock().unwrap();
            r.account_key = compute_account_key(cn_host, other_dsid);
            r.equivalent_account_keys = compute_equivalent_account_keys(cn_host, other_dsid);
            r.detected_site = Some("cn".into());
        }
        let err = mgr.sync(None).await.unwrap_err();
        assert!(err.message.contains("不同的 Apple 账号"));
        assert_eq!(mgr.state().status, "needs_login");
        assert_eq!(mgr.state().config.site.as_deref(), Some("global"));
        assert_eq!(
            mgr.snapshot_stored_data().account_key.as_deref(),
            Some(global_key.as_str())
        );
    }

    #[tokio::test]
    async fn parallel_delete_runs_up_to_six_accounts_concurrently_and_isolates_failures() {
        use std::sync::atomic::AtomicUsize;

        assert_eq!(DEFAULT_DELETE_CONCURRENCY, 6);
        assert_eq!(crate::runtime::slots::DEFAULT_CHROME_SLOTS, 6);

        let now_val = 1_798_600_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("multi-parallel-6")).unwrap(),
        ));
        // 使用默认并发度 6
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let mut account_ids = Vec::new();
        let mut all_emails = Vec::new();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));

        for idx in 0..8 {
            let acc = h.multi.add_account(&format!("并行账号 {idx}")).unwrap();
            let email = format!("p{idx}@icloud.com");
            let mut remote = MockRemote::new(
                format!("key-p{idx}"),
                vec![IcloudEmailDto {
                    id: format!("pid-{idx}"),
                    email: email.clone(),
                    label: "G".into(),
                    cloud_note: String::new(),
                    local_note: String::new(),
                    usage: "unused".into(),
                    remote_state: "active".into(),
                    created_at: ms_to_iso(Some(now_val - 1_000)).unwrap(),
                }],
            );
            remote.delete_delay_ms = 80;
            let cur = Arc::clone(&in_flight);
            let peak = Arc::clone(&peak_in_flight);
            remote.on_delete_enter = Some(Arc::new(move |_| {
                let n = cur.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
            }));
            let cur_exit = Arc::clone(&in_flight);
            remote.on_delete_exit = Some(Arc::new(move |_| {
                cur_exit.fetch_sub(1, Ordering::SeqCst);
            }));
            h.remotes
                .lock()
                .unwrap()
                .insert(acc.account_id.clone(), Arc::new(Mutex::new(remote)));
            h.multi.sync(&acc.account_id, None).await.unwrap();
            account_ids.push(acc.account_id);
            all_emails.push(email);
        }

        let patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cb: DeleteProgressFn = {
            let p = Arc::clone(&patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };

        let res = h
            .multi
            .delete(&all_emails, Some(false), None, Some(cb))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["count"], 8);
        assert_eq!(res["skipped"], 0);
        assert_eq!(res["remainingEmails"], json!([]));

        let observed_peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(
            (2..=6).contains(&observed_peak),
            "8 个账号默认应并行执行且并发峰值不超过 6，实际峰值={observed_peak}"
        );

        // 运行中进度补丁不得携带全量 remainingEmails，终态 complete 必须携带
        {
            let recorded = patches.lock().unwrap();
            let running_patches: Vec<_> = recorded
                .iter()
                .filter(|p| p.stage == "deleting" || p.stage == "syncing")
                .collect();
            assert!(!running_patches.is_empty());
            assert!(
                running_patches
                    .iter()
                    .all(|p| p.result.get("remainingEmails").is_none()),
                "运行中进度事件不应序列化全量 remainingEmails"
            );
            assert!(
                running_patches.iter().any(|p| p
                    .result
                    .get("activeAccounts")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.len() >= 2)),
                "并行期间进度应包含多个 activeAccounts"
            );
        }

        // 每个账号单条确认删除后无需每删 1 个就额外多调一次 browser.sync（仅初始化 sync 1 次）
        for aid in &account_ids {
            let syncs = h
                .remotes
                .lock()
                .unwrap()
                .get(aid)
                .unwrap()
                .lock()
                .unwrap()
                .syncs;
            // 1 次测试前建缓存 + 1 次批量删除首检 sync = 2（而非 3）
            assert_eq!(syncs, 2, "确认删除成功后不应每条都额外整页 sync 重刷");
        }

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn delete_auto_reconciles_pending_intents_retries_and_continues_after_item_failure() {
        let now_val = 1_798_700_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("auto-continue-del")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc_a = h.multi.add_account("容错账号 A").unwrap();
        let acc_b = h.multi.add_account("故障隔离账号 B").unwrap();

        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 2_000)).unwrap(),
        };

        {
            let mut remote_a = MockRemote::new(
                "key-tol-a",
                vec![
                    mk_email("a-1", "a1@icloud.com"),
                    mk_email("a-2", "a2@icloud.com"),
                    mk_email("a-3", "a3@icloud.com"),
                    mk_email("a-4", "a4@icloud.com"),
                ],
            );
            // a1: 首次报错但远端实际已删除 -> 自动 sync 核对直接计为成功
            remote_a.delete_scripts.insert(
                "a1@icloud.com".into(),
                std::collections::VecDeque::from([Err((
                    IcloudError::new("timeout", "弹窗超时但远端已删"),
                    true,
                ))]),
            );
            // a2: 首次超时且仍在云端 -> 自动 sync 清 pending_delete -> 自动重试 1 次成功
            remote_a.delete_scripts.insert(
                "a2@icloud.com".into(),
                std::collections::VecDeque::from([
                    Err((IcloudError::new("timeout", "临时点击超时"), false)),
                    Ok(()),
                ]),
            );
            // a3: 首次和重试均失败且仍在云端 -> 清 pending_delete 绝不卡 uncertain，自动跳过继续删 a4
            remote_a.delete_scripts.insert(
                "a3@icloud.com".into(),
                std::collections::VecDeque::from([
                    Err((IcloudError::new("service", "服务端临时拒绝 1"), false)),
                    Err((IcloudError::new("service", "服务端临时拒绝 2"), false)),
                ]),
            );
            // 额外模拟一次无头浏览器断连（sync 首次断连 -> 自动重建浏览器后 sync 成功）
            // 注意：先建缓存 sync 后再注入，避免建缓存阶段消费
            let mut remote_b = MockRemote::new("key-tol-b", vec![mk_email("b-1", "b1@icloud.com")]);
            remote_b.delete_delay_ms = 20;

            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(acc_a.account_id.clone(), Arc::new(Mutex::new(remote_a)));
            remotes.insert(acc_b.account_id.clone(), Arc::new(Mutex::new(remote_b)));
        }

        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        // 1. 预先给账号 A 注入上次崩溃遗留的 pending_delete + uncertain：无需手动同步即可直接发起删除！
        let worker_a = h.multi.get_worker(&acc_a.account_id).unwrap();
        {
            let mut st = worker_a.state.lock().unwrap();
            st.data.pending_delete = Some(PendingDeleteIntent {
                id: "a-1".into(),
                email: "a1@icloud.com".into(),
            });
            st.data.status = "uncertain".into();
        }
        // 给账号 B 设登录失效：验证账号 B 失败绝不阻断并行账号 A 完成 a1/a2/a4
        h.remotes
            .lock()
            .unwrap()
            .get(&acc_b.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .sync_error = Some(IcloudError::new("auth", "账号 B 登录已过期"));

        let patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cb: DeleteProgressFn = {
            let p = Arc::clone(&patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };

        let err = h
            .multi
            .delete(
                &[
                    "a1@icloud.com".into(),
                    "a2@icloud.com".into(),
                    "a3@icloud.com".into(),
                    "a4@icloud.com".into(),
                    "b1@icloud.com".into(),
                ],
                Some(false),
                None,
                Some(cb),
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("登录已过期"));

        // 账号 A：a1(核对已删)、a2(自动重试成功)、a4(跳过a3后自动继续成功) 全部删完；a3 仍在云端；且绝不残留 pending_delete / uncertain！
        let state_a = h.multi.account_state(&acc_a.account_id).unwrap();
        assert_eq!(state_a.status, "idle", "单条失败核对后绝不得卡在 uncertain");
        assert!(worker_a.snapshot_stored_data().pending_delete.is_none());
        assert_eq!(
            state_a
                .emails
                .iter()
                .map(|e| e.email.as_str())
                .collect::<Vec<_>>(),
            vec!["a3@icloud.com"]
        );

        let last = patches.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.result["count"], 3);
        assert_eq!(last.result["processed"], 3);
        assert_eq!(last.result["failed"], 2);
        assert_eq!(
            last.result["remainingEmails"],
            json!(["a3@icloud.com", "b1@icloud.com"])
        );

        // 2. 修复后直接继续删除剩余项（无需任何手动同步），并验证无头浏览器断连自动重建
        {
            let remotes = h.remotes.lock().unwrap();
            let mut ra = remotes.get(&acc_a.account_id).unwrap().lock().unwrap();
            ra.delete_scripts.insert(
                "a3@icloud.com".into(),
                std::collections::VecDeque::from([
                    Err((IcloudError::new("uncertain", "浏览器断连"), false)),
                    Ok(()),
                ]),
            );
            // 首次 sync (启动) 成功，出错后的第 1 次 sync 报断连触发自动重建浏览器，重建后的 sync 成功
            ra.sync_errors_queue.clear();
            // 用 on_delete_enter 注入出错后那次 sync 故障
            let ra_arc = Arc::clone(remotes.get(&acc_a.account_id).unwrap());
            let injected = Arc::new(AtomicBool::new(false));
            ra.on_delete_enter = Some(Arc::new(move |_| {
                if !injected.swap(true, Ordering::SeqCst) {
                    ra_arc
                        .lock()
                        .unwrap()
                        .sync_errors_queue
                        .push_back(IcloudError::new("uncertain", "旧浏览器已断开"));
                }
            }));
            remotes
                .get(&acc_b.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .sync_error = None;
        }

        let retry_res = h
            .multi
            .delete(
                &["a3@icloud.com".into(), "b1@icloud.com".into()],
                Some(false),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(retry_res["ok"], true);
        assert_eq!(retry_res["count"], 2);
        assert_eq!(retry_res["remainingEmails"], json!([]));
        assert!(h
            .multi
            .account_state(&acc_a.account_id)
            .unwrap()
            .emails
            .is_empty());
        assert!(h
            .multi
            .account_state(&acc_b.account_id)
            .unwrap()
            .emails
            .is_empty());

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn batch_delete_supports_5000_emails_without_bloat() {
        let now_val = 1_798_800_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("batch-5000")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc = h.multi.add_account("五千测试号").unwrap();
        h.multi.sync(&acc.account_id, None).await.unwrap();

        let emails: Vec<String> = (0..5_000).map(|i| format!("bulk{i}@icloud.com")).collect();
        let plan = h.multi.plan_delete(&emails).unwrap();
        assert_eq!(plan.total, 5_000);
        assert_eq!(plan.unmatched.len(), 5_000);

        let too_many: Vec<String> = (0..5_001).map(|i| format!("bulk{i}@icloud.com")).collect();
        assert!(h.multi.plan_delete(&too_many).is_err());

        let res = h
            .multi
            .delete(&emails, Some(false), None, None)
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["skipped"], 5_000);
        assert_eq!(res["processed"], 5_000);
        assert_eq!(res["remainingEmails"], json!([]));

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn review_fixes_cancel_during_item_failure_checkpoint_error_and_item_error_summary() {
        let now_val = 1_798_900_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("review-fixes")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc = h.multi.add_account("自审回归号").unwrap();
        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 1_000)).unwrap(),
        };

        // 1. 删除第 1 条遇到临时错误且期间用户点击取消：核对后应优雅取消，不误记为永久失败
        {
            let mut remote = MockRemote::new(
                "key-rf-1",
                vec![
                    mk_email("rf-1", "rf1@icloud.com"),
                    mk_email("rf-2", "rf2@icloud.com"),
                ],
            );
            remote.delete_scripts.insert(
                "rf1@icloud.com".into(),
                VecDeque::from([Err((IcloudError::new("timeout", "临时超时"), false))]),
            );
            let multi_for_cancel = Arc::clone(&h.multi);
            remote.on_delete_enter = Some(Arc::new(move |_| {
                let _ = multi_for_cancel.cancel_delete();
            }));
            h.remotes
                .lock()
                .unwrap()
                .insert(acc.account_id.clone(), Arc::new(Mutex::new(remote)));
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();

        let cancel_res = h
            .multi
            .delete(
                &["rf1@icloud.com".into(), "rf2@icloud.com".into()],
                Some(false),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(cancel_res["cancelled"], true);
        assert_eq!(
            cancel_res["failed"], 0,
            "取消期间的临时失败不应误记为永久失败"
        );
        assert_eq!(
            cancel_res["remainingEmails"],
            json!(["rf1@icloud.com", "rf2@icloud.com"])
        );

        // 2. 单条永久失败（无账号级致命错误）：最终错误消息必须透出具体失败原因与账号信息
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.on_delete_enter = None;
            r.delete_scripts.insert(
                "rf1@icloud.com".into(),
                VecDeque::from([
                    Err((
                        IcloudError::new("service", "Apple 临时拒绝-具体原因"),
                        false,
                    )),
                    Err((
                        IcloudError::new("service", "Apple 临时拒绝-具体原因"),
                        false,
                    )),
                ]),
            );
        }
        let item_patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let item_cb: DeleteProgressFn = {
            let p = Arc::clone(&item_patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };
        let item_err = h
            .multi
            .delete(
                &["rf1@icloud.com".into(), "rf2@icloud.com".into()],
                Some(false),
                None,
                Some(item_cb),
            )
            .await
            .unwrap_err();
        assert!(
            item_err.message.contains("Apple 临时拒绝-具体原因"),
            "单条失败汇总应透出具体失败原因，实际：{}",
            item_err.message
        );
        let last_item_patch = item_patches.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last_item_patch.result["count"], 1);
        assert_eq!(last_item_patch.result["currentAccountId"], acc.account_id);
        assert_eq!(
            last_item_patch.result["remainingEmails"],
            json!(["rf1@icloud.com"])
        );

        // 3. 周期核对（第 50 条后）遇到 auth 失败绝不得吞错，应及时停止并保留剩余第 51 条
        let mut batch_51_rows = Vec::with_capacity(51);
        let mut batch_51_emails = Vec::with_capacity(51);
        for idx in 0..51 {
            let em = format!("cp{idx:02}@icloud.com");
            batch_51_rows.push(mk_email(&format!("cp-{idx}"), &em));
            batch_51_emails.push(em);
        }
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.emails = batch_51_rows;
            r.delete_scripts.clear();
            r.sync_errors_queue.clear();
            r.sync_error = None;
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();
        {
            // 启动首检 sync 成功，第 50 条删除后的周期 checkpoint sync 注入 auth 失败
            let remotes = h.remotes.lock().unwrap();
            let r_arc = Arc::clone(remotes.get(&acc.account_id).unwrap());
            let r_cb = Arc::clone(&r_arc);
            r_arc.lock().unwrap().on_delete_enter = Some(Arc::new(move |email| {
                if email == "cp49@icloud.com" {
                    r_cb.lock()
                        .unwrap()
                        .sync_errors_queue
                        .push_back(IcloudError::new("auth", "周期核对发现登录失效"));
                }
            }));
        }
        let cp_patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cp_cb: DeleteProgressFn = {
            let p = Arc::clone(&cp_patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };
        let cp_err = h
            .multi
            .delete(&batch_51_emails, Some(false), None, Some(cp_cb))
            .await
            .unwrap_err();
        assert!(
            cp_err.message.contains("周期核对发现登录失效"),
            "周期核对 auth 错误不得被吞掉，实际：{}",
            cp_err.message
        );
        let cp_last = cp_patches.lock().unwrap().last().cloned().unwrap();
        assert_eq!(cp_last.result["count"], 50);
        assert_eq!(
            cp_last.result["remainingEmails"],
            json!(["cp50@icloud.com"])
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn delete_auto_waits_cooldown_closes_browser_and_resumes_remaining() {
        let now_val = 1_799_000_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("cooldown-resume")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc = h.multi.add_account("自动续删号").unwrap();
        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 1_000)).unwrap(),
        };
        {
            let mut remote = MockRemote::new(
                "key-cd-1",
                vec![
                    mk_email("cd-1", "cd1@icloud.com"),
                    mk_email("cd-2", "cd2@icloud.com"),
                    mk_email("cd-3", "cd3@icloud.com"),
                ],
            );
            remote.delete_scripts.insert(
                "cd2@icloud.com".into(),
                VecDeque::from([
                    Err((
                        IcloudError::with_retry_at(
                            "limit",
                            "iCloud 删除邮箱触发频率限额（-41015），已进入冷却等待",
                            Some(now_val + 40),
                        )
                        .delete_rejected(),
                        false,
                    )),
                    Ok(()),
                ]),
            );
            h.remotes
                .lock()
                .unwrap()
                .insert(acc.account_id.clone(), Arc::new(Mutex::new(remote)));
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();

        let patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cb: DeleteProgressFn = {
            let p = Arc::clone(&patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };

        let res = h
            .multi
            .delete(
                &[
                    "cd1@icloud.com".into(),
                    "cd2@icloud.com".into(),
                    "cd3@icloud.com".into(),
                ],
                Some(false),
                None,
                Some(cb),
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["count"], 3);
        assert_eq!(res["remainingEmails"], json!([]));

        {
            let recorded = patches.lock().unwrap();
            let cd_patch = recorded
                .iter()
                .find(|p| p.stage == "cooldown")
                .expect("冷却等待期间应推送 stage=cooldown 进度事件");
            assert!(cd_patch.result["retryAt"].is_string());
            assert_eq!(cd_patch.result["activeAccounts"][0]["stage"], "cooldown");
        }

        // 1 次测试前同步 + 1 次批量删除首启 + 1 次冷却后重启 = 3 次 launch / close
        let (launches, closes) = {
            let remotes = h.remotes.lock().unwrap();
            let r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            (r.launches, r.closes)
        };
        assert_eq!(launches, 3, "冷却后应重新启动托管浏览器继续删除");
        assert_eq!(closes, 3, "进入冷却时应先关闭托管无头浏览器释放槽位与内存");

        let final_state = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(final_state.status, "idle");
        assert!(final_state.emails.is_empty());
        assert!(final_state.history.iter().any(|h| h.outcome == "cooldown"));
        assert!(final_state.history.iter().any(|h| h.outcome == "resumed"));
        let worker = h.multi.get_worker(&acc.account_id).unwrap();
        assert!(worker.snapshot_stored_data().pending_delete.is_none());

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn delete_cooldown_releases_permit_so_queued_account_runs_immediately() {
        let now_val = 1_799_100_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("cooldown-permit-handoff")).unwrap(),
        ));
        // 仅 1 个并发槽位，确保账号 B 只有在账号 A 冷却释放许可后才能抢先执行
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), Some(1));

        let acc_a = h.multi.add_account("冷却让位账号 A").unwrap();
        let acc_b = h.multi.add_account("排队顶上账号 B").unwrap();
        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 1_000)).unwrap(),
        };

        let events_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let mut ra = MockRemote::new(
                "key-ho-a",
                vec![
                    mk_email("ha-1", "ha1@icloud.com"),
                    mk_email("ha-2", "ha2@icloud.com"),
                ],
            );
            ra.delete_scripts.insert(
                "ha2@icloud.com".into(),
                VecDeque::from([
                    Err((
                        IcloudError::with_retry_at(
                            "limit",
                            "iCloud 删除邮箱触发频率限额（-41015），已进入冷却等待",
                            Some(now_val + 250),
                        )
                        .delete_rejected(),
                        false,
                    )),
                    Ok(()),
                ]),
            );
            let order_a = Arc::clone(&events_order);
            ra.on_delete_enter = Some(Arc::new(move |em| {
                order_a.lock().unwrap().push(format!("A:{em}"));
            }));

            let mut rb = MockRemote::new("key-ho-b", vec![mk_email("hb-1", "hb1@icloud.com")]);
            let order_b = Arc::clone(&events_order);
            rb.on_delete_enter = Some(Arc::new(move |em| {
                order_b.lock().unwrap().push(format!("B:{em}"));
            }));

            let mut remotes = h.remotes.lock().unwrap();
            remotes.insert(acc_a.account_id.clone(), Arc::new(Mutex::new(ra)));
            remotes.insert(acc_b.account_id.clone(), Arc::new(Mutex::new(rb)));
        }
        h.multi.sync(&acc_a.account_id, None).await.unwrap();
        h.multi.sync(&acc_b.account_id, None).await.unwrap();

        let res = h
            .multi
            .delete(
                &[
                    "ha1@icloud.com".into(),
                    "ha2@icloud.com".into(),
                    "hb1@icloud.com".into(),
                ],
                Some(false),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["count"], 3);
        assert_eq!(res["remainingEmails"], json!([]));

        let order = events_order.lock().unwrap().clone();
        assert_eq!(
            order,
            vec![
                "A:ha1@icloud.com",
                "A:ha2@icloud.com",
                "B:hb1@icloud.com",
                "A:ha2@icloud.com",
            ],
            "账号 A 进入冷却释放许可后，排队账号 B 应立即执行，随后 A 唤醒继续完成剩余邮箱"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn delete_cancel_during_cooldown_wakes_immediately_and_circuit_breaks_zero_progress() {
        let now_val = 1_799_200_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("cooldown-cancel-cb")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc = h.multi.add_account("冷却取消与熔断号").unwrap();
        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 1_000)).unwrap(),
        };

        // 1. 触发 1 小时冷却时立即取消：必须在毫秒级唤醒并保留准确 remainingEmails，不卡 uncertain
        {
            let mut remote = MockRemote::new(
                "key-cc-1",
                vec![
                    mk_email("cc-1", "cc1@icloud.com"),
                    mk_email("cc-2", "cc2@icloud.com"),
                ],
            );
            remote.delete_scripts.insert(
                "cc2@icloud.com".into(),
                VecDeque::from([Err((
                    IcloudError::with_retry_at(
                        "limit",
                        "iCloud 删除邮箱触发频率限额（-41015），已进入冷却等待",
                        Some(now_val + HOUR_MS),
                    )
                    .delete_rejected(),
                    false,
                ))]),
            );
            h.remotes
                .lock()
                .unwrap()
                .insert(acc.account_id.clone(), Arc::new(Mutex::new(remote)));
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();

        let multi_for_cancel = Arc::clone(&h.multi);
        let cancel_sent = Arc::new(AtomicBool::new(false));
        let cancel_cb: DeleteProgressFn = Arc::new(move |patch| {
            if patch.stage == "cooldown" && !cancel_sent.swap(true, Ordering::SeqCst) {
                let _ = multi_for_cancel.cancel_delete();
            }
        });
        let started = Instant::now();
        let cancel_res = h
            .multi
            .delete(
                &["cc1@icloud.com".into(), "cc2@icloud.com".into()],
                Some(false),
                None,
                Some(cancel_cb),
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "冷却等待期间点击停止必须立即唤醒，实际耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(cancel_res["cancelled"], true);
        assert_eq!(cancel_res["count"], 1);
        assert_eq!(cancel_res["remainingEmails"], json!(["cc2@icloud.com"]));
        let worker = h.multi.get_worker(&acc.account_id).unwrap();
        assert!(
            worker.snapshot_stored_data().pending_delete.is_none(),
            "服务端明确拒绝的限流错误应清除 pending_delete，避免落入 uncertain"
        );
        assert_eq!(
            h.multi.account_state(&acc.account_id).unwrap().status,
            "cooldown"
        );

        // 2. 零进展连续触发限流（如 24h 日上限）：最多自动等 DELETE_MAX_ZERO_PROGRESS_COOLDOWNS 次后熔断退出，且不落 uncertain
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.emails = vec![
                mk_email("zp-1", "zp1@icloud.com"),
                mk_email("zp-2", "zp2@icloud.com"),
            ];
            r.delete_scripts.clear();
            r.delete_scripts.insert(
                "zp1@icloud.com".into(),
                VecDeque::from([
                    Err((
                        IcloudError::with_retry_at(
                            "limit",
                            "iCloud 删除邮箱触发频率限额（-41015），已进入冷却等待",
                            Some(now_val + 30),
                        )
                        .delete_rejected(),
                        false,
                    )),
                    Err((
                        IcloudError::with_retry_at(
                            "limit",
                            "iCloud 删除邮箱触发频率限额（-41015），已进入冷却等待",
                            Some(now_val + HOUR_MS),
                        )
                        .delete_rejected(),
                        false,
                    )),
                ]),
            );
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();

        let cb_patches: Arc<Mutex<Vec<IcloudDeleteProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let cb_fn: DeleteProgressFn = {
            let p = Arc::clone(&cb_patches);
            Arc::new(move |patch| p.lock().unwrap().push(patch))
        };
        let cb_err = h
            .multi
            .delete(
                &["zp1@icloud.com".into(), "zp2@icloud.com".into()],
                Some(false),
                None,
                Some(cb_fn),
            )
            .await
            .unwrap_err();
        assert!(
            cb_err.message.contains("删除邮箱触发频率限额"),
            "零进展熔断应透出真实的删除限流报错，实际：{}",
            cb_err.message
        );
        let state_after_cb = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(state_after_cb.status, "cooldown");
        assert!(worker.snapshot_stored_data().pending_delete.is_none());
        let last_cb_patch = cb_patches.lock().unwrap().last().cloned().unwrap();
        assert_eq!(
            last_cb_patch.result["remainingEmails"],
            json!(["zp1@icloud.com", "zp2@icloud.com"])
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn delete_never_resurrects_deleted_emails_as_unknown_missing_on_stale_list() {
        let now_val = 1_799_300_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("no-ghost-missing")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc = h.multi.add_account("防复活测试号").unwrap();
        let mk_email = |id: &str, email: &str, usage: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: usage.into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - 5_000)).unwrap(),
        };

        let e1 = mk_email("gh-1", "gh1@icloud.com", "unused");
        let e2 = mk_email("gh-2", "gh2@icloud.com", "used");
        let e3 = mk_email("gh-3", "gh3@icloud.com", "unused");
        let e_keep = mk_email("gh-keep", "keep@icloud.com", "unused");

        {
            let remote = MockRemote::new(
                "key-ghost-1",
                vec![e1.clone(), e2.clone(), e3.clone(), e_keep.clone()],
            );
            h.remotes
                .lock()
                .unwrap()
                .insert(acc.account_id.clone(), Arc::new(Mutex::new(remote)));
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();
        let worker = h.multi.get_worker(&acc.account_id).unwrap();
        // 先标好原始使用状态（unused / used），验证不会被滞后 /hme/list 破坏
        worker
            .update_local_ids(
                &["gh-1".into(), "gh-3".into(), "gh-keep".into()],
                Some("unused"),
                None,
            )
            .unwrap();
        worker
            .update_local_ids(&["gh-2".into()], Some("used"), None)
            .unwrap();

        // 1. 删除第 2 条邮箱期间，模拟 iCloud 前端滞后回传的被动 /hme/list（仍包含刚删掉的 gh-1，紧接着又不包含 gh-1）
        let worker_for_cb = Arc::clone(&worker);
        let stale_snap_1 = IcloudListSnapshot {
            account_key: "key-ghost-1".into(),
            equivalent_account_keys: Vec::new(),
            emails: vec![
                IcloudEmailDto {
                    remote_state: "inactive".into(),
                    ..e1.clone()
                },
                e2.clone(),
                e3.clone(),
                e_keep.clone(),
            ],
            sequence: 100,
            detected_site: Some("cn".into()),
        };
        let stale_snap_2 = IcloudListSnapshot {
            account_key: "key-ghost-1".into(),
            equivalent_account_keys: Vec::new(),
            emails: vec![e2.clone(), e3.clone(), e_keep.clone()],
            sequence: 101,
            detected_site: Some("cn".into()),
        };
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.on_delete_enter = Some(Arc::new(move |email| {
                if email == "gh2@icloud.com" {
                    // 模拟 deactivate 触发的滞后 /hme/list 和 delete 触发的新 /hme/list 连续到达
                    worker_for_cb.accept_list(&stale_snap_1).unwrap();
                    worker_for_cb.accept_list(&stale_snap_2).unwrap();
                }
            }));
        }

        let res = h
            .multi
            .delete(
                &["gh1@icloud.com".into(), "gh2@icloud.com".into()],
                Some(false),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["count"], 2);

        let after_del = h.multi.account_state(&acc.account_id).unwrap();
        let after_emails: Vec<(&str, &str, &str)> = after_del
            .emails
            .iter()
            .map(|e| (e.email.as_str(), e.usage.as_str(), e.remote_state.as_str()))
            .collect();
        assert!(
            !after_del
                .emails
                .iter()
                .any(|e| e.remote_state == "missing" || e.usage == "unknown"),
            "批量删除期间被动滞后 /hme/list 不得产生任何待确认/云端未找到幽灵邮箱，实际：{after_emails:?}"
        );
        assert_eq!(after_del.emails.len(), 2);

        // 2. 删除刚结束后立刻手动 sync，模拟 Apple 读副本最终一致性滞后：远端仍短暂返回已删的 gh-1 / gh-2
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.on_delete_enter = None;
            r.emails = vec![e1.clone(), e2.clone(), e3.clone(), e_keep.clone()];
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();
        let after_stale_sync = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(
            after_stale_sync.emails.len(),
            2,
            "recent_deleted 墓碑应拦截滞后副本中短暂重现的已删邮箱"
        );
        assert!(!after_stale_sync
            .emails
            .iter()
            .any(|e| e.email == "gh1@icloud.com" || e.email == "gh2@icloud.com"));

        // 3. 下一次 sync 远端读副本终于收敛（不再含 gh-1 / gh-2）：本地仍干净无 missing/unknown 残留
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.emails = vec![e3.clone(), e_keep.clone()];
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();
        let after_clean_sync = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(after_clean_sync.emails.len(), 2);
        assert!(
            !after_clean_sync
                .emails
                .iter()
                .any(|e| e.remote_state == "missing" || e.usage == "unknown"),
            "远端收敛后不得残留待确认/云端未找到邮箱"
        );

        // 4. 冷却后恢复同步发现邮箱已在云端消失（且此前 delete_rejected 已清 pending_delete）：也应移除本地记录而非标 missing
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.delete_scripts.insert(
                "gh3@icloud.com".into(),
                VecDeque::from([Err((
                    IcloudError::with_retry_at(
                        "limit",
                        "iCloud 删除邮箱触发频率限额（-41015），已进入冷却等待",
                        Some(now_val + 30),
                    )
                    .delete_rejected(),
                    true, // 模拟服务端实际已删
                ))]),
            );
        }
        let cd_res = h
            .multi
            .delete(&["gh3@icloud.com".into()], Some(false), None, None)
            .await
            .unwrap();
        assert_eq!(cd_res["ok"], true);
        assert_eq!(cd_res["count"], 1);
        let final_state = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(
            final_state
                .emails
                .iter()
                .map(|e| e.email.as_str())
                .collect::<Vec<_>>(),
            vec!["keep@icloud.com"],
            "冷却核对发现已删时必须同步清理本地记录，绝不留下 missing 幽灵项"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn global_config_inheritance_overrides_and_apply_to_all_accounts() {
        let now_val = 1_799_400_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("global-config-test")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        // 1. 保存全局配置：batch / 4 个 / 45 分钟 / 上限 750
        let overview = h
            .multi
            .save_global_config(
                &json!({
                    "mode": "batch",
                    "batchSize": 4,
                    "intervalMinutes": 45,
                    "maxEmailCount": 750
                }),
                false,
            )
            .unwrap();
        assert_eq!(overview.global_config.mode, "batch");
        assert_eq!(overview.global_config.batch_size, 4);
        assert_eq!(overview.global_config.interval_minutes, 45);
        assert_eq!(overview.global_config.max_email_count, Some(750));

        // 2. 新增两个账号，默认均完全沿用全局
        let acc_a = h.multi.add_account("账号 A").unwrap();
        let acc_b = h
            .multi
            .add_account_with_site("账号 B", Some("global"))
            .unwrap();
        assert_eq!(acc_a.config.mode.as_deref(), Some("batch"));
        assert_eq!(acc_a.config.batch_size, Some(4));
        assert_eq!(acc_a.config.interval_minutes, 45);
        assert_eq!(acc_a.config.max_email_count, Some(750));
        assert_eq!(acc_a.config.overrides, Some(Default::default()));

        // 3. 账号 A 单独覆盖间隔为 90 分钟、上限为不限制（0）
        h.multi
            .save_config(
                &acc_a.account_id,
                &json!({
                    "enabled": true,
                    "intervalMinutes": 90,
                    "maxEmailCount": 0,
                    "label": "LabelA",
                    "note": "NoteA",
                    "networkMode": "direct"
                }),
            )
            .unwrap();
        let state_a = h.multi.account_state(&acc_a.account_id).unwrap();
        assert_eq!(state_a.config.mode.as_deref(), Some("batch"));
        assert_eq!(state_a.config.batch_size, Some(4));
        assert_eq!(state_a.config.interval_minutes, 90);
        assert_eq!(state_a.config.max_email_count, None);
        let ov_a = state_a.config.overrides.unwrap();
        assert_eq!(ov_a.mode, None);
        assert_eq!(ov_a.batch_size, None);
        assert_eq!(ov_a.interval_minutes, Some(90));
        assert_eq!(ov_a.max_email_count, Some(0));

        // 4. 修改全局配置（不应用到全部账号）：B 跟随变化，A 未覆盖字段跟随、已覆盖字段保持不变
        h.multi
            .save_global_config(
                &json!({
                    "mode": "batch",
                    "batchSize": 5,
                    "intervalMinutes": 60,
                    "maxEmailCount": 500
                }),
                false,
            )
            .unwrap();
        let state_a2 = h.multi.account_state(&acc_a.account_id).unwrap();
        let state_b2 = h.multi.account_state(&acc_b.account_id).unwrap();
        assert_eq!(state_a2.config.batch_size, Some(5));
        assert_eq!(state_a2.config.interval_minutes, 90);
        assert_eq!(state_a2.config.max_email_count, None);
        assert_eq!(state_b2.config.batch_size, Some(5));
        assert_eq!(state_b2.config.interval_minutes, 60);
        assert_eq!(state_b2.config.max_email_count, Some(500));

        // 5. 一键应用到全部账号：清空 A 的策略覆盖，同时保留 A 的 label/note 和 B 的 site
        let after_apply = h
            .multi
            .save_global_config(
                &json!({
                    "mode": "single",
                    "batchSize": 3,
                    "intervalMinutes": 30,
                    "maxEmailCount": 700
                }),
                true,
            )
            .unwrap();
        let final_a = after_apply
            .accounts
            .iter()
            .find(|a| a.account_id == acc_a.account_id)
            .unwrap();
        let final_b = after_apply
            .accounts
            .iter()
            .find(|a| a.account_id == acc_b.account_id)
            .unwrap();
        assert_eq!(final_a.config.mode.as_deref(), Some("single"));
        assert_eq!(final_a.config.interval_minutes, 30);
        assert_eq!(final_a.config.max_email_count, Some(700));
        assert_eq!(final_a.config.overrides, Some(Default::default()));
        assert_eq!(final_a.config.label, "LabelA");
        assert_eq!(final_a.config.note, "NoteA");
        assert_eq!(final_b.config.site.as_deref(), Some("global"));

        // 6. 重建管理器验证全局配置从 SQLite 持久恢复
        h.multi.shutdown().await;
        let h2 = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);
        let reloaded = h2.multi.overview();
        assert_eq!(reloaded.global_config.mode, "single");
        assert_eq!(reloaded.global_config.batch_size, 3);
        assert_eq!(reloaded.global_config.interval_minutes, 30);
        assert_eq!(reloaded.global_config.max_email_count, Some(700));
        h2.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
        let _ = std::fs::remove_dir_all(&h2.dir);
    }

    #[tokio::test]
    async fn max_email_count_truncates_batch_blocks_manual_and_resumes_after_delete_or_raise() {
        let now_val = 1_799_500_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("max-email-cap-test")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        // 全局设置：每轮 5 个、间隔 60 分钟、单账号邮箱上限 10 个
        h.multi
            .save_global_config(
                &json!({
                    "mode": "batch",
                    "batchSize": 5,
                    "intervalMinutes": 60,
                    "maxEmailCount": 10
                }),
                false,
            )
            .unwrap();

        let acc = h.multi.add_account("上限测试号").unwrap();
        let mk_email = |id: &str, email: &str, remote_state: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: remote_state.into(),
            created_at: ms_to_iso(Some(now_val - 2 * HOUR_MS)).unwrap(),
        };

        // 远端共 7 个（6 个 active + 1 个 inactive）；额外先同步一个稍后在云端消失变为 missing 的邮箱，验证 missing 不计入上限
        let initial_remote = vec![
            mk_email("e1", "e1@icloud.com", "active"),
            mk_email("e2", "e2@icloud.com", "active"),
            mk_email("e3", "e3@icloud.com", "active"),
            mk_email("e4", "e4@icloud.com", "active"),
            mk_email("e5", "e5@icloud.com", "active"),
            mk_email("e6", "e6@icloud.com", "active"),
            mk_email("e7", "e7@icloud.com", "inactive"),
            mk_email("e-gone", "gone@icloud.com", "active"),
        ];
        {
            let remote = MockRemote::new("key-cap-1", initial_remote);
            h.remotes
                .lock()
                .unwrap()
                .insert(acc.account_id.clone(), Arc::new(Mutex::new(remote)));
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();
        // e-gone 从云端消失 -> 本地变为 missing（本地共 8 条，但云端现存仅 7 条）
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc.account_id).unwrap().lock().unwrap();
            r.emails.retain(|e| e.id != "e-gone");
        }
        h.multi.sync(&acc.account_id, None).await.unwrap();
        let synced = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(synced.emails.len(), 8);
        assert_eq!(count_cloud_emails(&synced.emails), 7);
        assert_eq!(synced.status, "idle");

        // 1. 本轮设置每轮 5 个，但距上限 10 仅差 3 个 -> 本轮精确申请 3 个后停手，并转入 cap_reached（enabled 仍保持 true）
        let run_res = h.multi.run_now(&acc.account_id, None).await.unwrap();
        assert_eq!(run_res["count"], 3);
        assert_eq!(run_res["capReached"], true);
        let at_cap = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(count_cloud_emails(&at_cap.emails), 10);
        assert_eq!(at_cap.status, "cap_reached");
        assert!(at_cap.config.enabled);
        assert!(at_cap.next_run_at.is_none());

        // 2. 达到上限后：tick 不再拉起浏览器，手动 create 与 run_now 均被拦截
        let launches_at_cap = h
            .remotes
            .lock()
            .unwrap()
            .get(&acc.account_id)
            .unwrap()
            .lock()
            .unwrap()
            .launches;
        h.multi.tick_account(&acc.account_id).await.unwrap();
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .launches,
            launches_at_cap,
            "已达上限时定时调度不得拉起浏览器"
        );
        let manual_err = h.multi.create(&acc.account_id, None).await.unwrap_err();
        assert_eq!(manual_err.code, codes::VALIDATION_FAILED);
        assert!(manual_err.message.contains("单账号邮箱上限"));
        let run_now_err = h.multi.run_now(&acc.account_id, None).await.unwrap_err();
        assert_eq!(run_now_err.code, codes::VALIDATION_FAILED);
        assert_eq!(
            h.remotes
                .lock()
                .unwrap()
                .get(&acc.account_id)
                .unwrap()
                .lock()
                .unwrap()
                .launches,
            launches_at_cap
        );

        // 3. 删除 1 个邮箱（云端 10 -> 9）：自动退出 cap_reached 回到 idle 并重新排期
        let del_res = h
            .multi
            .delete(&["e1@icloud.com".into()], Some(false), None, None)
            .await
            .unwrap();
        assert_eq!(del_res["count"], 1);
        let after_del = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(count_cloud_emails(&after_del.emails), 9);
        assert_eq!(after_del.status, "idle");
        assert!(
            after_del.next_run_at.is_some(),
            "删除邮箱回落后应自动恢复排期"
        );

        // 4. 切换为 until_limit 模式并执行一轮：即使未命中服务端限额，到达上限 10 也只申请 1 个即停
        h.multi
            .save_global_config(
                &json!({
                    "mode": "until_limit",
                    "batchSize": 5,
                    "intervalMinutes": 60,
                    "maxEmailCount": 10
                }),
                false,
            )
            .unwrap();
        let ul_res = h.multi.run_now(&acc.account_id, None).await.unwrap();
        assert_eq!(ul_res["count"], 1);
        assert_eq!(ul_res["capReached"], true);
        let at_cap2 = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(at_cap2.status, "cap_reached");
        assert!(at_cap2.next_run_at.is_none());

        // 5. 调高全局上限（10 -> 12）：立即自动退出 cap_reached 并恢复排期
        h.multi
            .save_global_config(
                &json!({
                    "mode": "until_limit",
                    "batchSize": 5,
                    "intervalMinutes": 60,
                    "maxEmailCount": 12
                }),
                false,
            )
            .unwrap();
        let after_raise = h.multi.account_state(&acc.account_id).unwrap();
        assert_eq!(after_raise.status, "idle");
        assert!(
            after_raise.next_run_at.is_some(),
            "调高全局上限后应自动恢复排期"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn cap_checks_preserve_needs_login_paused_and_pending_delete_states() {
        let now_val = 1_799_600_000_000i64;
        let now = Arc::new(AtomicI64::new(now_val));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("cap-precedence-test")).unwrap(),
        ));
        let h = make_multi_harness(Arc::clone(&repo), Arc::clone(&now), None);

        let acc_login = h.multi.add_account("待登录号").unwrap();
        let acc_paused = h.multi.add_account("已暂停号").unwrap();
        let acc_pending_del = h.multi.add_account("待核对删号").unwrap();

        let mk_email = |id: &str, email: &str| IcloudEmailDto {
            id: id.into(),
            email: email.into(),
            label: "G".into(),
            cloud_note: String::new(),
            local_note: String::new(),
            usage: "unused".into(),
            remote_state: "active".into(),
            created_at: ms_to_iso(Some(now_val - HOUR_MS)).unwrap(),
        };

        // 1. 准备 3 个账号均已有 2 个云端邮箱，但分别处于 needs_login / paused / pending_delete 状态
        for (acc_id, key) in [
            (&acc_login.account_id, "key-login"),
            (&acc_paused.account_id, "key-paused"),
            (&acc_pending_del.account_id, "key-del"),
        ] {
            let remote = MockRemote::new(
                key,
                vec![
                    mk_email("e1", &format!("{key}-1@icloud.com")),
                    mk_email("e2", &format!("{key}-2@icloud.com")),
                ],
            );
            h.remotes
                .lock()
                .unwrap()
                .insert(acc_id.clone(), Arc::new(Mutex::new(remote)));
            h.multi.sync(acc_id, None).await.unwrap();
        }

        // 将 acc_login 置为 needs_login，acc_paused 置为 paused，acc_pending_del 置为 pending_delete (uncertain)
        {
            let w_login = h.multi.get_worker(&acc_login.account_id).unwrap();
            let mut st = w_login.state.lock().unwrap();
            st.data.status = "needs_login".into();
            st.data.next_run_at = None;
        }
        {
            let w_paused = h.multi.get_worker(&acc_paused.account_id).unwrap();
            let mut st = w_paused.state.lock().unwrap();
            st.data.status = "paused".into();
            st.data.next_run_at = None;
        }
        {
            let w_del = h.multi.get_worker(&acc_pending_del.account_id).unwrap();
            let mut st = w_del.state.lock().unwrap();
            st.data.status = "uncertain".into();
            st.data.pending_delete = Some(PendingDeleteIntent {
                id: "e1".into(),
                email: "key-del-1@icloud.com".into(),
            });
            st.data.next_run_at = Some(now_val + 5 * 60_000);
        }

        // 2. 下调全局上限为 2 并应用到全部账号：三者状态均不得被覆盖为 cap_reached
        h.multi
            .save_global_config(
                &json!({
                    "mode": "batch",
                    "batchSize": 5,
                    "intervalMinutes": 60,
                    "maxEmailCount": 2
                }),
                true,
            )
            .unwrap();
        assert_eq!(
            h.multi.account_state(&acc_login.account_id).unwrap().status,
            "needs_login"
        );
        assert_eq!(
            h.multi
                .account_state(&acc_paused.account_id)
                .unwrap()
                .status,
            "paused"
        );
        let del_state = h.multi.account_state(&acc_pending_del.account_id).unwrap();
        assert_eq!(del_state.status, "uncertain");
        assert!(
            del_state.next_run_at.is_some(),
            "pending_delete 的自动核对排期不应被全局上限同步抹除"
        );

        // 3. 对 pending_delete 账号调用 create() 必须优先报删除待核对错误，且不覆写 uncertain
        let err_del = h
            .multi
            .create(&acc_pending_del.account_id, None)
            .await
            .unwrap_err();
        assert!(err_del.message.contains("删除结果待核对"));
        assert_eq!(
            h.multi
                .account_state(&acc_pending_del.account_id)
                .unwrap()
                .status,
            "uncertain"
        );

        // 4. 对 needs_login 账号（远端返回 auth 错误）调用 create()，不得因本地缓存 >= 上限而把 needs_login 覆盖成 cap_reached
        {
            let remotes = h.remotes.lock().unwrap();
            let mut r = remotes.get(&acc_login.account_id).unwrap().lock().unwrap();
            r.sync_error = Some(IcloudError::new("auth", "iCloud 登录已失效"));
        }
        let err_login = h
            .multi
            .create(&acc_login.account_id, None)
            .await
            .unwrap_err();
        assert!(err_login.message.contains("登录已失效"));
        assert_eq!(
            h.multi.account_state(&acc_login.account_id).unwrap().status,
            "needs_login"
        );

        h.multi.shutdown().await;
        let _ = std::fs::remove_dir_all(&h.dir);
    }
}
