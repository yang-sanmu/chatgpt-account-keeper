//! 持久化 Operation 注册表与 `JoinError` 自动收口监督器（对齐 `src/application/operations.js` 与架构 §2.5）。
//!
//! 关键不变量：
//! 1. 所有异步后台任务通过 [`OperationRegistry::spawn_tracked`] 启动，内部 `tokio::spawn` 被外层监督器观测 `JoinHandle`；
//!    收到 `JoinError`（panic / cancel）时自动将对应 `Operation` 收口为 `failed`（`blocks_update = false`），落库并推送 `operation.changed`，绝不遗留悬挂运行态；
//! 2. 退出前先等活跃任务收敛，再 `flush()` 收口残留非终态并 `seal()` 锁死写入口，最后才允许 SQLite `checkpoint_truncate`。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, oneshot, watch};
use uuid::Uuid;

use crate::dto::{JsonValue, OperationDto};
use crate::error::{codes, ApiError, CoreError};
use crate::events::CoreEvent;
use crate::storage::repository::{now_iso, KeeperRepository};

const MAX_TERMINAL_IN_MEMORY: usize = 200;
const RETENTION_SECS: u64 = 30 * 60;

pub fn is_terminal_state(state: &str) -> bool {
    matches!(state, "succeeded" | "failed" | "timed_out" | "cancelled")
}

#[derive(Debug, Default, Clone)]
pub struct OperationUpdate {
    pub state: Option<String>,
    pub stage: Option<Option<String>>,
    pub message: Option<Option<String>>,
    pub progress: Option<Option<f64>>,
    pub blocks_update: Option<bool>,
    pub result: Option<Option<JsonValue>>,
    pub error: Option<Option<ApiError>>,
    pub effective_source: Option<Option<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct OperationDeclareOptions {
    pub id: Option<String>,
    pub resource_id: Option<String>,
    pub stage: Option<String>,
    pub message: Option<String>,
    pub progress: Option<f64>,
    pub blocks_update: bool,
    pub effective_source: Option<String>,
}

/// 异步任务的业务收口结果。
#[derive(Debug, Clone)]
pub struct TrackedOutcome {
    pub state: Option<String>,
    pub stage: Option<Option<String>>,
    pub message: Option<String>,
    pub progress: Option<f64>,
    pub result: Option<JsonValue>,
}

impl TrackedOutcome {
    pub fn succeeded(result: Option<JsonValue>) -> Self {
        Self {
            state: Some("succeeded".into()),
            stage: Some(None),
            message: None,
            progress: Some(1.0),
            result,
        }
    }

    pub fn succeeded_with_message(result: Option<JsonValue>, message: impl Into<String>) -> Self {
        Self {
            state: Some("succeeded".into()),
            stage: Some(None),
            message: Some(message.into()),
            progress: Some(1.0),
            result,
        }
    }
}

/// 提供给 `spawn_tracked` 业务体的操作更新句柄。
#[derive(Clone)]
pub struct OperationHandle {
    id: String,
    registry: Arc<OperationRegistry>,
}

impl OperationHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn update(&self, patch: OperationUpdate) -> Option<OperationDto> {
        self.registry.update(&self.id, patch)
    }

    pub fn set_progress(
        &self,
        stage: Option<String>,
        message: Option<String>,
        progress: Option<f64>,
    ) {
        self.registry.update(
            &self.id,
            OperationUpdate {
                stage: stage.map(Some),
                message: message.map(Some),
                progress: progress.map(Some),
                ..Default::default()
            },
        );
    }
}

struct ActiveTaskGuard {
    tx: watch::Sender<usize>,
}

