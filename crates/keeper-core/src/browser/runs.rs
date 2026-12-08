//! `BrowserRunRegistry`：所有托管浏览器进程的唯一登记、优雅关闭与进程树归零回收注册表。
//!
//! 关键不变量（对齐 `docs/SINGLE_PROCESS_ARCHITECTURE.md` §4.2 与 `src/application/browserRuns.js`）：
//! 1. **先登记再启动**：在 `process::launch` 前预分配 `browser_run_id` / `launcher_run_token`；
//! 2. **关闭顺序不可交换**：先通过 CDP `Browser.close` 让 Chrome/Edge 正常落盘 Profile 与 `exit_type=Normal`，
//!    再等待受管进程树（Windows Job / Unix PGID）自然归零；超时后才强杀进程树并核验归零；
//! 3. **未证归零即隔离**：无法证明进程树归零的 run 进入 `close_failed`、留在 `active`、隔离对应 `accountId`，
//!    并按指数退避（15s → 60s）复查回收。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::browser::executable::BrowserEngine;
use crate::browser::locks::AccountLockRegistry;
use crate::cdp::CdpClient;
use crate::dto::{
    BrowserRunCloseResultDto, BrowserRunDto, BrowserRunListResultDto, QuarantinedAccountDto,
};
use crate::events::CoreEvent;
use crate::process::ManagedProcess;
use crate::runtime::slots::ChromeSlotGuard;
use crate::storage::repository::now_iso;

pub const CHROME_CLOSE_BUDGET: Duration = Duration::from_secs(5);
pub const EDGE_CLOSE_BUDGET: Duration = Duration::from_secs(15);
const GRACEFUL_RESERVE: Duration = Duration::from_secs(1);
const GRACEFUL_MAX: Duration = Duration::from_secs(4);
const CHROME_GRACEFUL_DRAIN_MAX: Duration = Duration::from_millis(1_500);
const EDGE_GRACEFUL_DRAIN_MAX: Duration = Duration::from_secs(10);
const RECENT_LIMIT: usize = 50;
const RECENT_TTL: Duration = Duration::from_secs(30 * 60);
const RECHECK_BASE: Duration = Duration::from_secs(15);
const RECHECK_MAX: Duration = Duration::from_secs(60);

pub struct RegisterRunInput {
    pub account_id: String,
    pub operation_id: Option<String>,
    pub purpose: String,
    pub effective_source: Option<String>,
    pub profile_path: Option<String>,
    pub headless: bool,
    pub engine: BrowserEngine,
    pub chrome_slot: Option<ChromeSlotGuard>,
}

struct ActiveRun {
    dto: BrowserRunDto,
    headless: bool,
    engine: BrowserEngine,
    process: Option<Arc<Mutex<Option<ManagedProcess>>>>,
    client: Option<CdpClient>,
    _chrome_slot: Option<ChromeSlotGuard>,
    closing_rx: Option<watch::Receiver<bool>>,
    recheck_delay: Duration,
    recheck_scheduled: bool,
}

struct RecentEntry {
    dto: BrowserRunDto,
    closed_at: Instant,
}

struct RegistryState {
    active: HashMap<String, ActiveRun>,
    recent: VecDeque<RecentEntry>,
    quarantined: HashMap<String, String>,
}

pub struct BrowserRunRegistry {
    state: Mutex<RegistryState>,
    events_tx: broadcast::Sender<CoreEvent>,
    close_budget_override: Option<Duration>,
    locks: Option<Arc<AccountLockRegistry>>,
    recheck_cancel: CancellationToken,
}

impl BrowserRunRegistry {
    pub fn new(events_tx: broadcast::Sender<CoreEvent>) -> Self {
        Self::with_locks_and_budget(events_tx, None, None)
    }

    pub fn with_locks(
        events_tx: broadcast::Sender<CoreEvent>,
        locks: Arc<AccountLockRegistry>,
    ) -> Self {
        Self::with_locks_and_budget(events_tx, Some(locks), None)
    }

    pub fn with_budget_override(
        events_tx: broadcast::Sender<CoreEvent>,
        close_budget_override: Option<Duration>,
    ) -> Self {
        Self::with_locks_and_budget(events_tx, None, close_budget_override)
    }

    pub fn with_locks_and_budget(
        events_tx: broadcast::Sender<CoreEvent>,
        locks: Option<Arc<AccountLockRegistry>>,
        close_budget_override: Option<Duration>,
    ) -> Self {
        Self {
            state: Mutex::new(RegistryState {
                active: HashMap::new(),
                recent: VecDeque::new(),
                quarantined: HashMap::new(),
            }),
            events_tx,
            close_budget_override,
            locks,
            recheck_cancel: CancellationToken::new(),
        }
    }

