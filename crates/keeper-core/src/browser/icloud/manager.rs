//! iCloud 隐私邮箱持久化状态机管理器（严格对齐 `src/icloud/manager.js`）。
//!
//! 硬验收线：
//! - 提交前先落盘 `pendingCreate` / `pendingDelete` durable intent 至 SQLite `icloud_state`；
//! - 丢回包/连接中断绝不重发创建或删除，仅走列表同步核对并收敛；
//! - `-41015` / `429` 自动进入冷却，手动 `runNow` 0 成功时完整保留原冷却与排期；
//! - Apple 账号 `SHA-256(cn/global:dsid)` 强校验防混用；
//! - 批量删除整批校验（去重、上限 1000）、支持取消与 `Operation` 实时进度上报。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, Notify};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::browser::icloud::browser::{
    CdpIcloudBrowser, IcloudBrowserDriver, IcloudBrowserHooks, IcloudEndpointConfig,
    IcloudListSnapshot, ICLOUD_RESOURCE_ID,
};
use crate::browser::icloud::model::{
    iso_to_ms, merge_icloud_emails_with_created, ms_to_iso, next_allowed_create, now_ms,
    validate_delete_emails, validate_icloud_config, IcloudError, IcloudStoredConfig,
    IcloudStoredData, PendingCreateIntent, PendingDeleteIntent, HOUR_MS,
};
use crate::browser::launcher::BrowserLauncher;
use crate::browser::runs::BrowserRunRegistry;
use crate::dto::{IcloudHistoryEntryDto, IcloudLocalUpdateInput, IcloudStateDto};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::storage::repository::KeeperRepository;

/// 自动申请单轮内允许连续出现“提交后经同步仍未在云端出现”的最大次数（超过后温和结束本轮，不中断调度）。
const MAX_CONSECUTIVE_UNCONFIRMED_CREATES: usize = 2;

#[derive(Debug, Clone)]
pub struct IcloudDeleteProgress {
    pub state: Option<String>,
    pub stage: String,
    pub progress: f64,
    pub message: String,
    pub result: Value,
    pub blocks_update: Option<bool>,
}

type BrowserFactoryFn =
    Arc<dyn Fn(IcloudBrowserHooks) -> Arc<dyn IcloudBrowserDriver> + Send + Sync>;
type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;
type DeleteProgressFn = Arc<dyn Fn(IcloudDeleteProgress) + Send + Sync>;

pub struct IcloudManagerOptions {
    pub repo: Arc<Mutex<KeeperRepository>>,
    pub browser_runs: Arc<BrowserRunRegistry>,
    pub launcher: Arc<BrowserLauncher>,
    pub events_tx: broadcast::Sender<CoreEvent>,
    pub data_dir: PathBuf,
    pub endpoints: IcloudEndpointConfig,
    pub clock: Option<ClockFn>,
    pub browser_factory: Option<BrowserFactoryFn>,
}

struct ActiveDeleteSession {
    cancel_requested: bool,
    total: usize,
    processed: usize,
    on_progress: Option<DeleteProgressFn>,
}

struct ManagerState {
    data: IcloudStoredData,
    active_delete: Option<ActiveDeleteSession>,
}

pub struct IcloudManager {
    repo: Arc<Mutex<KeeperRepository>>,
    browser_runs: Arc<BrowserRunRegistry>,
    events_tx: broadcast::Sender<CoreEvent>,
    clock: ClockFn,
    browser_factory: BrowserFactoryFn,
    state: Arc<Mutex<ManagerState>>,
    busy: Arc<AtomicBool>,
    sync_in_progress: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    cancel: CancellationToken,
    manual: tokio::sync::Mutex<Option<Arc<dyn IcloudBrowserDriver>>>,
    worker: tokio::sync::Mutex<Option<Arc<dyn IcloudBrowserDriver>>>,
    schedule_notify: Arc<Notify>,
    scheduler_abort: Mutex<Option<AbortHandle>>,
}

impl IcloudManager {
    pub fn new(options: IcloudManagerOptions) -> Arc<Self> {
        let clock: ClockFn = options.clock.unwrap_or_else(|| Arc::new(now_ms));
        let launcher_for_factory = Arc::clone(&options.launcher);
        let data_dir_for_factory = options.data_dir.clone();
        let endpoints_for_factory = options.endpoints.clone();
        let browser_factory: BrowserFactoryFn = options.browser_factory.unwrap_or_else(|| {
            Arc::new(move |hooks| {
                Arc::new(CdpIcloudBrowser::new(
                    Arc::clone(&launcher_for_factory),
                    data_dir_for_factory.clone(),
                    endpoints_for_factory.clone(),
                    hooks,
                ))
            })
        });

        let mut data = load_stored_data(&options.repo);
        let cfg = data.parsed_config();
        data.set_config(&cfg);
        let now = (clock)();
        let was_waiting_login = is_needs_login(&data);
        clear_expired_cooldown(&mut data, now);
        data.prune_recent_submitted(now);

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
        } else if matches!(data.status.as_str(), "running" | "deleting" | "paused") {
            data.status = if data.cooldown_until.unwrap_or(0) > now {
                "cooldown".into()
            } else {
                "idle".into()
            };
        }

        if !can_auto_schedule(&data, &cfg) && !can_auto_reconcile(&data, &cfg) {
            data.next_run_at = None;
        } else if can_auto_schedule(&data, &cfg) && data.next_run_at.unwrap_or(0) <= now {
            data.next_run_at = Some(
                (now + i64::from(cfg.interval_minutes) * 60_000)
                    .max(data.cooldown_until.unwrap_or(0)),
            );
        }

        let _ = save_stored_data(&options.repo, &data);