impl ActiveTaskGuard {
    fn acquire(tx: &watch::Sender<usize>) -> Self {
        tx.send_modify(|count| *count = count.saturating_add(1));
        Self { tx: tx.clone() }
    }
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        self.tx
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

struct RegistryInner {
    operations: HashMap<String, OperationDto>,
    finished_at_mono: HashMap<String, Instant>,
    waiters: HashMap<String, Vec<oneshot::Sender<OperationDto>>>,
    draining: bool,
    sealed: bool,
    persist_failures: usize,
    seal_violations: usize,
}

pub struct OperationRegistry {
    repo: Arc<Mutex<KeeperRepository>>,
    events_tx: broadcast::Sender<CoreEvent>,
    inner: Mutex<RegistryInner>,
    active_tasks_tx: watch::Sender<usize>,
}

impl OperationRegistry {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        events_tx: broadcast::Sender<CoreEvent>,
    ) -> Self {
        let (active_tasks_tx, _) = watch::channel(0usize);
        Self {
            repo,
            events_tx,
            inner: Mutex::new(RegistryInner {
                operations: HashMap::new(),
                finished_at_mono: HashMap::new(),
                waiters: HashMap::new(),
                draining: false,
                sealed: false,
                persist_failures: 0,
                seal_violations: 0,
            }),
            active_tasks_tx,
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 启动期恢复历史任务并将上次残留的非终态任务收口为 `cancelled`。
    pub fn restore(&self) -> usize {
        let restored = {
            let Ok(repo) = self.repo.lock() else {
                return 0;
            };
            let _ = repo.cancel_unfinished_operations("应用重启，任务已中断");
            repo.list_operations(MAX_TERMINAL_IN_MEMORY, true)
                .unwrap_or_default()
        };
        let mut inner = self.lock_inner();
        let mut count = 0;
        for op in restored {
            if inner.operations.contains_key(&op.id) {
                continue;
            }
            if is_terminal_state(&op.state) {
                inner.finished_at_mono.insert(op.id.clone(), Instant::now());
            }
            inner.operations.insert(op.id.clone(), op);
            count += 1;
        }
        count
    }

    pub fn is_sealed(&self) -> bool {
        self.lock_inner().sealed
    }

    pub fn stop_admission(&self) {
        self.lock_inner().draining = true;
    }

    pub fn resume_admission(&self) {
        self.lock_inner().draining = false;
    }

    pub fn seal_violations(&self) -> usize {
        self.lock_inner().seal_violations
    }

    pub fn persist_failures(&self) -> usize {
        self.lock_inner().persist_failures
    }

    pub fn active_task_count(&self) -> usize {
        *self.active_tasks_tx.borrow()
    }

    /// 等待所有通过 `spawn_tracked` 启动的后台任务结束（带超时上限）。
    pub async fn wait_active_tasks(&self, timeout: Duration) -> bool {
        let mut rx = self.active_tasks_tx.subscribe();
        if *rx.borrow() == 0 {
            return true;
        }
        let ok = tokio::time::timeout(timeout, rx.wait_for(|&count| count == 0))
            .await
            .is_ok();
        ok
    }

    fn persist_operation(&self, op: &OperationDto) {
        {
            let mut inner = self.lock_inner();
            if inner.sealed {
                inner.seal_violations += 1;
                eprintln!(
                    "[keeper-core] Operation {} 在 seal 之后尝试写入（invariant violation）",
                    op.id
                );
                return;
            }
        }
        let result = self
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))
            .and_then(|repo| repo.save_operation(op));
        if let Err(err) = result {
            let mut inner = self.lock_inner();
            inner.persist_failures += 1;
            eprintln!("[keeper-core] Operation {} 持久化失败：{err}", op.id);
        }
    }

