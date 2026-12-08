//! 统一后台任务队列（对齐 `src/application/backgroundQueue.js` 与 `src/agent/composition.js`）。
//!
//! 核心职责：
//! - 严格遵循全局资源偏序：**工作槽 → 账号锁（try-lock，失败立刻退还工作槽）→ Chrome 槽**；
//! - 同 `(account_id, work_kind, dedupe_params)` 自动去重并原子提升 `effective_source`（队列条目 + Operation + BrowserRun）；
//! - 基于 `config_epoch` / `scheduler_epoch` 对排队与等待 Chrome 槽的条目做语义复验；
//! - 全部已准入执行体跑在 `JoinError` 监督器内：任务 panic/abort 时自动回收 `BrowserRun`、释放账号锁与工作槽、收口 `Operation`、通知终态并继续 `pump`。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::browser::locks::{AccountLockGuard, AccountLockRegistry};
use crate::browser::runs::BrowserRunRegistry;
use crate::dto::{
    JsonValue, OperationDto, QueueBrowserRunsSummaryDto, QueueSnapshotDto, QueueWaitingDto,
};
use crate::error::{codes, ApiError, CoreError};
use crate::events::CoreEvent;
use crate::runtime::operations::{
    describe_join_error, OperationDeclareOptions, OperationRegistry, OperationUpdate,
};
use crate::runtime::slots::{SlotManager, WorkSlotGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkKind {
    AccountRun,
    StatusCheck,
    SelectorCheck,
    AccountRelogin,
}

impl WorkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccountRun => "account-run",
            Self::StatusCheck => "status-check",
            Self::SelectorCheck => "selector-check",
            Self::AccountRelogin => "account-relogin",
        }
    }

    pub fn default_operation_kind(self) -> &'static str {
        match self {
            Self::AccountRun => "account-run",
            Self::StatusCheck => "account-status-refresh",
            Self::SelectorCheck => "selector-check",
            Self::AccountRelogin => "account-relogin-item",
        }
    }

    pub fn browser_purpose(self, source: WorkSource) -> &'static str {
        match self {
            Self::AccountRun => match source {
                WorkSource::Scheduled => "scheduled-run",
                WorkSource::Manual | WorkSource::Background => "manual-run",
            },
            Self::StatusCheck => "status-check",
            Self::SelectorCheck => "selector-check",
            Self::AccountRelogin => "status-check",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkSource {
    Background = 0,
    Scheduled = 1,
    Manual = 2,
}

impl WorkSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
        }
    }

    pub fn max(self, other: Self) -> Self {
        if self >= other {
            self
        } else {
            other
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueStage {
    Queued,
    WaitingWorkSlot,
    WaitingAccount,
    WaitingChrome,
    Launching,
    Running,
    Closing,
}

impl QueueStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::WaitingWorkSlot => "waiting_work_slot",
            Self::WaitingAccount => "waiting_account",
            Self::WaitingChrome => "waiting_chrome",
            Self::Launching => "launching",
            Self::Running => "running",
            Self::Closing => "closing",
        }
    }

    pub fn holds_resources(self) -> bool {
        matches!(self, Self::WaitingChrome | Self::Launching | Self::Running)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DedupeParams {
    pub proxy_id: Option<String>,
    pub auto_relogin: bool,
    pub force: bool,
    pub headless: Option<bool>,
    pub depth: Option<String>,
    pub capture_access_token: bool,
}

impl DedupeParams {
    fn canonical_key(&self) -> String {
        let mut parts = Vec::new();
        if self.auto_relogin {
            parts.push("autoRelogin=true".to_string());
        }
        if self.capture_access_token {
            parts.push("captureAccessToken=true".to_string());
        }
        if let Some(ref d) = self.depth {
            parts.push(format!("depth={d}"));
        }
        if self.force {
            parts.push("force=true".to_string());
        }
        if let Some(h) = self.headless {
            parts.push(format!("headless={h}"));
        }
        if let Some(ref p) = self.proxy_id {
            parts.push(format!("proxyId={p}"));
        }
        parts.join("&")
    }
}

#[derive(Debug, Clone)]
pub struct QueueSubmitRequest {
    pub account_id: String,
    pub work_kind: WorkKind,
    pub dedupe_params: DedupeParams,
    pub source: WorkSource,
    pub operation_kind: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RevalidateVerdict {
    pub ok: bool,
    pub reason: Option<String>,
    pub settles_run: bool,
}

impl RevalidateVerdict {
    pub fn allow() -> Self {
        Self {
            ok: true,
            reason: None,
            settles_run: false,
        }
    }

    pub fn lifecycle_cancel(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
            settles_run: false,
        }
    }

    pub fn failed_precheck(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
            settles_run: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueueSettledEvent {
    pub operation_id: String,
    pub account_id: String,
    pub work_kind: WorkKind,
    pub effective_source: WorkSource,
    pub state: String,
    pub ok: bool,
    pub reason: Option<String>,
    pub settles_run: bool,
    pub history_attempted: bool,
}

#[derive(Debug, Clone)]
pub struct QueueHandlerOutcome {
    pub ok: bool,
    pub state: Option<String>,
    pub message: Option<String>,
    pub result: Option<JsonValue>,
    pub history_attempted: bool,
}

impl QueueHandlerOutcome {
    pub fn succeeded(result: Option<JsonValue>) -> Self {
        Self {
            ok: true,
            state: Some("succeeded".into()),
            message: None,
            result,
            history_attempted: false,
        }
    }
}

pub struct QueueExecutionContext {
    pub operation_id: String,
    pub account_id: String,
    pub work_kind: WorkKind,
    pub dedupe_params: DedupeParams,
    pub cancel: CancellationToken,
    pub slots: Arc<SlotManager>,
    pub browser_runs: Arc<BrowserRunRegistry>,
    queue: Arc<BackgroundQueue>,
}

impl QueueExecutionContext {
    pub fn effective_source(&self) -> WorkSource {
        self.queue
            .entry_effective_source(&self.operation_id)
            .unwrap_or(WorkSource::Manual)
    }

    pub fn set_stage(&self, stage: QueueStage, message: Option<String>) {
        self.queue
            .set_entry_stage(&self.operation_id, stage, message);
    }

    pub fn set_custom_stage(&self, stage: &str, message: Option<String>) {
        self.queue.operations.update(
            &self.operation_id,
            OperationUpdate {
                stage: Some(Some(stage.to_string())),
                message: message.map(Some),
                ..Default::default()
            },
        );
    }

    pub fn attach_browser_run(&self, browser_run_id: &str) {
        self.queue
            .attach_browser_run(&self.operation_id, browser_run_id);
    }

    pub fn mark_history_attempted(&self) {
        self.queue.mark_history_attempted(&self.operation_id);
    }

    pub fn revalidate(&self) -> Result<(), CoreError> {
        self.queue.revalidate_active_entry(&self.operation_id)
    }
}

pub type QueueHandlerFn = Arc<
    dyn Fn(
            QueueExecutionContext,
        ) -> Pin<Box<dyn Future<Output = Result<QueueHandlerOutcome, CoreError>> + Send>>
        + Send
        + Sync,
>;

pub type RevalidateFn =
    Arc<dyn Fn(&str, WorkKind, WorkSource, &DedupeParams) -> RevalidateVerdict + Send + Sync>;
pub type SchedulerRunningFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type SettledFn = Arc<dyn Fn(QueueSettledEvent) + Send + Sync>;

struct QueueEntry {
    operation_id: String,
    account_id: String,
    work_kind: WorkKind,
    dedupe_params: DedupeParams,
    dedupe_key: String,
    effective_source: WorkSource,
    seq: u64,
    stage: QueueStage,
    in_pending: bool,
    awaiting_release: bool,
    terminal: bool,
    history_attempted: bool,
    cancel: CancellationToken,
    browser_run_id: Option<String>,
    scheduler_epoch_at_enqueue: u64,
    admission_failure_settles_run: bool,
}

struct QueueState {
    entries: HashMap<String, QueueEntry>,
    by_key: HashMap<String, String>,
    pending_order: VecDeque<String>,
    seq: u64,
    config_epoch: u64,
    scheduler_epoch: u64,
    draining: bool,
    handlers: HashMap<WorkKind, QueueHandlerFn>,
    revalidate: Option<RevalidateFn>,
    scheduler_running: Option<SchedulerRunningFn>,
    on_settled: Option<SettledFn>,
}

pub struct BackgroundQueue {
    operations: Arc<OperationRegistry>,
    slots: Arc<SlotManager>,
    account_locks: Arc<AccountLockRegistry>,
    browser_runs: Arc<BrowserRunRegistry>,
    events_tx: tokio::sync::broadcast::Sender<CoreEvent>,
    /// 串行化 `submit` 与 `stop_admission`，保证去重键预留与停接单互斥无竞态。
    submit_mu: Mutex<()>,
    state: Mutex<QueueState>,
    active_tx: watch::Sender<usize>,
    listener_cancel: CancellationToken,
}

impl BackgroundQueue {
    pub fn new(
        operations: Arc<OperationRegistry>,
        slots: Arc<SlotManager>,
        account_locks: Arc<AccountLockRegistry>,
        browser_runs: Arc<BrowserRunRegistry>,
        events_tx: tokio::sync::broadcast::Sender<CoreEvent>,
    ) -> Arc<Self> {
        let (active_tx, _) = watch::channel(0usize);
        Arc::new(Self {
            operations,
            slots,
            account_locks,
            browser_runs,
            events_tx,
            submit_mu: Mutex::new(()),
            state: Mutex::new(QueueState {
                entries: HashMap::new(),
                by_key: HashMap::new(),
                pending_order: VecDeque::new(),
                seq: 0,
                config_epoch: 0,
                scheduler_epoch: 0,
                draining: false,
                handlers: HashMap::new(),
                revalidate: None,
                scheduler_running: None,
                on_settled: None,
            }),
            active_tx,
            listener_cancel: CancellationToken::new(),
        })
    }

    /// 启动事件驱动唤醒循环（监听账号锁释放与工作槽释放，无需轮询）。
    pub fn start_event_listeners(self: &Arc<Self>) {
        let mut lock_rx = self.account_locks.subscribe_release();
        let mut work_rx = self.slots.subscribe_work_freed();
        let queue = Arc::clone(self);
        let cancel = self.listener_cancel.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        res = lock_rx.recv() => {
                            match res {
                                Ok(account_id) => {
                                    queue.clear_awaiting_release(&account_id);
                                    queue.pump();
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    queue.clear_all_awaiting_release();
                                    queue.pump();
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        res = work_rx.recv() => {
                            match res {
                                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    queue.pump();
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            });
        }
    }

    pub fn stop_listeners(&self) {
        self.listener_cancel.cancel();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn register_handler(&self, kind: WorkKind, handler: QueueHandlerFn) {
        self.lock_state().handlers.insert(kind, handler);
    }

    pub fn configure_revalidate(&self, f: RevalidateFn) {
        self.lock_state().revalidate = Some(f);
    }

    pub fn configure_scheduler_running(&self, f: SchedulerRunningFn) {
        self.lock_state().scheduler_running = Some(f);
    }

    pub fn configure_on_settled(&self, f: SettledFn) {
        self.lock_state().on_settled = Some(f);
    }

    pub fn bump_config_epoch(self: &Arc<Self>) -> u64 {
        let epoch = {
            let mut st = self.lock_state();
            st.config_epoch += 1;
            st.config_epoch
        };
        self.revalidate_queued();
        epoch
    }

    pub fn bump_scheduler_epoch(self: &Arc<Self>) -> u64 {
        let epoch = {
            let mut st = self.lock_state();
            st.scheduler_epoch += 1;
            st.scheduler_epoch
        };
        self.revalidate_queued();
        epoch
    }

    pub fn stop_admission(&self) {
        let _submit_guard = self
            .submit_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lock_state().draining = true;
    }

    pub fn resume_admission(&self) {
        let _submit_guard = self
            .submit_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lock_state().draining = false;
    }

    pub fn active_count(&self) -> usize {
        *self.active_tx.borrow()
    }

    pub async fn wait_converged(&self, timeout: Duration) -> bool {
        let mut rx = self.active_tx.subscribe();
        if *rx.borrow() == 0 {
            return true;
        }
        let ok = tokio::time::timeout(timeout, rx.wait_for(|&c| c == 0))
            .await
            .is_ok();
        ok
    }

    /// 入队或原子去重提升。
    pub fn submit(self: &Arc<Self>, req: QueueSubmitRequest) -> Result<OperationDto, CoreError> {
        let account_id = req.account_id.trim().to_string();
        if account_id.is_empty() {
            return Err(CoreError::validation("accountId 不能为空"));
        }
        let key = format!(
            "{}\0{}\0{}",
            account_id,
            req.work_kind.as_str(),
            req.dedupe_params.canonical_key()
        );

        enum SubmitAction {
            Existing {
                op_id: String,
                promoted_to: Option<(WorkSource, Option<String>, WorkKind)>,
            },
            CreateNew {
                scheduler_epoch: u64,
                seq: u64,
            },
        }

        let submit_guard = self
            .submit_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let action = {
            let mut st = self.lock_state();
            if st.draining {
                return Err(CoreError::new(
                    codes::AGENT_DRAINING,
                    "队列正在退出，已停止接受新任务",
                    false,
                ));
            }
            if !st.handlers.contains_key(&req.work_kind) {
                return Err(CoreError::internal(format!(
                    "未注册后台队列处理器：{}",
                    req.work_kind.as_str()
                )));
            }
            if let Some(existing_id) = st.by_key.get(&key).cloned() {
                let next_seq = st.seq + 1;
                let mut bumped_seq = false;
                let existing_res = if let Some(entry) = st.entries.get_mut(&existing_id) {
                    if !entry.terminal {
                        let next_source = entry.effective_source.max(req.source);
                        let promoted_to = if next_source != entry.effective_source
                            && entry.stage != QueueStage::Closing
                        {
                            entry.effective_source = next_source;
                            if !entry.stage.holds_resources() {
                                bumped_seq = true;
                                entry.seq = next_seq;
                            }
                            Some((next_source, entry.browser_run_id.clone(), entry.work_kind))
                        } else {
                            None
                        };
                        Some(SubmitAction::Existing {
                            op_id: existing_id,
                            promoted_to,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if bumped_seq {
                    st.seq = next_seq;
                }
                if let Some(found) = existing_res {
                    found
                } else {
                    st.seq += 1;
                    SubmitAction::CreateNew {
                        scheduler_epoch: st.scheduler_epoch,
                        seq: st.seq,
                    }
                }
            } else {
                st.seq += 1;
                SubmitAction::CreateNew {
                    scheduler_epoch: st.scheduler_epoch,
                    seq: st.seq,
                }
            }
        };

        match action {
            SubmitAction::Existing { op_id, promoted_to } => {
                drop(submit_guard);
                if let Some((next_source, run_id_opt, work_kind)) = promoted_to {
                    self.operations.update(
                        &op_id,
                        OperationUpdate {
                            effective_source: Some(Some(next_source.as_str().to_string())),
                            ..Default::default()
                        },
                    );
                    if let Some(run_id) = run_id_opt {
                        self.browser_runs.update_effective_source(
                            &run_id,
                            next_source.as_str(),
                            Some(work_kind.browser_purpose(next_source)),
                        );
                    }
                    self.emit_queue();
                }
                Ok(self
                    .operations
                    .get(&op_id)
                    .ok_or_else(|| CoreError::internal("已有队列任务记录缺失"))?)
            }
            SubmitAction::CreateNew {
                scheduler_epoch,
                seq,
            } => {
                let op_kind = req
                    .operation_kind
                    .unwrap_or_else(|| req.work_kind.default_operation_kind().to_string());
                let op = self.operations.declare(
                    &op_kind,
                    OperationDeclareOptions {
                        id: None,
                        resource_id: Some(account_id.clone()),
                        stage: Some(QueueStage::Queued.as_str().to_string()),
                        message: req.message,
                        progress: None,
                        blocks_update: false,
                        effective_source: Some(req.source.as_str().to_string()),
                    },
                );
                let op_id = op.id.clone();
                {
                    let mut st = self.lock_state();
                    st.entries.insert(
                        op_id.clone(),
                        QueueEntry {
                            operation_id: op_id.clone(),
                            account_id,
                            work_kind: req.work_kind,
                            dedupe_params: req.dedupe_params,
                            dedupe_key: key.clone(),
                            effective_source: req.source,
                            seq,
                            stage: QueueStage::Queued,
                            in_pending: true,
                            awaiting_release: false,
                            terminal: false,
                            history_attempted: false,
                            cancel: CancellationToken::new(),
                            browser_run_id: None,
                            scheduler_epoch_at_enqueue: scheduler_epoch,
                            admission_failure_settles_run: false,
                        },
                    );
                    st.by_key.insert(key, op_id.clone());
                    st.pending_order.push_back(op_id.clone());
                }
                drop(submit_guard);
                self.emit_queue();
                self.pump();
                Ok(self.operations.get(&op_id).unwrap_or(op))
            }
        }
    }

    pub fn cancel_all_queued(self: &Arc<Self>, reason: &str) -> usize {
        let targets: Vec<String> = {
            let st = self.lock_state();
            st.pending_order.iter().cloned().collect()
        };
        let mut count = 0;
        for id in targets {
            if self.cancel_pending_entry(&id, reason, false) {
                count += 1;
            }
        }
        count
    }

    pub fn cancel_queued_by_source(self: &Arc<Self>, source: WorkSource, reason: &str) -> usize {
        let targets: Vec<String> = {
            let st = self.lock_state();
            st.pending_order
                .iter()
                .filter(|id| {
                    st.entries
                        .get(*id)
                        .is_some_and(|e| e.effective_source == source)
                })
                .cloned()
                .collect()
        };
        let mut count = 0;
        for id in targets {
            if self.cancel_pending_entry(&id, reason, false) {
                count += 1;
            }
        }
        count
    }

    pub fn cancel_for_account(self: &Arc<Self>, account_id: &str, reason: &str) -> usize {
        let (pending_ids, active_tokens) = {
            let st = self.lock_state();
            let mut pending = Vec::new();
            let mut active = Vec::new();
            for entry in st.entries.values() {
                if entry.account_id != account_id || entry.terminal {
                    continue;
                }
                if entry.in_pending {
                    pending.push(entry.operation_id.clone());
                } else {
                    active.push(entry.cancel.clone());
                }
            }
            (pending, active)
        };
        let mut count = 0;
        for id in pending_ids {
            if self.cancel_pending_entry(&id, reason, false) {
                count += 1;
            }
        }
        for token in active_tokens {
            token.cancel();
            count += 1;
        }
        count
    }

    pub fn signal_all_active(&self) -> usize {
        let tokens: Vec<CancellationToken> = {
            let st = self.lock_state();
            st.entries
                .values()
                .filter(|e| !e.in_pending && !e.terminal)
                .map(|e| e.cancel.clone())
                .collect()
        };
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    pub fn snapshot(&self) -> QueueSnapshotDto {
        let (queued_total, waiting, running, closing, by_source, by_work_kind) = {
            let st = self.lock_state();
            let mut waiting = QueueWaitingDto::default();
            let mut running = 0u32;
            let mut closing = 0u32;
            let mut by_source: BTreeMap<String, u32> = BTreeMap::new();
            let mut by_work_kind: BTreeMap<String, u32> = BTreeMap::new();
            for entry in st.entries.values() {
                match entry.stage {
                    QueueStage::Queued => waiting.queued += 1,
                    QueueStage::WaitingWorkSlot => waiting.work_slot += 1,
                    QueueStage::WaitingAccount => waiting.account += 1,
                    QueueStage::WaitingChrome => waiting.chrome += 1,
                    QueueStage::Launching | QueueStage::Running => running += 1,
                    QueueStage::Closing => closing += 1,
                }
                *by_source
                    .entry(entry.effective_source.as_str().to_string())
                    .or_insert(0) += 1;
                *by_work_kind
                    .entry(entry.work_kind.as_str().to_string())
                    .or_insert(0) += 1;
            }
            (
                st.pending_order.len() as u32,
                waiting,
                running,
                closing,
                by_source,
                by_work_kind,
            )
        };
        let slot_snap = self.slots.snapshot();
        let active_runs = self.browser_runs.active_count() as u32;
        let by_purpose = self.browser_runs.count_by_purpose();
        QueueSnapshotDto {
            queued_total,
            waiting,
            running,
            closing,
            work_slots: slot_snap.work_slots,
            chrome_slots: crate::dto::SlotUsageDto {
                used: slot_snap.chrome_slots.used.max(active_runs),
                limit: slot_snap.chrome_slots.limit,
            },
            by_source,
            by_work_kind,
            admission_paused: slot_snap.admission_paused,
            browser_runs: QueueBrowserRunsSummaryDto {
                active: active_runs,
                by_purpose,
            },
        }
    }

    pub fn emit_queue(&self) {
        if let Ok(payload) = serde_json::to_value(self.snapshot()) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("queue.changed", payload));
        }
    }

    fn clear_awaiting_release(&self, account_id: &str) {
        let mut st = self.lock_state();
        for entry in st.entries.values_mut() {
            if entry.account_id == account_id {
                entry.awaiting_release = false;
            }
        }
    }

    fn clear_all_awaiting_release(&self) {
        let mut st = self.lock_state();
        for entry in st.entries.values_mut() {
            entry.awaiting_release = false;
        }
    }

    fn entry_effective_source(&self, op_id: &str) -> Option<WorkSource> {
        self.lock_state()
            .entries
            .get(op_id)
            .map(|e| e.effective_source)
    }

    fn set_entry_stage(&self, op_id: &str, stage: QueueStage, message: Option<String>) {
        let changed = {
            let mut st = self.lock_state();
            if let Some(entry) = st.entries.get_mut(op_id) {
                entry.stage = stage;
                true
            } else {
                false
            }
        };
        if changed {
            self.operations.update(
                op_id,
                OperationUpdate {
                    stage: Some(Some(stage.as_str().to_string())),
                    message: message.map(Some),
                    ..Default::default()
                },
            );
            self.emit_queue();
        }
    }

    fn attach_browser_run(&self, op_id: &str, browser_run_id: &str) {
        let mut st = self.lock_state();
        if let Some(entry) = st.entries.get_mut(op_id) {
            entry.browser_run_id = Some(browser_run_id.to_string());
        }
    }

    fn mark_history_attempted(&self, op_id: &str) {
        let mut st = self.lock_state();
        if let Some(entry) = st.entries.get_mut(op_id) {
            entry.history_attempted = true;
        }
    }

    fn check_entry_snapshot(
        &self,
        account_id: &str,
        work_kind: WorkKind,
        effective_source: WorkSource,
        dedupe_params: &DedupeParams,
        scheduler_epoch_at_enqueue: u64,
    ) -> RevalidateVerdict {
        let (cur_sched_epoch, sched_running_fn, revalidate_fn) = {
            let st = self.lock_state();
            (
                st.scheduler_epoch,
                st.scheduler_running.clone(),
                st.revalidate.clone(),
            )
        };
        if effective_source == WorkSource::Scheduled {
            let still_running = sched_running_fn.as_ref().map(|f| f()).unwrap_or(true);
            if scheduler_epoch_at_enqueue != cur_sched_epoch || !still_running {
                return RevalidateVerdict::lifecycle_cancel("调度已停止");
            }
        }
        if let Some(f) = revalidate_fn {
            return f(account_id, work_kind, effective_source, dedupe_params);
        }
        RevalidateVerdict::allow()
    }

    fn revalidate_active_entry(&self, op_id: &str) -> Result<(), CoreError> {
        let info = {
            let st = self.lock_state();
            st.entries.get(op_id).map(|e| {
                (
                    e.account_id.clone(),
                    e.work_kind,
                    e.effective_source,
                    e.dedupe_params.clone(),
                    e.scheduler_epoch_at_enqueue,
                )
            })
        };
        let Some((account_id, work_kind, source, params, epoch)) = info else {
            return Ok(());
        };
        let verdict = self.check_entry_snapshot(&account_id, work_kind, source, &params, epoch);
        if verdict.ok {
            return Ok(());
        }
        let reason = verdict
            .reason
            .unwrap_or_else(|| "任务前置条件已失效".into());
        if verdict.settles_run {
            let mut st = self.lock_state();
            if let Some(entry) = st.entries.get_mut(op_id) {
                entry.admission_failure_settles_run = true;
            }
        }
        Err(CoreError::new(codes::CANCELLED, reason, false))
    }

    fn revalidate_queued(self: &Arc<Self>) {
        let pending_ids: Vec<String> = self.lock_state().pending_order.iter().cloned().collect();
        for id in pending_ids {
            let info = {
                let st = self.lock_state();
                st.entries
                    .get(&id)
                    .filter(|e| e.in_pending && !e.terminal)
                    .map(|e| {
                        (
                            e.account_id.clone(),
                            e.work_kind,
                            e.effective_source,
                            e.dedupe_params.clone(),
                            e.scheduler_epoch_at_enqueue,
                        )
                    })
            };
            let Some((account_id, work_kind, source, params, epoch)) = info else {
                continue;
            };
            let verdict = self.check_entry_snapshot(&account_id, work_kind, source, &params, epoch);
            if !verdict.ok {
                let reason = verdict.reason.unwrap_or_else(|| "任务已取消".into());
                self.cancel_pending_entry(&id, &reason, verdict.settles_run);
            }
        }

        // 等待 Chrome 槽但尚未启动浏览器的任务也要复验
        let waiting_chrome: Vec<(String, String, WorkKind, WorkSource, DedupeParams, u64)> = {
            let st = self.lock_state();
            st.entries
                .values()
                .filter(|e| !e.in_pending && !e.terminal && e.stage == QueueStage::WaitingChrome)
                .map(|e| {
                    (
                        e.operation_id.clone(),
                        e.account_id.clone(),
                        e.work_kind,
                        e.effective_source,
                        e.dedupe_params.clone(),
                        e.scheduler_epoch_at_enqueue,
                    )
                })
                .collect()
        };
        for (op_id, account_id, work_kind, source, params, epoch) in waiting_chrome {
            let verdict = self.check_entry_snapshot(&account_id, work_kind, source, &params, epoch);
            if !verdict.ok {
                let cancel = {
                    let mut st = self.lock_state();
                    if let Some(entry) = st.entries.get_mut(&op_id) {
                        if verdict.settles_run {
                            entry.admission_failure_settles_run = true;
                        }
                        Some(entry.cancel.clone())
                    } else {
                        None
                    }
                };
                if let Some(c) = cancel {
                    c.cancel();
                }
            }
        }
    }

    fn cancel_pending_entry(&self, op_id: &str, reason: &str, settles_run: bool) -> bool {
        let removed = {
            let mut st = self.lock_state();
            let Some(entry) = st.entries.get(op_id) else {
                return false;
            };
            if entry.terminal || !entry.in_pending {
                return false;
            }
            let entry = st.entries.remove(op_id).unwrap();
            if st.by_key.get(&entry.dedupe_key).map(String::as_str) == Some(op_id) {
                st.by_key.remove(&entry.dedupe_key);
            }
            st.pending_order.retain(|id| id != op_id);
            (
                entry.account_id,
                entry.work_kind,
                entry.effective_source,
                entry.history_attempted,
                st.on_settled.clone(),
            )
        };

        let (account_id, work_kind, effective_source, history_attempted, on_settled) = removed;
        self.operations.update(
            op_id,
            OperationUpdate {
                state: Some("cancelled".into()),
                stage: Some(None),
                message: Some(Some(reason.to_string())),
                blocks_update: Some(false),
                ..Default::default()
            },
        );
        self.emit_queue();
        if let Some(cb) = on_settled {
            cb(QueueSettledEvent {
                operation_id: op_id.to_string(),
                account_id,
                work_kind,
                effective_source,
                state: "cancelled".into(),
                ok: false,
                reason: Some(reason.to_string()),
                settles_run,
                history_attempted,
            });
        }
        true
    }

    pub fn pump(self: &Arc<Self>) {
        let candidates: Vec<String> = {
            let mut st = self.lock_state();
            if st.draining {
                return;
            }
            let mut ordered: Vec<(String, WorkSource, u64)> = st
                .pending_order
                .iter()
                .filter_map(|id| {
                    st.entries
                        .get(id)
                        .map(|e| (id.clone(), e.effective_source, e.seq))
                })
                .collect();
            // 固定优先级（Manual > Scheduled > Background），同级按单调 seq FIFO
            ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
            st.pending_order = ordered.iter().map(|(id, _, _)| id.clone()).collect();
            ordered.into_iter().map(|(id, _, _)| id).collect()
        };

        for op_id in candidates {
            if !self.slots.work_slots_available() {
                return;
            }
            let info = {
                let st = self.lock_state();
                if st.draining {
                    return;
                }
                let Some(entry) = st.entries.get(&op_id) else {
                    continue;
                };
                if !entry.in_pending || entry.terminal || entry.awaiting_release {
                    continue;
                }
                (
                    entry.account_id.clone(),
                    entry.work_kind,
                    entry.effective_source,
                    entry.dedupe_params.clone(),
                    entry.scheduler_epoch_at_enqueue,
                )
            };
            let (account_id, work_kind, effective_source, dedupe_params, sched_epoch) = info;
            let verdict = self.check_entry_snapshot(
                &account_id,
                work_kind,
                effective_source,
                &dedupe_params,
                sched_epoch,
            );
            if !verdict.ok {
                let reason = verdict
                    .reason
                    .unwrap_or_else(|| "任务前置条件已失效".into());
                self.cancel_pending_entry(&op_id, &reason, verdict.settles_run);
                continue;
            }

            let Some(work_slot) = self.slots.try_acquire_work_slot() else {
                return;
            };
            self.operations.update(
                &op_id,
                OperationUpdate {
                    stage: Some(Some(QueueStage::WaitingAccount.as_str().to_string())),
                    blocks_update: Some(true),
                    ..Default::default()
                },
            );

            let account_lock = match self.account_locks.try_acquire(&account_id) {
                Ok(guard) => guard,
                Err(_) => {
                    // 拿不到账号锁：立刻归还工作槽并回落 blocks_update，防止长期开窗账号占死全部工作槽。
                    work_slot.release();
                    {
                        let mut st = self.lock_state();
                        if let Some(entry) = st.entries.get_mut(&op_id) {
                            entry.stage = QueueStage::WaitingAccount;
                            entry.awaiting_release = true;
                        }
                    }
                    self.operations.update(
                        &op_id,
                        OperationUpdate {
                            stage: Some(Some(QueueStage::WaitingAccount.as_str().to_string())),
                            blocks_update: Some(false),
                            message: Some(Some("等待账号锁释放".into())),
                            ..Default::default()
                        },
                    );
                    self.emit_queue();
                    // 防竞态：若在我们标记 awaiting_release 的间隙锁刚好释放，重新触发一次检查。
                    if !self.account_locks.is_busy(&account_id)
                        && !self.account_locks.is_held(&account_id)
                    {
                        self.clear_awaiting_release(&account_id);
                    }
                    continue;
                }
            };

            let (handler, cancel) = {
                let mut st = self.lock_state();
                let Some(entry) = st.entries.get_mut(&op_id) else {
                    drop(account_lock);
                    work_slot.release();
                    continue;
                };
                if !entry.in_pending || entry.terminal {
                    drop(account_lock);
                    work_slot.release();
                    continue;
                }
                entry.in_pending = false;
                entry.awaiting_release = false;
                entry.stage = QueueStage::WaitingChrome;
                let cancel = entry.cancel.clone();
                st.pending_order.retain(|id| id != &op_id);
                let handler = st.handlers.get(&work_kind).cloned();
                (handler, cancel)
            };

            let Some(handler) = handler else {
                drop(account_lock);
                work_slot.release();
                continue;
            };

            self.spawn_admitted_execution(
                op_id,
                account_id,
                work_kind,
                dedupe_params,
                cancel,
                work_slot,
                account_lock,
                handler,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_admitted_execution(
        self: &Arc<Self>,
        op_id: String,
        account_id: String,
        work_kind: WorkKind,
        dedupe_params: DedupeParams,
        cancel: CancellationToken,
        work_slot: WorkSlotGuard,
        account_lock: AccountLockGuard,
        handler: QueueHandlerFn,
    ) {
        self.operations.update(
            &op_id,
            OperationUpdate {
                state: Some("running".into()),
                stage: Some(Some(QueueStage::WaitingChrome.as_str().to_string())),
                blocks_update: Some(true),
                ..Default::default()
            },
        );
        self.emit_queue();
        self.active_tx.send_modify(|c| *c = c.saturating_add(1));

        let queue = Arc::clone(self);
        let run_fut = async move {
            let ctx = QueueExecutionContext {
                operation_id: op_id.clone(),
                account_id: account_id.clone(),
                work_kind,
                dedupe_params,
                cancel: cancel.clone(),
                slots: Arc::clone(&queue.slots),
                browser_runs: Arc::clone(&queue.browser_runs),
                queue: Arc::clone(&queue),
            };
            let inner_handle = tokio::spawn(handler(ctx));
            let join_res = inner_handle.await;

            // 先检查是否因 panic/abort 遗留未关闭的 BrowserRun，若有则立即强制收口再释放账号锁与工作槽。
            let attached_run_id = queue
                .lock_state()
                .entries
                .get(&op_id)
                .and_then(|e| e.browser_run_id.clone());
            if join_res.is_err() {
                if let Some(ref run_id) = attached_run_id {
                    let _ = queue.browser_runs.close(run_id, "task-panicked").await;
                }
            }

            // 严格反序释放：BrowserRun(含 ChromeSlot) 已结束 -> 释放账号锁 -> 释放工作槽
            drop(account_lock);
            work_slot.release();

            let (effective_source, history_attempted, admission_settles, on_settled) = {
                let mut st = queue.lock_state();
                let entry = st.entries.remove(&op_id);
                if let Some(ref e) = entry {
                    if st.by_key.get(&e.dedupe_key).map(String::as_str) == Some(op_id.as_str()) {
                        st.by_key.remove(&e.dedupe_key);
                    }
                }
                let src = entry
                    .as_ref()
                    .map(|e| e.effective_source)
                    .unwrap_or(WorkSource::Manual);
                let hist = entry.as_ref().is_some_and(|e| e.history_attempted);
                let settles = entry
                    .as_ref()
                    .is_some_and(|e| e.admission_failure_settles_run);
                (src, hist, settles, st.on_settled.clone())
            };

            let close_failed_reason = attached_run_id
                .as_deref()
                .and_then(|rid| queue.browser_runs.get(rid))
                .filter(|r| r.state == "close_failed")
                .map(|r| {
                    r.close_error
                        .or(r.close_reason)
                        .unwrap_or_else(|| "unknown".into())
                });

            let settled_event = match join_res {
                Ok(Ok(outcome)) => {
                    let final_ok = outcome.ok && close_failed_reason.is_none();
                    let final_state = if close_failed_reason.is_some() {
                        "failed".to_string()
                    } else {
                        outcome.state.unwrap_or_else(|| {
                            if final_ok {
                                "succeeded".into()
                            } else {
                                "failed".into()
                            }
                        })
                    };
                    let final_msg = if let Some(ref cf) = close_failed_reason {
                        Some(format!("Chrome 未能确认回收：{cf}"))
                    } else {
                        outcome.message
                    };
                    queue.operations.update(
                        &op_id,
                        OperationUpdate {
                            state: Some(final_state.clone()),
                            stage: Some(None),
                            message: final_msg.clone().map(Some),
                            progress: if final_state == "succeeded" {
                                Some(Some(1.0))
                            } else {
                                None
                            },
                            result: outcome.result.map(Some),
                            blocks_update: Some(false),
                            ..Default::default()
                        },
                    );
                    QueueSettledEvent {
                        operation_id: op_id.clone(),
                        account_id: account_id.clone(),
                        work_kind,
                        effective_source,
                        state: final_state,
                        ok: final_ok,
                        reason: if final_ok { None } else { final_msg },
                        settles_run: true,
                        history_attempted: history_attempted || outcome.history_attempted,
                    }
                }
                Ok(Err(err)) => {
                    let api_err = ApiError::from(err);
                    let cancelled = (api_err.code == codes::CANCELLED || cancel.is_cancelled())
                        && !admission_settles;
                    let final_state = if cancelled {
                        "cancelled"
                    } else if api_err.code == codes::TIMEOUT {
                        "timed_out"
                    } else {
                        "failed"
                    };
                    let msg = api_err.message.clone();
                    queue.operations.update(
                        &op_id,
                        OperationUpdate {
                            state: Some(final_state.into()),
                            stage: Some(None),
                            message: Some(Some(msg.clone())),
                            error: if cancelled { None } else { Some(Some(api_err)) },
                            result: close_failed_reason.as_ref().map(|cf| {
                                serde_json::from_value(json!({
                                    "close": { "ok": false, "reason": cf }
                                }))
                                .ok()
                            }),
                            blocks_update: Some(false),
                            ..Default::default()
                        },
                    );
                    QueueSettledEvent {
                        operation_id: op_id.clone(),
                        account_id: account_id.clone(),
                        work_kind,
                        effective_source,
                        state: final_state.into(),
                        ok: false,
                        reason: Some(msg),
                        settles_run: !cancelled,
                        history_attempted,
                    }
                }
                Err(join_err) => {
                    let msg = describe_join_error(&join_err);
                    eprintln!("[keeper-core] 后台队列任务 {op_id} 异常退出（JoinError）：{msg}");
                    let api_err = ApiError::internal(msg.clone());
                    queue.operations.update(
                        &op_id,
                        OperationUpdate {
                            state: Some("failed".into()),
                            stage: Some(None),
                            message: Some(Some(msg.clone())),
                            error: Some(Some(api_err)),
                            blocks_update: Some(false),
                            ..Default::default()
                        },
                    );
                    QueueSettledEvent {
                        operation_id: op_id.clone(),
                        account_id: account_id.clone(),
                        work_kind,
                        effective_source,
                        state: "failed".into(),
                        ok: false,
                        reason: Some(msg),
                        settles_run: true,
                        history_attempted,
                    }
                }
            };

            queue.active_tx.send_modify(|c| *c = c.saturating_sub(1));
            queue.emit_queue();
            if let Some(cb) = on_settled {
                cb(settled_event);
            }
            queue.pump();
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(run_fut);
        } else {
            // 无 tokio 运行时上下文的极简降级保护（避免丢失计数）
            self.active_tx.send_modify(|c| *c = c.saturating_sub(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::repository::KeeperRepository;

    fn make_queue() -> (
        Arc<BackgroundQueue>,
        Arc<OperationRegistry>,
        Arc<AccountLockRegistry>,
        Arc<SlotManager>,
    ) {
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("test")).unwrap(),
        ));
        let (tx, _rx) = tokio::sync::broadcast::channel(64);
        let ops = Arc::new(OperationRegistry::new(repo, tx.clone()));
        let locks = Arc::new(AccountLockRegistry::new());
        let runs = Arc::new(BrowserRunRegistry::with_locks(
            tx.clone(),
            Arc::clone(&locks),
        ));
        let slots = Arc::new(SlotManager::new(2, 2, Duration::ZERO));
        let queue = BackgroundQueue::new(
            Arc::clone(&ops),
            Arc::clone(&slots),
            Arc::clone(&locks),
            runs,
            tx,
        );
        queue.start_event_listeners();
        (queue, ops, locks, slots)
    }

    #[tokio::test]
    async fn dedupe_promotes_scheduled_to_manual_and_preserves_single_operation() {
        let (queue, ops, locks, _slots) = make_queue();
        // 先占住账号锁，让任务停留在排队等待态
        let held_guard = locks.try_acquire("acc-1").unwrap();

        queue.register_handler(
            WorkKind::AccountRun,
            Arc::new(|ctx| {
                Box::pin(async move {
                    assert_eq!(ctx.effective_source(), WorkSource::Manual);
                    Ok(QueueHandlerOutcome::succeeded(None))
                })
            }),
        );

        let op1 = queue
            .submit(QueueSubmitRequest {
                account_id: "acc-1".into(),
                work_kind: WorkKind::AccountRun,
                dedupe_params: DedupeParams::default(),
                source: WorkSource::Scheduled,
                operation_kind: None,
                message: Some("定时运行".into()),
            })
            .unwrap();
        assert_eq!(op1.effective_source.as_deref(), Some("scheduled"));

        // 手动再次提交相同 key -> 复用原 Operation 并提升为 manual
        let op2 = queue
            .submit(QueueSubmitRequest {
                account_id: "acc-1".into(),
                work_kind: WorkKind::AccountRun,
                dedupe_params: DedupeParams::default(),
                source: WorkSource::Manual,
                operation_kind: None,
                message: Some("手动运行".into()),
            })
            .unwrap();
        assert_eq!(op1.id, op2.id);
        assert_eq!(op2.effective_source.as_deref(), Some("manual"));

        // 释放账号锁 -> 事件驱动自动唤醒并执行
        drop(held_guard);
        let settled = tokio::time::timeout(Duration::from_secs(3), ops.wait_for_terminal(&op1.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.state, "succeeded");
        assert!(queue.wait_converged(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn queue_handler_panic_auto_recovers_operation_and_releases_slots_and_locks() {
        let (queue, ops, locks, slots) = make_queue();

        queue.register_handler(
            WorkKind::StatusCheck,
            Arc::new(|_ctx| {
                Box::pin(async move {
                    panic!("simulated queue handler panic");
                })
            }),
        );

        let op = queue
            .submit(QueueSubmitRequest {
                account_id: "acc-panic".into(),
                work_kind: WorkKind::StatusCheck,
                dedupe_params: DedupeParams::default(),
                source: WorkSource::Manual,
                operation_kind: None,
                message: None,
            })
            .unwrap();

        let settled = tokio::time::timeout(Duration::from_secs(3), ops.wait_for_terminal(&op.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.state, "failed");
        assert!(!settled.blocks_update);
        assert!(queue.wait_converged(Duration::from_secs(1)).await);
        assert!(!locks.is_busy("acc-panic"), "panic 后账号锁必须已自动释放");
        assert_eq!(
            slots.snapshot().work_slots.used,
            0,
            "panic 后工作槽必须归零"
        );
    }

    #[tokio::test]
    async fn waiting_for_busy_account_releases_work_slot_immediately() {
        let (queue, ops, locks, slots) = make_queue();
        locks.mark_held("acc-held", "长期开窗中");

        queue.register_handler(
            WorkKind::StatusCheck,
            Arc::new(|_ctx| Box::pin(async move { Ok(QueueHandlerOutcome::succeeded(None)) })),
        );

        let op_held = queue
            .submit(QueueSubmitRequest {
                account_id: "acc-held".into(),
                work_kind: WorkKind::StatusCheck,
                dedupe_params: DedupeParams::default(),
                source: WorkSource::Background,
                operation_kind: None,
                message: None,
            })
            .unwrap();
        assert_eq!(slots.snapshot().work_slots.used, 0);
        assert!(!ops.get(&op_held.id).unwrap().blocks_update);

        // 其他空闲账号不受阻塞，能正常取得工作槽并执行
        let op_free = queue
            .submit(QueueSubmitRequest {
                account_id: "acc-free".into(),
                work_kind: WorkKind::StatusCheck,
                dedupe_params: DedupeParams::default(),
                source: WorkSource::Manual,
                operation_kind: None,
                message: None,
            })
            .unwrap();
        let settled_free =
            tokio::time::timeout(Duration::from_secs(3), ops.wait_for_terminal(&op_free.id))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(settled_free.state, "succeeded");

        // 释放 held 后自动唤醒 acc-held
        locks.release_held("acc-held");
        let settled_held =
            tokio::time::timeout(Duration::from_secs(3), ops.wait_for_terminal(&op_held.id))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(settled_held.state, "succeeded");
    }

    #[tokio::test]
    async fn concurrent_identical_submits_share_single_operation_and_stop_admission_blocks_inserts()
    {
        let (queue, _ops, locks, _slots) = make_queue();
        locks.mark_held("acc-race", "busy-during-race");

        queue.register_handler(
            WorkKind::AccountRun,
            Arc::new(|_ctx| Box::pin(async move { Ok(QueueHandlerOutcome::succeeded(None)) })),
        );

        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let q = Arc::clone(&queue);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                q.submit(QueueSubmitRequest {
                    account_id: "acc-race".into(),
                    work_kind: WorkKind::AccountRun,
                    dedupe_params: DedupeParams::default(),
                    source: WorkSource::Manual,
                    operation_kind: Some("account-run".into()),
                    message: Some("并发去重测试".into()),
                })
                .unwrap()
                .id
            }));
        }
        let ids: std::collections::HashSet<String> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            ids.len(),
            1,
            "同键 8 路并发提交必须原子复用同一个 Operation ID，实际：{ids:?}"
        );

        queue.stop_admission();
        queue.cancel_all_queued("drain");
        let err = queue
            .submit(QueueSubmitRequest {
                account_id: "acc-after-stop".into(),
                work_kind: WorkKind::AccountRun,
                dedupe_params: DedupeParams::default(),
                source: WorkSource::Manual,
                operation_kind: None,
                message: None,
            })
            .unwrap_err();
        assert_eq!(err.code, codes::AGENT_DRAINING);
        locks.release_held("acc-race");
    }
}