        Arc::new(Self {
            repo: options.repo,
            browser_runs: options.browser_runs,
            events_tx: options.events_tx,
            clock,
            browser_factory,
            state: Arc::new(Mutex::new(ManagerState {
                data,
                active_delete: None,
            })),
            busy: Arc::new(AtomicBool::new(false)),
            sync_in_progress: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            cancel: CancellationToken::new(),
            manual: tokio::sync::Mutex::new(None),
            worker: tokio::sync::Mutex::new(None),
            schedule_notify: Arc::new(Notify::new()),
            scheduler_abort: Mutex::new(None),
        })
    }

    /// 启动后台自动排期与待核对重试协程（在 Tokio runtime 中调用）。
    pub fn start_scheduler(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut slot = match self.scheduler_abort.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if slot.is_some() {
            return;
        }
        let mgr = Arc::clone(self);
        let task = handle.spawn(async move {
            loop {
                if mgr.stopping.load(Ordering::SeqCst) || mgr.cancel.is_cancelled() {
                    break;
                }
                let next_wait = {
                    let st = match mgr.state.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    let cfg = st.data.parsed_config();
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
                                if !mgr.stopping.load(Ordering::SeqCst) {
                                    mgr.tick().await;
                                }
                            }
                            _ = mgr.schedule_notify.notified() => {}
                            _ = mgr.cancel.cancelled() => break,
                        }
                    }
                    None => {
                        tokio::select! {
                            _ = mgr.schedule_notify.notified() => {}
                            _ = mgr.cancel.cancelled() => break,
                        }
                    }
                }
            }
        });
        *slot = Some(task.abort_handle());
    }

    /// 更新排空期暂停/恢复 iCloud 写入与后台自动排期（不改写配置中的 `enabled`）。
    pub fn set_draining(self: &Arc<Self>, draining: bool) {
        self.stopping.store(draining, Ordering::SeqCst);
        if draining {
            self.schedule_notify.notify_waiters();
            if let Ok(mut slot) = self.scheduler_abort.lock() {
                if let Some(handle) = slot.take() {
                    handle.abort();
                }
            }
        } else {
            self.start_scheduler();
        }
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn is_active(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
            || self.manual.try_lock().is_ok_and(|g| g.is_some())
            || self
                .browser_runs
                .list()
                .active
                .iter()
                .any(|r| r.account_id == ICLOUD_RESOURCE_ID)
    }

    pub fn state(&self) -> IcloudStateDto {
        let now = self.now();
        let browser_open = self.manual.try_lock().is_ok_and(|g| g.is_some())
            || self
                .browser_runs
                .list()
                .active
                .iter()
                .any(|r| r.account_id == ICLOUD_RESOURCE_ID);
        let guard = self.state.lock().unwrap();
        let d = &guard.data;
        let cfg = d.parsed_config();
        let cooldown_until = d.cooldown_until.filter(|&c| c > now);
        let next_run_at = if can_auto_schedule(d, &cfg) || can_auto_reconcile(d, &cfg) {
            ms_to_iso(d.next_run_at)
        } else {
            None
        };
        IcloudStateDto {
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
        let dto = self.state();
        if let Ok(payload) = serde_json::to_value(&dto) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("icloud.changed", payload));
        }
    }

    fn persist_and_emit(&self) {
        let data_clone = {
            let guard = self.state.lock().unwrap();
            guard.data.clone()
        };
        let _ = save_stored_data(&self.repo, &data_clone);
        self.emit_changed();
        self.schedule_notify.notify_one();
    }

    fn try_persist_and_emit(&self) -> Result<(), IcloudError> {
        let data_clone = {
            let guard = self.state.lock().unwrap();
            guard.data.clone()
        };
        save_stored_data(&self.repo, &data_clone)?;
        self.emit_changed();
        self.schedule_notify.notify_one();
        Ok(())
    }

    fn save_only(&self) {
        let data_clone = {
            let guard = self.state.lock().unwrap();
            guard.data.clone()
        };
        let _ = save_stored_data(&self.repo, &data_clone);
    }

    pub fn save_config(&self, raw_input: &Value) -> Result<IcloudStateDto, CoreError> {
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
        let now = self.now();
        let prev_data = {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            let prev_cfg = guard.data.parsed_config();
            let next_cfg = validate_icloud_config(raw_input, Some(&prev_cfg))?;
            if next_cfg.network_mode != prev_cfg.network_mode && self.is_active() {
                return Err(CoreError::validation(
                    "请先关闭 iCloud 浏览器，再修改网络模式",
                ));
            }
            let was_enabled = prev_cfg.enabled;
            clear_expired_cooldown(&mut guard.data, now);
            guard.data.set_config(&next_cfg);
            if next_cfg.enabled
                && !is_needs_login(&guard.data)
                && !has_pending_reconcile(&guard.data)
            {
                guard.data.status = if guard.data.cooldown_until.unwrap_or(0) > now {
                    "cooldown".into()
                } else {
                    "idle".into()
                };
                guard.data.failures = 0;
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
            prev_snapshot
        };
        if let Err(err) = self.try_persist_and_emit() {
            self.state.lock().unwrap().data = prev_data;
            return Err(err.into());
        }
        Ok(self.state())
    }

    pub fn stop(&self) -> Result<IcloudStateDto, CoreError> {
        let now = self.now();
        let is_busy = self.busy.load(Ordering::SeqCst);
        {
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
        }
        // 即使落盘失败，当前进程也保持停止并通知调度器取消排期，同时向调用方传播存储错误
        self.schedule_notify.notify_one();
        self.try_persist_and_emit().map_err(CoreError::from)?;
        Ok(self.state())
    }

    pub fn cancel_delete(&self) -> Result<IcloudStateDto, CoreError> {
        let mut progress_cb: Option<(DeleteProgressFn, IcloudDeleteProgress)> = None;
        let mut changed = false;
        {
            let mut guard = self.state.lock().unwrap();
            let ManagerState {
                data,
                active_delete,
            } = &mut *guard;
            if let Some(ref mut del) = active_delete {
                if !del.cancel_requested {
                    del.cancel_requested = true;
                    changed = true;
                    let msg = format!(
                        "正在停止批量删除（已处理 {} / {}），等待当前邮箱完成…",
                        del.processed, del.total
                    );
                    data.last_message = msg.clone();
                    if let Some(ref cb) = del.on_progress {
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

    pub fn update_local(
        &self,
        input: &IcloudLocalUpdateInput,
    ) -> Result<IcloudStateDto, CoreError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "核心正在排空准备更新或退出，暂时拒绝写入",
                false,
            ));
        }
        if input.ids.is_empty() || input.ids.len() > 10_000 {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
        let selected: HashSet<&str> = input.ids.iter().map(String::as_str).collect();
        if selected.len() != input.ids.len() {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }
        if let Some(ref usage) = input.usage {
            if !matches!(usage.as_str(), "unknown" | "unused" | "used") {
                return Err(CoreError::validation("无效的邮箱属性更新"));
            }
        }
        if let Some(ref note) = input.local_note {
            if note.chars().count() > 2000 {
                return Err(CoreError::validation("无效的邮箱属性更新"));
            }
        }
        if input.usage.is_none() && input.local_note.is_none() {
            return Err(CoreError::validation("无效的邮箱属性更新"));
        }

        let prev_data = {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            let matched = guard
                .data
                .emails
                .iter()
                .filter(|r| selected.contains(r.id.as_str()))
                .count();
            if matched != selected.len() {
                return Err(CoreError::validation("所选邮箱已变化，请刷新列表"));
            }
            for row in &mut guard.data.emails {
                if selected.contains(row.id.as_str()) {
                    if let Some(ref u) = input.usage {
                        row.usage = u.clone();
                    }
                    if let Some(ref n) = input.local_note {
                        row.local_note = n.clone();
                    }
                }
            }
            prev_snapshot
        };
        if let Err(err) = self.try_persist_and_emit() {
            self.state.lock().unwrap().data = prev_data;
            return Err(err.into());
        }
        Ok(self.state())
    }

    pub fn acknowledge(&self) -> Result<IcloudStateDto, CoreError> {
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
        let now = self.now();
        let prev_data = {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            if guard.data.pending_delete.is_some() {
                return Err(CoreError::validation("删除结果待核对，请同步列表确认"));
            }
            clear_expired_cooldown(&mut guard.data, now);
            guard.data.pending_create = None;
            guard.data.status = if guard.data.account_key.is_none() {
                "not_logged_in".into()
            } else if guard.data.cooldown_until.unwrap_or(0) > now {
                "cooldown".into()
            } else {
                "idle".into()
            };
            let cfg = guard.data.parsed_config();
            guard.data.next_run_at = if can_auto_schedule(&guard.data, &cfg) {
                Some(compute_next_schedule_at(&guard.data, &cfg, now))
            } else {
                None
            };
            let msg = if cfg.enabled {
                "已手动确认待核对结果，自动申请将在设定间隔后继续"
            } else {
                "已手动确认待核对结果，自动申请保持关闭"
            };
            record_history(&mut guard.data, now, "reconcile", "ok", msg);
            prev_snapshot
        };
        if let Err(err) = self.try_persist_and_emit() {
            self.state.lock().unwrap().data = prev_data;
            return Err(err.into());
        }
        Ok(self.state())
    }

    fn apply_list_to_data(
        d: &mut IcloudStoredData,
        list: &IcloudListSnapshot,
        now: i64,
        is_busy: bool,
    ) -> Result<(), IcloudError> {
        if let Some(ref bound_key) = d.account_key {
            if bound_key != &list.account_key {
                return Err(IcloudError::new(
                    "account",
                    "此 Profile 登录了不同的 Apple 账号，请登录原账号后再同步",
                ));
            }
        }
        let was_waiting_login = is_needs_login(d);
        let was_blocked = was_waiting_login || matches!(d.status.as_str(), "uncertain" | "paused");
        d.prune_recent_submitted(now);
        let pending_create_email = d.pending_create.as_ref().map(|p| p.email.clone());
        let created = pending_create_email
            .as_deref()
            .is_some_and(|pe| list.emails.iter().any(|r| r.email.eq_ignore_ascii_case(pe)));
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
        let mut merged = merge_icloud_emails_with_created(&d.emails, &list.emails, &created_set);
        d.account_key = Some(list.account_key.clone());
        d.last_sync_at = Some(now);

        if let Some(ref pd) = d.pending_delete.clone() {
            let still_remote = list
                .emails
                .iter()
                .any(|r| r.id == pd.id || r.email.eq_ignore_ascii_case(&pd.email));
            if !still_remote {
                merged.retain(|r| r.id != pd.id);
                d.pending_delete = None;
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
            let appeared = list
                .emails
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
        if !has_pending_reconcile(d) && was_blocked {
            d.status = if !was_waiting_login && d.cooldown_until.unwrap_or(0) > now {
                "cooldown".into()
            } else {
                "idle".into()
            };
        }
        let cfg = d.parsed_config();
        if can_auto_schedule(d, &cfg) && (was_blocked || (!is_busy && d.next_run_at.is_none())) {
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
        // 独立 sync() 期间将列表、意图核对、历史与排期合并为单次状态提交，此处仅做账号指纹校验
        if self.sync_in_progress.load(Ordering::SeqCst) {
            let guard = self.state.lock().unwrap();
            if let Some(ref bound_key) = guard.data.account_key {
                if bound_key != &list.account_key {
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
        let prev_data = {
            let mut guard = self.state.lock().unwrap();
            let prev_snapshot = guard.data.clone();
            if let Err(err) = Self::apply_list_to_data(&mut guard.data, list, now, is_busy) {
                guard.data = prev_snapshot;
                return Err(err);
            }
            prev_snapshot
        };
        if let Err(err) = self.try_persist_and_emit() {
            self.state.lock().unwrap().data = prev_data;
            return Err(err);
        }
        Ok(())
    }

    fn record_failure(&self, action: &str, err: &IcloudError) {
        let now = self.now();
        let mut guard = self.state.lock().unwrap();
        let d = &mut guard.data;
        let cfg = d.parsed_config();
        let was_waiting_login = is_needs_login(d);
        let kind = err.kind.as_str();

        if err.creation_rejected && d.pending_create.as_ref().is_some_and(|p| !p.confirmed) {
            d.pending_create = None;
        }
        remember_cooldown(d, err, now);

        if let Some(ref pd) = d.pending_delete.clone() {
            d.status = "uncertain".into();
            let mut eff_cfg = cfg;
            if kind == "account" {
                eff_cfg.enabled = false;
                d.set_config(&eff_cfg);
            }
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
            let mut eff_cfg = cfg;
            if kind == "account" {
                eff_cfg.enabled = false;
                d.set_config(&eff_cfg);
            }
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
            "rate_limit" | "limit" => {
                d.status = "cooldown".into();
                d.failures = 0;
                d.next_run_at = if cfg.enabled {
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
                let mut next_cfg = cfg;
                next_cfg.enabled = false;
                d.set_config(&next_cfg);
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
                d.status = if d.cooldown_until.unwrap_or(0) > now {
                    "cooldown".into()
                } else {
                    "idle".into()
                };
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
            .any(|r| r.account_id == ICLOUD_RESOURCE_ID)
        {
            return Err(IcloudError::new(
                "close",
                "iCloud 浏览器仍在运行或等待回收，请先关闭",
            ));
        }

        let mgr_for_list = Arc::clone(self);
        let mgr_for_close = Arc::clone(self);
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
                tokio::spawn(async move {
                    if mgr.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    // 等待正在执行的短任务结束，再释放手动窗口句柄
                    while mgr.busy.load(Ordering::SeqCst) && !mgr.stopping.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    if mgr.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    let has_manual = mgr.manual.lock().await.is_some();
                    if has_manual {
                        let _ = mgr.close().await;
                    }
                });
            }),
        };

        let browser = (self.browser_factory)(hooks);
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

    pub async fn open(self: &Arc<Self>, operation_id: Option<String>) -> Result<Value, CoreError> {
        let _guard = self.begin_exclusive("open")?;
        let res: Result<Value, IcloudError> = async {
            if self.manual.lock().await.is_some() {
                return Ok(json!({ "ok": true }));
            }
            let cfg = self.state.lock().unwrap().data.parsed_config();
            let browser = self.new_browser(cfg, true, operation_id).await?;
            *self.manual.lock().await = Some(Arc::clone(&browser));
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
                    .find(|r| r.account_id == ICLOUD_RESOURCE_ID);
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
                let prev_data = {
                    let mut st = self.state.lock().unwrap();
                    let prev_snapshot = st.data.clone();
                    if let Err(err) = Self::apply_list_to_data(&mut st.data, &list, now, true) {
                        st.data = prev_snapshot;
                        return Err(err);
                    }
                    let d = &mut st.data;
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
                            list.emails.len(),
                            email
                        );
                        record_history(d, now, "reconcile", "ok", &msg);
                        resolved = true;
                    }
                    if resolved {
                        d.status = if d.cooldown_until.unwrap_or(0) > now {
                            "cooldown".into()
                        } else {
                            "idle".into()
                        };
                        let cfg = d.parsed_config();
                        if can_auto_schedule(d, &cfg) {
                            d.next_run_at = Some(compute_next_schedule_at(d, &cfg, now));
                        }
                    }
                    d.failures = 0;
                    if !resolved {
                        let msg = format!("已同步 {} 个 iCloud 邮箱", list.emails.len());
                        record_history(d, now, "sync", "ok", &msg);
                    }
                    prev_snapshot
                };
                // 将本次列表、意图变更、核对历史与排期一次性落盘；失败时回滚保留待核对状态并向上传播错误
                if let Err(err) = self.try_persist_and_emit() {
                    self.state.lock().unwrap().data = prev_data;
                    return Err(err);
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
        if self.busy.load(Ordering::SeqCst) {
            return Err(busy_error());
        }
        {
            let st = self.state.lock().unwrap();
            let cfg = st.data.parsed_config();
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
        }
        if self.manual.lock().await.is_some() {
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
        self.create_inner(operation_id, false, false).await
    }

    pub async fn tick(self: &Arc<Self>) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        let now = self.now();
        let (should_run, has_pending, next_run_at) = {
            let mut st = self.state.lock().unwrap();
            let cfg = st.data.parsed_config();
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
            let cfg = {
                let mut st = self.state.lock().unwrap();
                if st.data.pending_delete.is_some() {
                    return Err(IcloudError::new("validation", "删除结果待核对，请先同步列表"));
                }
                let cfg = st.data.parsed_config();
                if automatic && !cfg.enabled {
                    return Ok(json!({ "ok": true }));
                }
                clear_expired_cooldown(&mut st.data, now);
                let allowed_at = next_allowed_create(&st.data, now);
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
                cfg
            };
            if automatic {
                self.persist_and_emit();
            }

            let (browser, owned) = self.acquire_browser(operation_id).await?;
            let work: Result<Value, IcloudError> = async {
                let target = if !automatic || cfg.mode == "single" {
                    1usize
                } else if cfg.mode == "batch" {
                    cfg.batch_size as usize
                } else {
                    usize::MAX
                };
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

                let mut last_email: Option<String> = None;
                let mut consecutive_unconfirmed: usize = 0;
                let mut unconfirmed_total: usize = 0;
                let loop_res: Result<(), IcloudError> = async {
                    while count < target {
                        let loop_now = self.now();
                        {
                            let st = self.state.lock().unwrap();
                            if self.stopping.load(Ordering::SeqCst)
                                || (automatic && !st.data.parsed_config().enabled)
                            {
                                break;
                            }
                            if !immediate {
                                let allowed_at = next_allowed_create(&st.data, loop_now);
                                if allowed_at > loop_now {
                                    return Err(IcloudError::with_retry_at(
                                        "rate_limit",
                                        "已达到本地滚动一小时申请限制，等待冷却",
                                        Some(allowed_at),
                                    ));
                                }
                                if cfg.mode != "until_limit" {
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
                        }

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
                                if mgr_for_cb.stopping.load(Ordering::SeqCst)
                                    || (automatic
                                        && !mgr_for_cb
                                            .state
                                            .lock()
                                            .unwrap()
                                            .data
                                            .parsed_config()
                                            .enabled)
                                {
                                    return Err(IcloudError::new("cancelled", "自动申请已停止"));
                                }
                                let prev_pending = {
                                    let mut st = mgr_for_cb.state.lock().unwrap();
                                    let prev = st.data.pending_create.clone();
                                    st.data.pending_create = Some(PendingCreateIntent {
                                        email: candidate.clone(),
                                        at: mgr_for_cb.now(),
                                        confirmed: false,
                                    });
                                    prev
                                };
                                if let Err(err) = mgr_for_cb.try_persist_and_emit() {
                                    let mut st = mgr_for_cb.state.lock().unwrap();
                                    st.data.pending_create = prev_pending;
                                    return Err(err);
                                }
                                *cand_for_cb.lock().unwrap() = Some(candidate);
                                Ok(())
                            });

                        let mut creation_error: Option<IcloudError> = None;
                        match browser.create(cfg.clone(), before_submit).await {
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
                            //    连续未确认达到上限（2 次）或本轮累计上限（3 次）时温和结束本轮，保持正常调度；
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
                            if automatic && cfg.mode != "single" {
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

                if let Err(err) = loop_res {
                    let has_pending = self.state.lock().unwrap().data.pending_create.is_some();
                    if automatic
                        && matches!(err.kind.as_str(), "rate_limit" | "limit")
                        && !has_pending
                    {
                        self.record_failure("create", &err);
                        let now_end = self.now();
                        {
                            let mut st = self.state.lock().unwrap();
                            let enabled_now = st.data.parsed_config().enabled;
                            let suffix = if enabled_now {
                                "，冷却后自动继续"
                            } else {
                                "，自动申请已停止"
                            };
                            let unconf_note = if unconfirmed_total > 0 {
                                format!("（另有 {unconfirmed_total} 次提交未在云端确认，已记入待观察）")
                            } else {
                                String::new()
                            };
                            record_history(
                                &mut st.data,
                                now_end,
                                "round",
                                "cooldown",
                                &format!("本轮已申请 {count} 个邮箱{unconf_note}，已达到申请限额{suffix}"),
                            );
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
                {
                    let mut st = self.state.lock().unwrap();
                    let cur_cfg = st.data.parsed_config();
                    st.data.status = "idle".into();
                    st.data.failures = 0;
                    st.data.cooldown_until = None;
                    st.data.next_run_at = if cur_cfg.enabled {
                        Some(now_end + i64::from(cur_cfg.interval_minutes) * 60_000)
                    } else {
                        None
                    };
                    if automatic && (cur_cfg.mode != "single" || unconfirmed_total > 0) {
                        let suffix = if cur_cfg.enabled {
                            ""
                        } else {
                            "，自动申请已停止"
                        };
                        let unconf_note = if unconfirmed_total > 0 {
                            format!("（另有 {unconfirmed_total} 次提交未在云端确认，已记入待观察）")
                        } else {
                            String::new()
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
            let mut st = self.state.lock().unwrap();
            if !deferred && st.data.pending_create.is_none() {
                let cfg = st.data.parsed_config();
                if immediate && count == 0 {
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

    pub async fn delete(
        self: &Arc<Self>,
        emails: &[String],
        operation_id: Option<String>,
        on_progress: Option<DeleteProgressFn>,
    ) -> Result<Value, CoreError> {
        // 整批前置校验，非法输入绝不启动浏览器
        let addresses = validate_delete_emails(emails)?;
        let _guard = self.begin_exclusive("delete")?;

        let emit_progress = |patch: IcloudDeleteProgress| {
            if let Some(ref cb) = on_progress {
                cb(patch);
            }
        };

        let res: Result<Value, IcloudError> = async {
            {
                let mut st = self.state.lock().unwrap();
                if has_pending_reconcile(&st.data) {
                    return Err(IcloudError::new(
                        "validation",
                        "请先同步列表核对上次操作结果，再删除邮箱",
                    ));
                }
                st.active_delete = Some(ActiveDeleteSession {
                    cancel_requested: false,
                    total: addresses.len(),
                    processed: 0,
                    on_progress: on_progress.clone(),
                });
            }

            emit_progress(IcloudDeleteProgress {
                state: None,
                stage: "syncing".into(),
                progress: 0.0,
                message: format!("正在同步列表，准备删除 {} 个邮箱", addresses.len()),
                result: json!({
                    "total": addresses.len(),
                    "processed": 0,
                    "count": 0,
                    "skipped": 0,
                    "currentEmail": Value::Null,
                    "remainingEmails": addresses,
                }),
                blocks_update: None,
            });

            let (browser, owned) = self.acquire_browser(operation_id).await?;
            let work: Result<Value, IcloudError> = async {
                let mut list = browser.sync().await?;
                self.accept_list(&list)?;

                let cancel_requested = || {
                    self.state
                        .lock()
                        .unwrap()
                        .active_delete
                        .as_ref()
                        .is_some_and(|s| s.cancel_requested)
                };

                if cancel_requested() {
                    let cancel_msg = format!(
                        "已停止批量删除：已删除 0 个，跳过 0 个，剩余 {} 个未处理",
                        addresses.len()
                    );
                    let now = self.now();
                    {
                        let mut st = self.state.lock().unwrap();
                        st.data.status = if st.data.cooldown_until.unwrap_or(0) > now {
                            "cooldown".into()
                        } else {
                            "idle".into()
                        };
                        st.data.failures = 0;
                        record_history(&mut st.data, now, "delete", "cancelled", &cancel_msg);
                    }
                    self.persist_and_emit();
                    let payload = json!({
                        "ok": false,
                        "cancelled": true,
                        "count": 0,
                        "skipped": 0,
                        "total": addresses.len(),
                        "processed": 0,
                        "remainingEmails": addresses,
                    });
                    emit_progress(IcloudDeleteProgress {
                        state: Some("cancelled".into()),
                        stage: "cancelled".into(),
                        progress: 0.0,
                        message: cancel_msg,
                        result: payload.clone(),
                        blocks_update: Some(false),
                    });
                    return Ok(payload);
                }

                {
                    let mut st = self.state.lock().unwrap();
                    st.data.status = "deleting".into();
                    record_history(
                        &mut st.data,
                        self.now(),
                        "delete",
                        "started",
                        &format!("开始删除 {} 个邮箱", addresses.len()),
                    );
                }
                self.persist_and_emit();

                let mut count = 0usize;
                let mut skipped = 0usize;
                let mut processed = 0usize;

                let push_progress =
                    |idx: usize,
                     cnt: usize,
                     skp: usize,
                     current_email: Option<&str>,
                     custom_msg: Option<String>| {
                        let is_cancelling = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(ref mut s) = st.active_delete {
                                s.processed = idx;
                                s.cancel_requested
                            } else {
                                false
                            }
                        };
                        let msg = custom_msg.unwrap_or_else(|| match current_email {
                            Some(em) => format!(
                                "正在删除 {} / {}：{}（已删 {}，跳过 {}）",
                                idx + 1,
                                addresses.len(),
                                em,
                                cnt,
                                skp
                            ),
                            None => format!(
                                "已处理 {} / {}（已删 {}，跳过 {}）",
                                idx,
                                addresses.len(),
                                cnt,
                                skp
                            ),
                        });
                        emit_progress(IcloudDeleteProgress {
                            state: None,
                            stage: if is_cancelling {
                                "cancelling"
                            } else {
                                "deleting"
                            }
                            .into(),
                            progress: if addresses.is_empty() {
                                0.0
                            } else {
                                idx as f64 / addresses.len() as f64
                            },
                            message: msg,
                            result: json!({
                                "total": addresses.len(),
                                "processed": idx,
                                "count": cnt,
                                "skipped": skp,
                                "currentEmail": current_email,
                                "remainingEmails": &addresses[idx..],
                            }),
                            blocks_update: None,
                        });
                    };

                push_progress(
                    0,
                    0,
                    0,
                    None,
                    Some(format!("开始删除 {} 个邮箱", addresses.len())),
                );

                for (index, email) in addresses.iter().enumerate() {
                    if self.stopping.load(Ordering::SeqCst) {
                        return Err(IcloudError::new("cancelled", "批量删除已停止"));
                    }
                    if cancel_requested() {
                        break;
                    }
                    let remote_row = list
                        .emails
                        .iter()
                        .find(|item| item.email.eq_ignore_ascii_case(email))
                        .cloned();

                    let Some(row) = remote_row else {
                        let removed_local = {
                            let mut st = self.state.lock().unwrap();
                            let before = st.data.emails.len();
                            st.data
                                .emails
                                .retain(|item| !item.email.eq_ignore_ascii_case(email));
                            let changed = st.data.emails.len() != before;
                            if changed {
                                record_history(
                                    &mut st.data,
                                    self.now(),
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
                                    self.now(),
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
                        processed = index + 1;
                        self.persist_and_emit();
                        push_progress(processed, count, skipped, None, None);
                        continue;
                    };

                    push_progress(index, count, skipped, Some(email), None);
                    {
                        let mut st = self.state.lock().unwrap();
                        st.data.last_message =
                            format!("正在删除 {} / {}：{}", index + 1, addresses.len(), email);
                    }
                    self.persist_and_emit();

                    let mgr_for_del = Arc::clone(self);
                    let row_id = row.id.clone();
                    let row_email = row.email.clone();
                    let before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send> =
                        Box::new(move || {
                            if mgr_for_del.stopping.load(Ordering::SeqCst) {
                                return Err(IcloudError::new("cancelled", "批量删除已停止"));
                            }
                            let prev_pending = {
                                let mut st = mgr_for_del.state.lock().unwrap();
                                let prev = st.data.pending_delete.clone();
                                st.data.pending_delete = Some(PendingDeleteIntent {
                                    id: row_id,
                                    email: row_email,
                                });
                                prev
                            };
                            if let Err(err) = mgr_for_del.try_persist_and_emit() {
                                let mut st = mgr_for_del.state.lock().unwrap();
                                st.data.pending_delete = prev_pending;
                                return Err(err);
                            }
                            Ok(())
                        });

                    let deletion_error = browser.delete(row.clone(), before_delete).await.err();

                    // 无论成功还是中断，都必须重新同步列表核对云端是否已彻底消失
                    match browser.sync().await {
                        Ok(fresh) => {
                            self.accept_list(&fresh)?;
                            list = fresh;
                        }
                        Err(sync_err) => {
                            return Err(deletion_error.unwrap_or(sync_err));
                        }
                    }

                    let still_remote = list
                        .emails
                        .iter()
                        .any(|item| item.id == row.id || item.email.eq_ignore_ascii_case(email));
                    if still_remote {
                        return Err(deletion_error.unwrap_or_else(|| {
                            IcloudError::new(
                                "service",
                                format!(
                                    "未确认删除：{email}，已停止批量删除，请查看云端状态后重试"
                                ),
                            )
                        }));
                    }
                    if let Some(err) = deletion_error {
                        let still_local = self
                            .state
                            .lock()
                            .unwrap()
                            .data
                            .emails
                            .iter()
                            .any(|item| item.id == row.id);
                        if still_local {
                            return Err(err);
                        }
                    }

                    count += 1;
                    processed = index + 1;
                    {
                        let mut st = self.state.lock().unwrap();
                        record_history(
                            &mut st.data,
                            self.now(),
                            "delete",
                            "ok",
                            &format!(
                                "已删除 {} 个（{} / {}）：{}",
                                count,
                                index + 1,
                                addresses.len(),
                                email
                            ),
                        );
                    }
                    self.persist_and_emit();
                    push_progress(processed, count, skipped, None, None);
                }

                let now_done = self.now();
                {
                    let mut st = self.state.lock().unwrap();
                    st.data.status = if st.data.cooldown_until.unwrap_or(0) > now_done {
                        "cooldown".into()
                    } else {
                        "idle".into()
                    };
                    st.data.failures = 0;
                }

                if cancel_requested() && processed < addresses.len() {
                    let remaining_emails = addresses[processed..].to_vec();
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
                    self.persist_and_emit();
                    let payload = json!({
                        "ok": false,
                        "cancelled": true,
                        "count": count,
                        "skipped": skipped,
                        "total": addresses.len(),
                        "processed": processed,
                        "remainingEmails": remaining_emails,
                    });
                    emit_progress(IcloudDeleteProgress {
                        state: Some("cancelled".into()),
                        stage: "cancelled".into(),
                        progress: processed as f64 / addresses.len() as f64,
                        message: cancel_msg,
                        result: payload.clone(),
                        blocks_update: Some(false),
                    });
                    return Ok(payload);
                }

                let done_msg =
                    format!("删除完成：已删除 {count} 个，跳过 {skipped} 个（本地和云端均未找到）");
                {
                    let mut st = self.state.lock().unwrap();
                    record_history(&mut st.data, self.now(), "delete", "ok", &done_msg);
                }
                self.persist_and_emit();
                emit_progress(IcloudDeleteProgress {
                    state: None,
                    stage: "complete".into(),
                    progress: 1.0,
                    message: done_msg,
                    result: json!({
                        "ok": true,
                        "count": count,
                        "skipped": skipped,
                        "total": addresses.len(),
                        "processed": addresses.len(),
                        "remainingEmails": [],
                    }),
                    blocks_update: None,
                });
                Ok(json!({ "ok": true, "count": count, "skipped": skipped }))
            }
            .await;

            if owned {
                let _ = self.close_browser(&browser).await;
            }
            work
        }
        .await;

        {
            let mut st = self.state.lock().unwrap();
            if st.data.status == "deleting" {
                st.data.status = if has_pending_reconcile(&st.data) {
                    "uncertain".into()
                } else if st.data.cooldown_until.unwrap_or(0) > self.now() {
                    "cooldown".into()
                } else {
                    "idle".into()
                };
            }
            st.active_delete = None;
        }
        drop(_guard);
        self.finish_exclusive("delete", res)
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
        self.stopping.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        self.schedule_notify.notify_waiters();
        if let Ok(mut slot) = self.scheduler_abort.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
        if let Some(m) = self.manual.lock().await.take() {
            let _ = m.close().await;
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

fn can_auto_reconcile(data: &IcloudStoredData, cfg: &IcloudStoredConfig) -> bool {
    cfg.enabled && !is_needs_login(data) && has_pending_reconcile(data) && data.next_run_at.is_some()
}

fn can_auto_schedule(data: &IcloudStoredData, cfg: &IcloudStoredConfig) -> bool {
    cfg.enabled && !is_needs_login(data) && !has_pending_reconcile(data)
}

fn compute_next_reconcile_at(data: &IcloudStoredData, cfg: &IcloudStoredConfig, now: i64) -> i64 {
    let shift = data.failures.max(1).saturating_sub(1).min(3);
    let retry_minutes = (5u32 << shift).min(cfg.interval_minutes);
    data.cooldown_until
        .unwrap_or(0)
        .max(now + i64::from(retry_minutes) * 60_000)
}

fn compute_next_schedule_at(data: &IcloudStoredData, cfg: &IcloudStoredConfig, now: i64) -> i64 {
    (now + i64::from(cfg.interval_minutes) * 60_000).max(next_allowed_create(data, now))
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

fn load_stored_data(repo: &Arc<Mutex<KeeperRepository>>) -> IcloudStoredData {
    let raw = repo
        .lock()
        .ok()
        .and_then(|r| r.load_icloud_state_json().ok().flatten());
    match raw {
        Some(json_str) => serde_json::from_str::<IcloudStoredData>(&json_str).unwrap_or_default(),
        None => IcloudStoredData::default(),
    }
}

fn save_stored_data(
    repo: &Arc<Mutex<KeeperRepository>>,
    data: &IcloudStoredData,
) -> Result<(), IcloudError> {
    let json_str = serde_json::to_string(data)
        .map_err(|e| IcloudError::new("service", format!("序列化 iCloud 状态失败：{e}")))?;
    let r = repo
        .lock()
        .map_err(|_| IcloudError::new("service", "存储锁已损坏，未提交操作"))?;
    r.save_icloud_state_json(&json_str)
        .map_err(|e| IcloudError::new("service", format!("写入 iCloud 持久化意图失败：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicU64};

    use crate::browser::icloud::browser::BoxFuture;
    use crate::cdp::HeadlessIdentityCache;
    use crate::dto::IcloudEmailDto;
    use crate::network::ProxyManager;
    use crate::storage::sealing::{MasterKey, SealingBox};

    struct MockRemote {
        account_key: String,
        emails: Vec<IcloudEmailDto>,
        creates: usize,
        deletes: Vec<(String, String)>,
        create_error: Option<IcloudError>,
        hide_next_list_email: Option<String>,
        sync_error: Option<IcloudError>,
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
                    let mut r = self.remote.lock().unwrap();
                    if let Some(err) = r.sync_error.clone() {
                        return Err(err);
                    }
                    let hidden = r.hide_next_list_email.take();
                    let emails: Vec<IcloudEmailDto> = r
                        .emails
                        .iter()
                        .filter(|e| hidden.as_deref() != Some(e.email.as_str()))
                        .cloned()
                        .collect();
                    IcloudListSnapshot {
                        account_key: r.account_key.clone(),
                        emails,
                        sequence: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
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
                let id = format!("new-{next_id}");
                let email = format!("new-{next_id}@icloud.com");
                before_submit(email.clone())?;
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
                    return Err(err);
                }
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
            })
        }

        fn delete<'a>(
            &'a self,
            row: IcloudEmailDto,
            before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send>,
        ) -> BoxFuture<'a, Result<(), IcloudError>> {
            Box::pin(async move {
                before_delete()?;
                let mut r = self.remote.lock().unwrap();
                r.deletes.push((row.id.clone(), row.remote_state.clone()));
                r.emails.retain(|e| e.id != row.id);
                Ok(())
            })
        }

        fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn make_test_manager(
        now_atom: Arc<AtomicI64>,
        remote: Arc<Mutex<MockRemote>>,
    ) -> Arc<IcloudManager> {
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
        IcloudManager::new(IcloudManagerOptions {
            repo,
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir,
            endpoints: IcloudEndpointConfig::default(),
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

    #[tokio::test]
    async fn dropped_response_reconciles_by_list_only_with_zero_resend_and_guards_account_mix() {
        let now = Arc::new(AtomicI64::new(1_792_663_200_000));
        let remote = Arc::new(Mutex::new(MockRemote {
            account_key: "acct-a".into(),
            emails: vec![IcloudEmailDto {
                id: "old-1".into(),
                email: "old-1@icloud.com".into(),
                label: "G".into(),
                cloud_note: "云端".into(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: ms_to_iso(Some(1_792_650_000_000)).unwrap(),
            }],
            creates: 0,
            deletes: Vec::new(),
            create_error: None,
            hide_next_list_email: None,
            sync_error: None,
        }));
        let mgr = make_test_manager(Arc::clone(&now), Arc::clone(&remote));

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
        let remote = Arc::new(Mutex::new(MockRemote {
            account_key: "acct-a".into(),
            emails: Vec::new(),
            creates: 0,
            deletes: Vec::new(),
            create_error: None,
            hide_next_list_email: None,
            sync_error: None,
        }));
        let mgr = make_test_manager(Arc::clone(&now), Arc::clone(&remote));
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
        let remote = Arc::new(Mutex::new(MockRemote {
            account_key: "acct-a".into(),
            emails: vec![IcloudEmailDto {
                id: "old-1".into(),
                email: "old-1@icloud.com".into(),
                label: "L".into(),
                cloud_note: String::new(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: "2026-08-30T00:00:00Z".into(),
            }],
            creates: 0,
            deletes: Vec::new(),
            create_error: None,
            hide_next_list_email: None,
            sync_error: None,
        }));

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
        let mgr = IcloudManager::new(IcloudManagerOptions {
            repo: Arc::clone(&repo),
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir,
            endpoints: IcloudEndpointConfig::default(),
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
        let mut sync_busy_events = Vec::new();
        while let Ok(evt) = events_rx.try_recv() {
            if evt.name == "icloud.changed" {
                if let Some(busy) = evt.payload.get("busy").and_then(Value::as_bool) {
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
                if let Some(busy) = evt.payload.get("busy").and_then(Value::as_bool) {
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
        // 1. 文件型 SQLite 预置旧版已停用配置（61 字符标签、201 字符备注）：启动后必须原样保留且不得重新启用或排期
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
            let mgr = IcloudManager::new(IcloudManagerOptions {
                repo: Arc::clone(&repo),
                browser_runs: runs,
                launcher,
                events_tx,
                data_dir: dir.clone(),
                endpoints: IcloudEndpointConfig::default(),
                clock: Some(Arc::new(move || now_val)),
                browser_factory: None,
            });
            let st = mgr.state();
            assert!(!st.config.enabled, "{tag}: 已停用配置启动后不得被重新启用");
            assert_eq!(st.config.mode.as_deref(), Some("single"));
            assert_eq!(st.config.network_mode, "system");
            assert_eq!(st.config.label, label);
            assert_eq!(st.config.note, note);
            assert!(st.next_run_at.is_none(), "{tag}: 已停用配置不得生成排期");

            // 独立 SQLite 连接确认落盘值仍为 enabled=false
            let verify_repo = KeeperRepository::open(&OpenOptions::new(db_path.clone())).unwrap();
            let raw_saved: Value =
                serde_json::from_str(&verify_repo.load_icloud_state_json().unwrap().unwrap())
                    .unwrap();
            assert_eq!(
                raw_saved
                    .pointer("/config/enabled")
                    .and_then(Value::as_bool),
                Some(false)
            );

            // 再次保存原配置同样应成功
            let resaved = mgr
                .save_config(&legacy_cfg)
                .expect("合法 61 字标签 / 201 字备注配置应允许再次保存");
            assert!(!resaved.config.enabled);
            assert_eq!(resaved.config.label, label);
            assert_eq!(resaved.config.note, note);
            mgr.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        }

        // 2. 普通 503 不触发配额冷却；HTTP 429 Retry-After: 300 搭配 1 分钟间隔使 cooldownUntil 与 nextRunAt 均落在 +300s
        let now = Arc::new(AtomicI64::new(now_val));
        let remote = Arc::new(Mutex::new(MockRemote {
            account_key: "acc-r9-sync".into(),
            emails: vec![IcloudEmailDto {
                id: "id-1".into(),
                email: "old-1@icloud.com".into(),
                label: "G".into(),
                cloud_note: String::new(),
                local_note: String::new(),
                usage: "unknown".into(),
                remote_state: "active".into(),
                created_at: ms_to_iso(Some(now_val - 10_000)).unwrap(),
            }],
            creates: 0,
            deletes: Vec::new(),
            create_error: None,
            hide_next_list_email: None,
            sync_error: None,
        }));
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("r9-sync")).unwrap(),
        ));
        let (events_tx, _) = broadcast::channel(64);
        let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
        let dir = std::env::temp_dir().join(format!("icloud-r9-sync-{}", uuid::Uuid::new_v4()));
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
        let mgr = IcloudManager::new(IcloudManagerOptions {
            repo: Arc::clone(&repo),
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir.clone(),
            endpoints: IcloudEndpointConfig::default(),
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn automatic_round_option_a_continues_after_phantom_create_and_never_stops_scheduler() {
        use std::collections::VecDeque;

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
                            emails: r.emails.clone(),
                            sequence: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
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
                        MockCreateOutcome::OkPhantom => {
                            // 模拟 Apple /v2/hme/reserve 返回 success:true 但未落库进 /v2/hme/list
                            Ok(email)
                        }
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
        let mgr = IcloudManager::new(IcloudManagerOptions {
            repo: Arc::clone(&repo),
            browser_runs: runs,
            launcher,
            events_tx,
            data_dir: dir.clone(),
            endpoints: IcloudEndpointConfig::default(),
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

        // 1) 方案 A：第 1 个成功 -> 第 2 个幽灵未落库（不锁 uncertain，继续本轮）-> 第 3 个成功 -> 第 4 个撞限额进入冷却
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

        // 2) 若幽灵地址在之后延迟出现在云端列表里，后续任意同步仍应将其标为 unused 并移除观察列表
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

        // 3) 连续 2 次幽灵提交 -> 温和结束本轮，不进 uncertain，保持正常自动调度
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

        // 4) format 错误绝不将调度器置 paused 停死，必须保留 nextRunAt
        remote.lock().unwrap().sync_error = Some(IcloudError::new("format", "列表格式临时异常"));
        assert!(mgr.sync(None).await.is_err());
        assert_ne!(mgr.state().status, "paused");
        assert!(mgr.state().next_run_at.is_some());
        remote.lock().unwrap().sync_error = None;

        // 5) 遗留 pending_create 不再阻止 run_now，自动同步收口后继续执行本轮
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

        // 6) pending_delete 失败后自动调度核对并在 tick() 中自愈恢复调度
        {
            let mut st = mgr.state.lock().unwrap();
            st.data.pending_delete = Some(PendingDeleteIntent {
                id: "missing-del".into(),
                email: "deleted@icloud.com".into(),
            });
        }
        mgr.record_failure("delete", &IcloudError::new("timeout", "删除超时"));
        assert_eq!(mgr.state().status, "uncertain");
        assert!(
            mgr.state().next_run_at.is_some(),
            "pending_delete 同样应安排自动同步核对，不能停死自动申请调度"
        );
        now.fetch_add(2 * HOUR_MS, Ordering::SeqCst);
        mgr.tick().await;
        assert!(mgr.snapshot_stored_data().pending_delete.is_none());
        assert_eq!(mgr.state().status, "idle");
        assert!(mgr.state().next_run_at.is_some());

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