    fn emit(&self, op: &OperationDto) {
        if let Ok(payload) = serde_json::to_value(op) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("operation.changed", payload));
        }
    }

    /// 登记一条 `state = "queued"` 的 Operation（供后台队列使用，不自动拉起任务）。
    pub fn declare(&self, kind: &str, options: OperationDeclareOptions) -> OperationDto {
        let now = now_iso();
        let op = OperationDto {
            id: options
                .id
                .unwrap_or_else(|| format!("op_{}", Uuid::new_v4().simple())),
            kind: kind.to_string(),
            resource_id: options.resource_id,
            state: "queued".into(),
            stage: options.stage,
            message: options.message,
            progress: options.progress,
            blocks_update: options.blocks_update,
            started_at: now.clone(),
            updated_at: now,
            finished_at: None,
            result: None,
            error: None,
            effective_source: options.effective_source,
        };
        {
            let mut inner = self.lock_inner();
            inner.operations.insert(op.id.clone(), op.clone());
        }
        self.persist_operation(&op);
        self.emit(&op);
        op
    }

    /// 原子准入校验 + 声明一条运行中 Operation 并在 `JoinError` 监督器保护下拉起后台 `tokio::spawn` 任务。
    ///
    /// 与 [`OperationRegistry::stop_admission`] 共用 `inner` 互斥锁：
    /// - 若已进入排空或封口，立即返回 `AGENT_DRAINING`，不写数据库、不拉起任务；
    /// - 否则在释放锁前即完成 `Operation` 登记与 `ActiveTaskGuard` 计数加一，确保 `wait_active_tasks` 与 `blockers` 必能观测到该任务。
    pub fn try_spawn_tracked<F, Fut>(
        self: &Arc<Self>,
        kind: &str,
        options: OperationDeclareOptions,
        work: F,
    ) -> Result<OperationDto, CoreError>
    where
        F: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TrackedOutcome, CoreError>> + Send + 'static,
    {
        let now = now_iso();
        let op = OperationDto {
            id: options
                .id
                .unwrap_or_else(|| format!("op_{}", Uuid::new_v4().simple())),
            kind: kind.to_string(),
            resource_id: options.resource_id,
            state: "running".into(),
            stage: options.stage,
            message: options.message,
            progress: options.progress,
            blocks_update: options.blocks_update,
            started_at: now.clone(),
            updated_at: now,
            finished_at: None,
            result: None,
            error: None,
            effective_source: options.effective_source,
        };
        let task_guard = {
            let mut inner = self.lock_inner();
            if inner.draining || inner.sealed {
                return Err(CoreError::new(
                    codes::AGENT_DRAINING,
                    "核心正在排空准备更新或退出，暂时拒绝写入",
                    false,
                ));
            }
            inner.operations.insert(op.id.clone(), op.clone());
            ActiveTaskGuard::acquire(&self.active_tasks_tx)
        };
        self.persist_operation(&op);
        self.emit(&op);
        self.spawn_supervisor(op.id.clone(), task_guard, work);
        Ok(op)
    }

    /// 声明一条运行中 Operation 并在 `JoinError` 监督器保护下拉起后台 `tokio::spawn` 任务。
    ///
    /// 若任务内部发生 panic 或被异常中止，`JoinHandle` 返回 `Err(JoinError)`，监督器会捕获并自动收口
    /// 对应 Operation（`state = "failed"`, `blocks_update = false`），绝不遗留悬挂运行态。
    pub fn spawn_tracked<F, Fut>(
        self: &Arc<Self>,
        kind: &str,
        options: OperationDeclareOptions,
        work: F,
    ) -> OperationDto
    where
        F: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TrackedOutcome, CoreError>> + Send + 'static,
    {
        let mut op = self.declare(kind, options);
        if let Some(running) = self.update(
            &op.id,
            OperationUpdate {
                state: Some("running".into()),
                ..Default::default()
            },
        ) {
            op = running;
        }
        let task_guard = ActiveTaskGuard::acquire(&self.active_tasks_tx);
        self.spawn_supervisor(op.id.clone(), task_guard, work);
        op
    }

    fn spawn_supervisor<F, Fut>(
        self: &Arc<Self>,
        op_id: String,
        task_guard: ActiveTaskGuard,
        work: F,
    ) where
        F: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TrackedOutcome, CoreError>> + Send + 'static,
    {
        let reg = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = task_guard;
            let handle_ctx = OperationHandle {
                id: op_id.clone(),
                registry: Arc::clone(&reg),
            };
            let inner_handle = tokio::spawn(work(handle_ctx));
            match inner_handle.await {
                Ok(Ok(outcome)) => {
                    let final_state = outcome.state.unwrap_or_else(|| "succeeded".into());
                    let is_cancelled = final_state == "cancelled";
                    let progress = outcome
                        .progress
                        .or(if is_cancelled { None } else { Some(1.0) });
                    reg.update(
                        &op_id,
                        OperationUpdate {
                            state: Some(final_state),
                            stage: outcome.stage.or(Some(None)),
                            message: outcome.message.map(Some),
                            progress: progress.map(Some),
                            result: Some(outcome.result),
                            blocks_update: Some(false),
                            ..Default::default()
                        },
                    );
                }
                Ok(Err(err)) => {
                    let api_err = ApiError::from(err);
                    let final_state = if api_err.code == codes::TIMEOUT {
                        "timed_out"
                    } else if api_err.code == codes::CANCELLED {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    reg.update(
                        &op_id,
                        OperationUpdate {
                            state: Some(final_state.into()),
                            stage: Some(None),
                            message: Some(Some(api_err.message.clone())),
                            error: if final_state == "cancelled" {
                                None
                            } else {
                                Some(Some(api_err))
                            },
                            blocks_update: Some(false),
                            ..Default::default()
                        },
                    );
                }
                Err(join_err) => {
                    let reason = describe_join_error(&join_err);
                    eprintln!("[keeper-core] 后台任务 {op_id} 异常退出（JoinError）：{reason}");
                    let api_err = ApiError::internal(reason.clone());
                    reg.update(
                        &op_id,
                        OperationUpdate {
                            state: Some("failed".into()),
                            stage: Some(None),
                            message: Some(Some(reason)),
                            error: Some(Some(api_err)),
                            blocks_update: Some(false),
                            ..Default::default()
                        },
                    );
                }
            }
        });
    }

    pub fn update(&self, id: &str, patch: OperationUpdate) -> Option<OperationDto> {
        let (updated, waiters_to_wake, should_prune) = {
            let mut inner = self.lock_inner();
            let op = inner.operations.get_mut(id)?;
            if is_terminal_state(&op.state) {
                return Some(op.clone());
            }
            if let Some(state) = patch.state {
                op.state = state;
            }
            if let Some(stage) = patch.stage {
                op.stage = stage;
            }
            if let Some(message) = patch.message {
                op.message = message;
            }
            if let Some(progress) = patch.progress {
                op.progress = progress;
            }
            if let Some(blocks) = patch.blocks_update {
                op.blocks_update = blocks;
            }
            if let Some(result) = patch.result {
                op.result = result;
            }
            if let Some(error) = patch.error {
                op.error = error;
            }
            if let Some(source) = patch.effective_source {
                op.effective_source = source;
            }
            let now = now_iso();
            op.updated_at = now.clone();
            let terminal = is_terminal_state(&op.state);
            if terminal {
                op.finished_at = Some(now);
                op.blocks_update = false;
            }
            let snapshot = op.clone();
            let waiters = if terminal {
                inner
                    .finished_at_mono
                    .insert(id.to_string(), Instant::now());
                inner.waiters.remove(id).unwrap_or_default()
            } else {
                Vec::new()
            };
            (snapshot, waiters, terminal)
        };

        self.persist_operation(&updated);
        self.emit(&updated);
        for tx in waiters_to_wake {
            let _ = tx.send(updated.clone());
        }
        if should_prune {
            self.prune();
        }
        Some(updated)
    }

    pub fn get(&self, id: &str) -> Option<OperationDto> {
        if let Some(op) = self.lock_inner().operations.get(id).cloned() {
            return Some(op);
        }
        self.repo
            .lock()
            .ok()
            .and_then(|repo| repo.get_operation(id).ok().flatten())
    }

    pub fn list_active(&self) -> Vec<OperationDto> {
        let inner = self.lock_inner();
        let mut active: Vec<OperationDto> = inner
            .operations
            .values()
            .filter(|op| !is_terminal_state(&op.state))
            .cloned()
            .collect();
        active.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        active
    }

    pub fn list(&self, limit: u32, include_terminal: bool) -> Vec<OperationDto> {
        let clamped = limit.clamp(1, 500) as usize;
        let mut merged: HashMap<String, OperationDto> = HashMap::new();
        if include_terminal {
            if let Ok(repo) = self.repo.lock() {
                if let Ok(stored) = repo.list_operations(clamped, true) {
                    for op in stored {
                        merged.insert(op.id.clone(), op);
                    }
                }
            }
        }
        {
            let inner = self.lock_inner();
            for op in inner.operations.values() {
                if include_terminal || !is_terminal_state(&op.state) {
                    merged.insert(op.id.clone(), op.clone());
                }
            }
        }
        let mut items: Vec<OperationDto> = merged.into_values().collect();
        items.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        items.truncate(clamped);
        items
    }

    pub fn list_bootstrap(&self) -> (Vec<OperationDto>, Vec<OperationDto>) {
        let active = self.list_active();
        let mut merged: HashMap<String, OperationDto> = HashMap::new();
        if let Ok(repo) = self.repo.lock() {
            if let Ok((stored_all, _)) = repo.list_bootstrap_operations() {
                for op in stored_all {
                    merged.insert(op.id.clone(), op);
                }
            }
        }
        {
            let inner = self.lock_inner();
            for op in inner.operations.values() {
                merged.insert(op.id.clone(), op.clone());
            }
        }
        let mut all: Vec<OperationDto> = merged.into_values().collect();
        all.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        (all, active)
    }

    pub async fn wait_for_terminal(&self, id: &str) -> Option<OperationDto> {
        let rx_opt = {
            let mut inner = self.lock_inner();
            if let Some(op) = inner.operations.get(id) {
                if is_terminal_state(&op.state) {
                    return Some(op.clone());
                }
                let (tx, rx) = oneshot::channel();
                inner.waiters.entry(id.to_string()).or_default().push(tx);
                Some(rx)
            } else {
                None
            }
        };
        match rx_opt {
            Some(rx) => rx.await.ok(),
            None => self.get(id),
        }
    }

    /// 关闭期：把全部非终态任务转为 `cancelled` 并落库。
    pub fn flush(&self, message: &str) -> usize {
        let ids: Vec<String> = self
            .lock_inner()
            .operations
            .values()
            .filter(|op| !is_terminal_state(&op.state))
            .map(|op| op.id.clone())
            .collect();
        let mut flushed = 0;
        for id in ids {
            if self
                .update(
                    &id,
                    OperationUpdate {
                        state: Some("cancelled".into()),
                        stage: Some(None),
                        message: Some(Some(message.to_string())),
                        blocks_update: Some(false),
                        ..Default::default()
                    },
                )
                .is_some()
            {
                flushed += 1;
            }
        }
        flushed
    }

    /// 锁死持久化写入口（须严格早于 SQLite checkpoint/close）。
    pub fn seal(&self) {
        self.lock_inner().sealed = true;
    }

    fn prune(&self) {
        let cutoff = Instant::now()
            .checked_sub(Duration::from_secs(RETENTION_SECS))
            .unwrap_or_else(Instant::now);
        {
            let mut inner = self.lock_inner();
            let mut protected = HashSet::new();
            // 保留每个账号最新一条 account-run 实际结果与最新各批量检查结果
            let mut latest_runs: HashMap<String, (String, String)> = HashMap::new();
            let mut latest_checks: HashMap<String, (String, String)> = HashMap::new();
            for op in inner.operations.values() {
                if op.kind == "account-run"
                    && matches!(op.state.as_str(), "succeeded" | "failed" | "timed_out")
                {
                    if let (Some(res_id), Some(fin)) = (&op.resource_id, &op.finished_at) {
                        let replace = latest_runs
                            .get(res_id)
                            .map(|(_, prev)| fin >= prev)
                            .unwrap_or(true);
                        if replace {
                            latest_runs.insert(res_id.clone(), (op.id.clone(), fin.clone()));
                        }
                    }
                }
                if matches!(
                    op.kind.as_str(),
                    "account-plan-check"
                        | "account-promo-check"
                        | "account-inspection"
                        | "account-relogin"
                ) {
                    let replace = latest_checks
                        .get(&op.kind)
                        .map(|(_, prev)| op.started_at >= *prev)
                        .unwrap_or(true);
                    if replace {
                        latest_checks
                            .insert(op.kind.clone(), (op.id.clone(), op.started_at.clone()));
                    }
                }
            }
            for (id, _) in latest_runs.into_values().chain(latest_checks.into_values()) {
                protected.insert(id);
            }

            let mut terminal: Vec<(String, Instant)> = inner
                .operations
                .values()
                .filter(|op| is_terminal_state(&op.state) && !protected.contains(&op.id))
                .map(|op| {
                    let at = inner
                        .finished_at_mono
                        .get(&op.id)
                        .copied()
                        .unwrap_or_else(Instant::now);
                    (op.id.clone(), at)
                })
                .collect();
            terminal.sort_by_key(|(_, at)| *at);

            let mut remaining = Vec::new();
            for (id, at) in terminal {
                if at <= cutoff {
                    inner.operations.remove(&id);
                    inner.finished_at_mono.remove(&id);
                } else {
                    remaining.push(id);
                }
            }
            while remaining.len() > MAX_TERMINAL_IN_MEMORY {
                let oldest = remaining.remove(0);
                inner.operations.remove(&oldest);
                inner.finished_at_mono.remove(&oldest);
            }
        }
        if !self.is_sealed() {
            if let Ok(repo) = self.repo.lock() {
                let _ = repo.prune_operations(MAX_TERMINAL_IN_MEMORY);
            }
        }
    }
}