    pub fn cancel_all_rechecks(&self) {
        self.recheck_cancel.cancel();
    }

    pub fn count_by_purpose(&self) -> BTreeMap<String, u32> {
        let guard = self.lock_state();
        let mut counts = BTreeMap::new();
        for run in guard.active.values() {
            *counts.entry(run.dto.purpose.clone()).or_insert(0) += 1;
        }
        counts
    }

    pub fn active_count(&self) -> usize {
        self.lock_state().active.len()
    }

    /// 原子更新活动 `BrowserRun` 的 `effectiveSource` 与派生 `purpose`（队列提升时同步）。
    pub fn update_effective_source(
        &self,
        browser_run_id: &str,
        effective_source: &str,
        purpose: Option<&str>,
    ) {
        let dto = {
            let mut guard = self.lock_state();
            let Some(run) = guard.active.get_mut(browser_run_id) else {
                return;
            };
            if run.closing_rx.is_some() {
                return;
            }
            run.dto.effective_source = Some(effective_source.to_string());
            if let Some(p) = purpose {
                run.dto.purpose = p.to_string();
            }
            run.dto.clone()
        };
        self.emit_run(&dto);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit_run(&self, dto: &BrowserRunDto) {
        if let Ok(payload) = serde_json::to_value(dto) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("browserRun.changed", payload));
        }
    }

    /// 在 `process::launch` 前预登记一次浏览器运行，分配唯一 `browserRunId` 与 `launcherRunToken`。
    pub fn register(&self, input: RegisterRunInput) -> BrowserRunDto {
        let run_id = Uuid::new_v4().to_string();
        let token = Uuid::new_v4().to_string();
        let dto = BrowserRunDto {
            browser_run_id: run_id.clone(),
            account_id: input.account_id,
            operation_id: input.operation_id,
            purpose: input.purpose,
            effective_source: input.effective_source,
            profile_path: input.profile_path,
            root_pid: None,
            root_start_time: None,
            debug_endpoint_fingerprint: None,
            launcher_run_token: Some(token),
            broker_generation_id: None,
            started_at: now_iso(),
            state: "waiting".into(),
            close_reason: None,
            close_error: None,
        };
        {
            let mut guard = self.lock_state();
            guard.active.insert(
                run_id,
                ActiveRun {
                    dto: dto.clone(),
                    headless: input.headless,
                    engine: input.engine,
                    process: None,
                    client: None,
                    _chrome_slot: input.chrome_slot,
                    closing_rx: None,
                    recheck_delay: RECHECK_BASE,
                    recheck_scheduled: false,
                },
            );
        }
        self.emit_run(&dto);
        dto
    }

    /// 当 `process::launch` 明确失败且未创建任何进程时，撤回预登记并归档为已关闭。
    pub fn forget_unstarted(&self, browser_run_id: &str, reason: &str) {
        let dto_opt = {
            let mut guard = self.lock_state();
            if let Some(mut run) = guard.active.remove(browser_run_id) {
                run.dto.launcher_run_token = None;
                run.dto.state = "closed".into();
                run.dto.close_reason = Some(reason.to_string());
                let dto = run.dto.clone();
                push_recent(&mut guard.recent, dto.clone());
                Some(dto)
            } else {
                None
            }
        };
        if let Some(dto) = dto_opt {
            self.emit_run(&dto);
        }
    }

    /// 将已通过 `process::launch` 启动的 `ManagedProcess` 绑定到对应 `BrowserRun`。
    pub fn attach_process(
        &self,
        browser_run_id: &str,
        process: ManagedProcess,
        debug_endpoint_fingerprint: Option<String>,
    ) -> Option<Arc<Mutex<Option<ManagedProcess>>>> {
        let pid = process.pid();
        let gen_id = process.generation_id().to_string();
        let start_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .ok();
        let proc_arc = Arc::new(Mutex::new(Some(process)));

        let dto = {
            let mut guard = self.lock_state();
            let run = guard.active.get_mut(browser_run_id)?;
            if run.closing_rx.is_some() {
                return None;
            }
            run.dto.root_pid = Some(pid);
            run.dto.root_start_time = start_ms;
            run.dto.broker_generation_id = Some(gen_id);
            if debug_endpoint_fingerprint.is_some() {
                run.dto.debug_endpoint_fingerprint = debug_endpoint_fingerprint;
            }
            run.dto.state = "launching".into();
            run.process = Some(Arc::clone(&proc_arc));
            run.dto.clone()
        };
        self.emit_run(&dto);
        Some(proc_arc)
    }

    /// 绑定已连接的 CDP 客户端，并将状态推进为 `running`。
    pub fn mark_running(
        &self,
        browser_run_id: &str,
        client: CdpClient,
        debug_endpoint_fingerprint: Option<String>,
    ) -> Option<BrowserRunDto> {
        let dto = {
            let mut guard = self.lock_state();
            let run = guard.active.get_mut(browser_run_id)?;
            if run.closing_rx.is_some() {
                return None;
            }
            if debug_endpoint_fingerprint.is_some() {
                run.dto.debug_endpoint_fingerprint = debug_endpoint_fingerprint;
            }
            run.client = Some(client);
            run.dto.state = "running".into();
            run.dto.clone()
        };
        self.emit_run(&dto);
        Some(dto)
    }

    pub fn get(&self, browser_run_id: &str) -> Option<BrowserRunDto> {
        let guard = self.lock_state();
        guard
            .active
            .get(browser_run_id)
            .map(|r| r.dto.clone())
            .or_else(|| {
                guard
                    .recent
                    .iter()
                    .find(|e| e.dto.browser_run_id == browser_run_id)
                    .map(|e| e.dto.clone())
            })
    }

    pub fn is_quarantined(&self, account_id: &str) -> Option<String> {
        self.lock_state().quarantined.get(account_id).cloned()
    }

    pub fn list(&self) -> BrowserRunListResultDto {
        let mut guard = self.lock_state();
        prune_recent(&mut guard.recent);
        let mut active: Vec<BrowserRunDto> = guard.active.values().map(|r| r.dto.clone()).collect();
        active.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        let recent: Vec<BrowserRunDto> = guard.recent.iter().map(|e| e.dto.clone()).collect();
        let mut quarantined: Vec<QuarantinedAccountDto> = guard
            .quarantined
            .iter()
            .map(|(account_id, reason)| QuarantinedAccountDto {
                account_id: account_id.clone(),
                reason: reason.clone(),
            })
            .collect();
        quarantined.sort_by(|a, b| a.account_id.cmp(&b.account_id));
        BrowserRunListResultDto {
            chrome_occupancy: active.len() as u32,
            active,
            recent,
            quarantined,
        }
    }

    /// 列出指定账号当前所有正在运行的 Headless run ID（供“打开网页”精准抢占）。
    pub fn active_headless_ids_for_account(&self, account_id: &str) -> Vec<String> {
        let guard = self.lock_state();
        guard
            .active
            .values()
            .filter(|r| {
                r.account_id_matches(account_id)
                    && r.headless
                    && matches!(r.dto.state.as_str(), "waiting" | "launching" | "running")
            })
            .map(|r| r.dto.browser_run_id.clone())
            .collect()
    }

    pub fn active_ids(&self) -> Vec<String> {
        self.lock_state().active.keys().cloned().collect()
    }

    /// 关闭单个 `BrowserRun`（幂等：并发调用复用同一次关闭序列）。
    pub async fn close(
        self: &Arc<Self>,
        browser_run_id: &str,
        reason: &str,
    ) -> Option<BrowserRunDto> {
        enum Action {
            WaitExisting(watch::Receiver<bool>),
            RunClose {
                engine: BrowserEngine,
                client: Option<CdpClient>,
                process: Option<Arc<Mutex<Option<ManagedProcess>>>>,
                done_tx: watch::Sender<bool>,
                closing_dto: Box<BrowserRunDto>,
            },
        }

        let action = {
            let mut guard = self.lock_state();
            let Some(run) = guard.active.get_mut(browser_run_id) else {
                let recent = guard
                    .recent
                    .iter()
                    .find(|e| e.dto.browser_run_id == browser_run_id)
                    .map(|e| e.dto.clone());
                return recent;
            };
            if let Some(ref existing_rx) = run.closing_rx {
                Action::WaitExisting(existing_rx.clone())
            } else {
                let (done_tx, done_rx) = watch::channel(false);
                run.closing_rx = Some(done_rx);
                run.dto.state = "closing".into();
                run.dto.close_reason = Some(reason.to_string());
                Action::RunClose {
                    engine: run.engine,
                    client: run.client.clone(),
                    process: run.process.clone(),
                    done_tx,
                    closing_dto: Box::new(run.dto.clone()),
                }
            }
        };

        match action {
            Action::WaitExisting(mut done_rx) => {
                let _ = done_rx.wait_for(|&done| done).await;
                self.get(browser_run_id)
            }
            Action::RunClose {
                engine,
                client,
                process,
                done_tx,
                closing_dto,
            } => {
                self.emit_run(&closing_dto);
                let budget = self.close_budget_override.unwrap_or(match engine {
                    BrowserEngine::Chrome => CHROME_CLOSE_BUDGET,
                    BrowserEngine::Edge => EDGE_CLOSE_BUDGET,
                });
                let started = Instant::now();
                let mut close_error: Option<String> = None;

                // 阶段 1：先经 CDP Browser.close 触发优雅落盘（不可先强杀）
                let had_client = client.is_some();
                if let Some(ref c) = client {
                    let remaining = budget.saturating_sub(started.elapsed());
                    let graceful_budget =
                        remaining.saturating_sub(GRACEFUL_RESERVE).min(GRACEFUL_MAX);
                    if !graceful_budget.is_zero() {
                        if let Err(err) = c.browser_close(graceful_budget).await {
                            close_error = Some(err.to_string());
                        }
                    }
                }

                // 阶段 2：等待进程树自然归零；超时后才强杀并核验归零
                let tree_reclaimed = match process {
                    None => true,
                    Some(proc_arc) => {
                        let drain_max = match engine {
                            BrowserEngine::Chrome => CHROME_GRACEFUL_DRAIN_MAX,
                            BrowserEngine::Edge => EDGE_GRACEFUL_DRAIN_MAX,
                        };
                        let mut emptied = false;
                        if had_client {
                            let drain_budget = budget
                                .saturating_sub(started.elapsed())
                                .saturating_sub(GRACEFUL_RESERVE)
                                .min(drain_max);
                            emptied = wait_tree_empty(&proc_arc, drain_budget).await;
                        }
                        if !emptied {
                            let force_budget = budget
                                .saturating_sub(started.elapsed())
                                .max(Duration::from_millis(500));
                            let proc_clone = Arc::clone(&proc_arc);
                            emptied = tokio::task::spawn_blocking(move || {
                                let Ok(mut guard) = proc_clone.lock() else {
                                    return false;
                                };
                                let Some(ref mut proc) = *guard else {
                                    return true;
                                };
                                if proc.is_tree_empty().unwrap_or(false) {
                                    *guard = None;
                                    return true;
                                }
                                let empty = proc.terminate_and_wait(force_budget);
                                if empty {
                                    // 归零后释放句柄（Windows 同步关闭 Job 句柄）
                                    *guard = None;
                                }
                                empty
                            })
                            .await
                            .unwrap_or(false);
                        } else {
                            // 优雅退出已归零，释放 ManagedProcess / Job 句柄
                            let proc_clone = Arc::clone(&proc_arc);
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Ok(mut guard) = proc_clone.lock() {
                                    *guard = None;
                                }
                            })
                            .await;
                        }
                        emptied
                    }
                };

                let final_dto = if tree_reclaimed {
                    self.finish_closed(browser_run_id, close_error)
                } else {
                    let err_msg = close_error
                        .unwrap_or_else(|| "浏览器进程树在超时内未完全退出，已隔离该账号".into());
                    self.finish_close_failed(browser_run_id, err_msg)
                };
                let _ = done_tx.send(true);
                final_dto
            }
        }
    }

    pub async fn close_command(self: &Arc<Self>, browser_run_id: &str) -> BrowserRunCloseResultDto {
        let run = self.close(browser_run_id, "user-requested").await;
        let ok = run.as_ref().is_some_and(|r| r.state == "closed");
        BrowserRunCloseResultDto { ok, run }
    }

    pub async fn close_headless_for_account(self: &Arc<Self>, account_id: &str, reason: &str) {
        let ids = self.active_headless_ids_for_account(account_id);
        for id in ids {
            let _ = self.close(&id, reason).await;
        }
    }

    pub async fn close_all(self: &Arc<Self>, reason: &str) {
        let ids = self.active_ids();
        let futs = ids.into_iter().map(|id| {
            let reg = Arc::clone(self);
            let reason = reason.to_string();
            async move {
                let _ = reg.close(&id, &reason).await;
            }
        });
        futures_util::future::join_all(futs).await;
    }

    /// 同步兜底终止所有受管浏览器进程树（供同步 `shutdown` / `Drop` 调用）。
    pub fn terminate_all_sync(&self) {
        let procs: Vec<Arc<Mutex<Option<ManagedProcess>>>> = {
            let mut guard = self.lock_state();
            guard
                .active
                .drain()
                .filter_map(|(_, run)| run.process)
                .collect()
        };
        for proc_arc in procs {
            if let Ok(mut guard) = proc_arc.lock() {
                if let Some(ref mut proc) = *guard {
                    let _ = proc.terminate_and_wait(Duration::from_secs(2));
                }
                *guard = None;
            }
        }
    }

    fn finish_closed(
        &self,
        browser_run_id: &str,
        close_error: Option<String>,
    ) -> Option<BrowserRunDto> {
        let (dto, released_quarantine_account) = {
            let mut guard = self.lock_state();
            let mut run = guard.active.remove(browser_run_id)?;
            run.dto.state = "closed".into();
            run.dto.close_error = close_error;
            let account_id = run.dto.account_id.clone();
            let dto = run.dto.clone();
            push_recent(&mut guard.recent, dto.clone());
            // 若该账号不再有其他 close_failed 记录，解除隔离
            let still_failed = guard
                .active
                .values()
                .any(|r| r.dto.account_id == account_id && r.dto.state == "close_failed");
            let released = if !still_failed && guard.quarantined.remove(&account_id).is_some() {
                Some(account_id)
            } else {
                None
            };
            // run 在此处 drop，随之释放 _chrome_slot
            (dto, released)
        };
        if let (Some(ref locks), Some(ref aid)) = (&self.locks, &released_quarantine_account) {
            locks.release_quarantine(aid);
        }
        self.emit_run(&dto);
        Some(dto)
    }

    fn finish_close_failed(
        self: &Arc<Self>,
        browser_run_id: &str,
        close_error: String,
    ) -> Option<BrowserRunDto> {
        let (dto, account_id, err_copy, should_schedule, delay) = {
            let mut guard = self.lock_state();
            let run = guard.active.get_mut(browser_run_id)?;
            run.closing_rx = None;
            run.client = None;
            run.dto.state = "close_failed".into();
            run.dto.close_error = Some(close_error.clone());
            let account_id = run.dto.account_id.clone();
            let dto = run.dto.clone();
            let should_schedule = !run.recheck_scheduled && !self.recheck_cancel.is_cancelled();
            let delay = run.recheck_delay;
            if should_schedule {
                run.recheck_scheduled = true;
                run.recheck_delay = (run.recheck_delay * 2).min(RECHECK_MAX);
            }
            guard
                .quarantined
                .insert(account_id.clone(), close_error.clone());
            (dto, account_id, close_error, should_schedule, delay)
        };
        if let Some(ref locks) = self.locks {
            locks.quarantine(&account_id, err_copy);
        }
        self.emit_run(&dto);

        if should_schedule {
            let reg = Arc::clone(self);
            let run_id = browser_run_id.to_string();
            let cancel = self.recheck_cancel.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {
                            if !cancel.is_cancelled() {
                                reg.recheck_failed(&run_id).await;
                            }
                        }
                        _ = cancel.cancelled() => {}
                    }
                });
            }
        }
        Some(dto)
    }

    /// 复查处于 `close_failed` 的运行：复用 `close()` 的互斥关闭与归零核验，成功即自动解除隔离。
    pub async fn recheck_failed(self: &Arc<Self>, browser_run_id: &str) {
        let should_retry = {
            let mut guard = self.lock_state();
            let Some(run) = guard.active.get_mut(browser_run_id) else {
                return;
            };
            run.recheck_scheduled = false;
            run.dto.state == "close_failed"
        };
        if should_retry {
            let _ = self.close(browser_run_id, "recheck-close-failed").await;
        }
    }
}

impl ActiveRun {
    fn account_id_matches(&self, account_id: &str) -> bool {
        self.dto.account_id == account_id
    }
}

async fn wait_tree_empty(proc_arc: &Arc<Mutex<Option<ManagedProcess>>>, timeout: Duration) -> bool {
    if timeout.is_zero() {
        return false;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let is_empty = proc_arc
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.is_tree_empty().unwrap_or(false)))
            .unwrap_or(true);
        if is_empty {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    proc_arc
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|p| p.is_tree_empty().unwrap_or(false)))
        .unwrap_or(true)
}

fn push_recent(recent: &mut VecDeque<RecentEntry>, dto: BrowserRunDto) {
    recent.push_front(RecentEntry {
        dto,
        closed_at: Instant::now(),
    });
    prune_recent(recent);
}

fn prune_recent(recent: &mut VecDeque<RecentEntry>) {
    let now = Instant::now();
    recent.retain(|entry| now.saturating_duration_since(entry.closed_at) <= RECENT_TTL);
    while recent.len() > RECENT_LIMIT {
        recent.pop_back();
    }
}