pub fn describe_join_error(err: &tokio::task::JoinError) -> String {
    if err.is_panic() {
        format!("后台任务发生内部异常（panic）：{err}")
    } else if err.is_cancelled() {
        "后台任务被强制中止".to_string()
    } else {
        format!("后台任务异常终止：{err}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panicking_tracked_task_auto_closes_operation_via_join_error() {
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("test")).unwrap(),
        ));
        let (tx, _rx) = broadcast::channel(32);
        let ops = Arc::new(OperationRegistry::new(Arc::clone(&repo), tx));

        let started = ops.spawn_tracked(
            "profile-scan",
            OperationDeclareOptions {
                blocks_update: true,
                message: Some("扫描中".into()),
                ..Default::default()
            },
            |_handle| async move {
                panic!("simulated worker crash");
            },
        );

        let settled =
            tokio::time::timeout(Duration::from_secs(3), ops.wait_for_terminal(&started.id))
                .await
                .expect("panic 任务必须在超时前收口")
                .unwrap();
        assert_eq!(settled.state, "failed");
        assert!(!settled.blocks_update);
        assert!(settled
            .message
            .as_deref()
            .unwrap_or("")
            .contains("simulated worker crash"));
        assert!(ops.list_active().is_empty());
        assert!(ops.wait_active_tasks(Duration::from_secs(1)).await);

        // 确认持久化记录也已同步为 failed
        let persisted = repo
            .lock()
            .unwrap()
            .get_operation(&started.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.state, "failed");
        assert!(!persisted.blocks_update);
    }

    #[test]
    fn flush_and_seal_prevent_post_seal_writes() {
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("test")).unwrap(),
        ));
        let (tx, _rx) = broadcast::channel(32);
        let ops = OperationRegistry::new(repo, tx);

        let op = ops.declare(
            "account-run",
            OperationDeclareOptions {
                resource_id: Some("acc-1".into()),
                blocks_update: true,
                ..Default::default()
            },
        );
        assert_eq!(ops.flush("应用关闭，任务已中断"), 1);
        let flushed = ops.get(&op.id).unwrap();
        assert_eq!(flushed.state, "cancelled");
        assert!(!flushed.blocks_update);

        ops.seal();
        assert!(ops.is_sealed());
        let _ = ops.declare("profile-scan", OperationDeclareOptions::default());
        assert_eq!(ops.seal_violations(), 1);
    }
}
