//! 调度器与单一 next-due 时钟（对齐 `src/scheduleClock.js`、`src/scheduler.js` 与 `src/agent/composition.js`）。
//!
//! 关键不变量：
//! - 无论管理多少启用账号，全程仅维护一个 `ScheduleClock` 定时器任务（按最早到期时间 `sleep_until` + `Notify` 唤醒），零轮询；
//! - 逾期恢复按持久化 `next_at` 升序为每个逾期账号最多安排 1 次补跑，由队列槽位与错峰启动自然消化，不连续追赶多个历史周期；
//! - 下一次运行时间仅在队列任务终态时计算并原子落盘（`note_completed` / `note_scheduled`），绝不在入队时提前滚动。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::sync::{broadcast, Notify};
use tokio::task::JoinHandle;

use crate::dto::{
    CoreSchedulerStateDto, JsonValue, SchedulerAccountSummaryDto, SchedulerActionResultDto,
};
use crate::events::CoreEvent;
use crate::runtime::queue::{
    BackgroundQueue, DedupeParams, QueueSettledEvent, QueueSubmitRequest, WorkKind, WorkSource,
};
use crate::storage::repository::KeeperRepository;

pub type DueCallback = Arc<dyn Fn(String) + Send + Sync>;

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn format_epoch_ms_iso(epoch_ms: i64) -> String {
    let nanos = (epoch_ms as i128) * 1_000_000;
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
        .unwrap_or_else(crate::storage::repository::now_iso)
}

pub fn parse_iso_epoch_ms(iso: &str) -> Option<i64> {
    let dt = OffsetDateTime::parse(iso.trim(), &Rfc3339).ok()?;
    Some((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

pub type DueScheduleList = Vec<(String, i64)>;

/// 逾期恢复规划：按原始 `next_at` 升序拆分为逾期列表（每账号最多补跑一次）与未来列表。
pub fn plan_overdue_recovery(
    persisted_accounts: &BTreeMap<String, SchedulerAccountSummaryDto>,
    now_ms: i64,
) -> (DueScheduleList, DueScheduleList) {
    let mut overdue = Vec::new();
    let mut future = Vec::new();
    for (account_id, summary) in persisted_accounts {
        let Some(parsed) = summary.next_at.as_deref().and_then(parse_iso_epoch_ms) else {
            continue;
        };
        if parsed <= now_ms {
            overdue.push((account_id.clone(), parsed));
        } else {
            future.push((account_id.clone(), parsed));
        }
    }
    overdue.sort_by_key(|(_, ts)| *ts);
    future.sort_by_key(|(_, ts)| *ts);
    (overdue, future)
}

struct ClockState {
    due: HashMap<String, i64>,
    running: bool,
    generation: u64,
    task: Option<JoinHandle<()>>,
}

/// 单一 next-due 定时器，按最早到期时刻睡眠并有序触发到期回调。
pub struct ScheduleClock {
    state: Arc<Mutex<ClockState>>,
    notify: Arc<Notify>,
    on_due: Mutex<Option<DueCallback>>,
}

impl Default for ScheduleClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleClock {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ClockState {
                due: HashMap::new(),
                running: false,
                generation: 0,
                task: None,
            })),
            notify: Arc::new(Notify::new()),
            on_due: Mutex::new(None),
        }
    }

    pub fn set_on_due(&self, cb: DueCallback) {
        let mut guard = self
            .on_due
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(cb);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ClockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.lock_state().running
    }

    pub fn schedule(&self, account_id: &str, due_at_ms: i64) {
        {
            let mut st = self.lock_state();
            st.due.insert(account_id.to_string(), due_at_ms);
        }
        self.notify.notify_one();
    }

    pub fn unschedule(&self, account_id: &str) {
        let removed = {
            let mut st = self.lock_state();
            st.due.remove(account_id).is_some()
        };
        if removed {
            self.notify.notify_one();
        }
    }

    pub fn retain_only(&self, keep: &HashSet<String>) -> Vec<String> {
        let removed = {
            let mut st = self.lock_state();
            let to_remove: Vec<String> = st
                .due
                .keys()
                .filter(|id| !keep.contains(*id))
                .cloned()
                .collect();
            for id in &to_remove {
                st.due.remove(id);
            }
            to_remove
        };
        if !removed.is_empty() {
            self.notify.notify_one();
        }
        removed
    }

    pub fn due_at(&self, account_id: &str) -> Option<i64> {
        self.lock_state().due.get(account_id).copied()
    }

    pub fn ordered_due(&self) -> Vec<(String, i64)> {
        let st = self.lock_state();
        let mut entries: Vec<(String, i64)> = st.due.iter().map(|(k, v)| (k.clone(), *v)).collect();
        entries.sort_by_key(|(_, ts)| *ts);
        entries
    }

    /// 启动调度时钟；仅在成功获取 Tokio 运行时并派发事件循环后返回 `true`。
    pub fn start(self: &Arc<Self>) -> bool {
        let generation = {
            let mut st = self.lock_state();
            if st.running {
                return true;
            }
            st.running = true;
            st.generation += 1;
            st.generation
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            let mut st = self.lock_state();
            if st.generation == generation {
                st.running = false;
                st.generation += 1;
            }
            return false;
        };
        let clock = Arc::clone(self);
        let task = handle.spawn(async move {
            clock.run_loop(generation).await;
        });
        {
            let mut st = self.lock_state();
            if st.running && st.generation == generation {
                st.task = Some(task);
            } else {
                task.abort();
                return false;
            }
        }
        self.notify.notify_one();
        true
    }

    pub fn stop(&self) {
        let task = {
            let mut st = self.lock_state();
            st.running = false;
            st.generation += 1;
            st.task.take()
        };
        self.notify.notify_waiters();
        if let Some(handle) = task {
            handle.abort();
        }
    }

    async fn run_loop(self: Arc<Self>, generation: u64) {
        loop {
            let notified = self.notify.notified();
            let next_due = {
                let st = self.lock_state();
                if !st.running || st.generation != generation {
                    break;
                }
                st.due.values().copied().min()
            };

            match next_due {
                None => {
                    notified.await;
                }
                Some(earliest_ms) => {
                    let now = now_epoch_ms();
                    if earliest_ms <= now {
                        self.fire_due(generation, now);
                        tokio::task::yield_now().await;
                    } else {
                        let wait_ms = (earliest_ms - now).min(i64::from(i32::MAX)) as u64;
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {
                                self.fire_due(generation, now_epoch_ms());
                            }
                            _ = notified => {}
                        }
                    }
                }
            }
        }
    }

    fn fire_due(&self, generation: u64, now_ms: i64) {
        let due_ids: Vec<String> = {
            let mut st = self.lock_state();
            if !st.running || st.generation != generation {
                return;
            }
            let mut ready: Vec<(String, i64)> = st
                .due
                .iter()
                .filter(|(_, ts)| **ts <= now_ms)
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            ready.sort_by_key(|(_, ts)| *ts);
            let mut ids = Vec::with_capacity(ready.len());
            for (id, _) in ready {
                st.due.remove(&id);
                ids.push(id);
            }
            ids
        };

        let cb = self
            .on_due
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(callback) = cb else {
            return;
        };
        for id in due_ids {
            {
                let st = self.lock_state();
                if !st.running || st.generation != generation {
                    break;
                }
            }
            callback(id);
        }
    }
}

struct SchedulerInner {
    running: bool,
    pending_due: HashSet<String>,
    busy_accounts: HashSet<String>,
    last_results: BTreeMap<String, JsonValue>,
}

pub struct SchedulerService {
    repo: Arc<Mutex<KeeperRepository>>,
    events_tx: broadcast::Sender<CoreEvent>,
    queue: Arc<BackgroundQueue>,
    clock: Arc<ScheduleClock>,
    inner: Mutex<SchedulerInner>,
    lifecycle_mu: Mutex<()>,
}

impl SchedulerService {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        events_tx: broadcast::Sender<CoreEvent>,
        queue: Arc<BackgroundQueue>,
    ) -> Arc<Self> {
        let clock = Arc::new(ScheduleClock::new());
        let service = Arc::new(Self {
            repo,
            events_tx,
            queue,
            clock: Arc::clone(&clock),
            inner: Mutex::new(SchedulerInner {
                running: false,
                pending_due: HashSet::new(),
                busy_accounts: HashSet::new(),
                last_results: BTreeMap::new(),
            }),
            lifecycle_mu: Mutex::new(()),
        });

        let weak = Arc::downgrade(&service);
        clock.set_on_due(Arc::new(move |account_id| {
            if let Some(svc) = weak.upgrade() {
                svc.handle_due(account_id);
            }
        }));

        service
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, SchedulerInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lifecycle_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.lock_inner().running
    }

    pub fn is_account_busy(&self, account_id: &str) -> bool {
        self.lock_inner().busy_accounts.contains(account_id)
    }

    pub fn clock(&self) -> &Arc<ScheduleClock> {
        &self.clock
    }

    /// 计算下次到期时间戳（`interval ± jitter`，下限 1 分钟）。
    pub fn next_at_from_now(&self, now_ms: i64) -> i64 {
        let (interval_min, jitter_min) = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.get_settings().ok())
            .map(|s| (s.interval_minutes, s.jitter_minutes))
            .unwrap_or((180.0, 30.0));
        let mut rng = rand::rng();
        let unit: f64 = rng.random_range(0.0..1.0);
        let jitter_ms = (unit * 2.0 - 1.0) * jitter_min * 60_000.0;
        let delay_ms = (interval_min * 60_000.0 + jitter_ms).max(60_000.0) as i64;
        now_ms.saturating_add(delay_ms)
    }

    pub fn status(&self) -> CoreSchedulerStateDto {
        let mut persisted = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.read_scheduler_summary().ok())
            .unwrap_or(CoreSchedulerStateDto {
                running: false,
                enabled: false,
                accounts: BTreeMap::new(),
                last_results: BTreeMap::new(),
            });

        let (running, busy_accounts, mem_last_results) = {
            let inner = self.lock_inner();
            (
                inner.running,
                inner.busy_accounts.clone(),
                inner.last_results.clone(),
            )
        };

        for (id, val) in mem_last_results {
            persisted.last_results.insert(id, val);
        }
        for id in busy_accounts {
            persisted
                .accounts
                .entry(id)
                .and_modify(|s| s.busy = true)
                .or_insert(SchedulerAccountSummaryDto {
                    next_at: None,
                    last_at: None,
                    busy: true,
                });
        }
        persisted.running = running;
        persisted
    }

    fn emit_scheduler_changed(&self) {
        let state = self.status();
        if let Ok(payload) = serde_json::to_value(&state) {
            let _ = self
                .events_tx
                .send(CoreEvent::new("scheduler.changed", payload));
        }
    }

    fn persist_and_emit_account(
        &self,
        account_id: &str,
        next_at: Option<String>,
        last_at: Option<String>,
        last_result: Option<JsonValue>,
    ) {
        let last_result_state = last_result.as_ref().and_then(|val| {
            if let JsonValue::Object(map) = val {
                match map.get("ok") {
                    Some(JsonValue::Bool(true)) => Some("succeeded"),
                    Some(JsonValue::Bool(false)) => Some("failed"),
                    _ => None,
                }
            } else {
                None
            }
        });
        let last_result_json = last_result
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok());

        if let Ok(repo) = self.repo.lock() {
            let _ = repo.save_scheduler_account(
                account_id,
                next_at.as_deref(),
                last_at.as_deref(),
                last_result_state,
                last_result_json.as_deref(),
            );
        }

        let busy = self.lock_inner().busy_accounts.contains(account_id);
        let _ = self.events_tx.send(CoreEvent::new(
            "scheduler.accountChanged",
            json!({
                "accountId": account_id,
                "nextAt": next_at,
                "lastAt": last_at,
                "lastResultState": last_result_state,
                "lastResult": last_result,
                "busy": busy,
            }),
        ));
    }

    pub fn note_busy(&self, account_id: &str, busy: bool) {
        let changed = {
            let mut inner = self.lock_inner();
            if busy {
                inner.busy_accounts.insert(account_id.to_string())
            } else {
                inner.busy_accounts.remove(account_id)
            }
        };
        if !changed {
            return;
        }
        let snap = self.status();
        let acc = snap.accounts.get(account_id);
        let last_result = snap.last_results.get(account_id).cloned();
        let last_result_state = last_result.as_ref().and_then(|val| {
            if let JsonValue::Object(map) = val {
                match map.get("ok") {
                    Some(JsonValue::Bool(true)) => Some("succeeded"),
                    Some(JsonValue::Bool(false)) => Some("failed"),
                    _ => None,
                }
            } else {
                None
            }
        });
        let _ = self.events_tx.send(CoreEvent::new(
            "scheduler.accountChanged",
            json!({
                "accountId": account_id,
                "nextAt": acc.and_then(|a| a.next_at.clone()),
                "lastAt": acc.and_then(|a| a.last_at.clone()),
                "lastResultState": last_result_state,
                "lastResult": last_result,
                "busy": busy,
            }),
        ));
    }

    pub fn note_scheduled(&self, account_id: &str, next_at_ms: Option<i64>) {
        let persisted = self.status();
        let prev_acc = persisted.accounts.get(account_id);
        let prev_last_result = persisted.last_results.get(account_id).cloned();
        if let Some(ref lr) = prev_last_result {
            let mut inner = self.lock_inner();
            inner
                .last_results
                .entry(account_id.to_string())
                .or_insert_with(|| lr.clone());
        }
        let next_at = next_at_ms.map(format_epoch_ms_iso);
        let last_at = prev_acc.and_then(|a| a.last_at.clone());
        self.persist_and_emit_account(account_id, next_at, last_at, prev_last_result);
    }

    pub fn note_completed(
        &self,
        account_id: &str,
        last_at_ms: i64,
        ok: bool,
        reason: Option<String>,
        next_at_ms: Option<i64>,
    ) {
        let persisted = self.status();
        let last_at_iso = format_epoch_ms_iso(last_at_ms);
        let mut obj = BTreeMap::new();
        obj.insert("ok".into(), JsonValue::Bool(ok));
        obj.insert(
            "reason".into(),
            reason.map(JsonValue::String).unwrap_or(JsonValue::Null),
        );
        obj.insert("time".into(), JsonValue::String(last_at_iso.clone()));
        let last_result = JsonValue::Object(obj);
        {
            let mut inner = self.lock_inner();
            inner
                .last_results
                .insert(account_id.to_string(), last_result.clone());
        }
        let next_at = next_at_ms.map(format_epoch_ms_iso).or_else(|| {
            persisted
                .accounts
                .get(account_id)
                .and_then(|a| a.next_at.clone())
        });
        self.persist_and_emit_account(account_id, next_at, Some(last_at_iso), Some(last_result));
    }

    /// 进程启动期恢复持久化排期（按原始 `next_at` 升序为逾期账号各补跑最多一次，未来任务原样装入时钟）。
    pub fn restore_schedule(&self) {
        let persisted = self.status();
        let (enabled_ids, interval_ms) = {
            let Ok(repo) = self.repo.lock() else {
                return;
            };
            let enabled = repo.list_enabled_account_ids().unwrap_or_default();
            let interval_min = repo
                .get_settings()
                .map(|s| s.interval_minutes)
                .unwrap_or(180.0);
            (enabled, (interval_min.max(1.0) * 60_000.0) as i64)
        };
        let enabled_set: HashSet<String> = enabled_ids.iter().cloned().collect();
        self.clock.retain_only(&enabled_set);

        let now = now_epoch_ms();
        let (overdue, future) = plan_overdue_recovery(&persisted.accounts, now);

        let mut offset = 0i64;
        for (account_id, _) in overdue {
            if !enabled_set.contains(&account_id) {
                continue;
            }
            let next_at = now.saturating_add(offset);
            self.clock.schedule(&account_id, next_at);
            self.note_scheduled(&account_id, Some(next_at));
            offset += 1;
        }

        for (account_id, next_at) in future {
            if !enabled_set.contains(&account_id) {
                continue;
            }
            self.clock.schedule(&account_id, next_at);
            self.note_scheduled(&account_id, Some(next_at));
        }

        let mut rng = rand::rng();
        for account_id in enabled_ids {
            if self.clock.due_at(&account_id).is_none() {
                let jitter: i64 = rng.random_range(0..interval_ms.max(1));
                let next_at = now.saturating_add(jitter);
                self.clock.schedule(&account_id, next_at);
                self.note_scheduled(&account_id, Some(next_at));
            }
        }
    }

    pub fn start(&self) -> SchedulerActionResultDto {
        let _lifecycle = self.lock_lifecycle();
        if self.is_running() {
            let state = self.status();
            return SchedulerActionResultDto {
                running: state.running,
                enabled: state.enabled,
                accounts: state.accounts,
                last_results: state.last_results,
                message: Some("调度器已在运行".into()),
            };
        }

        // 先校验异步运行时上下文：无 Tokio 运行时不改动时钟、运行态、数据库或队列代次。
        if tokio::runtime::Handle::try_current().is_err() {
            let state = self.status();
            return SchedulerActionResultDto {
                running: false,
                enabled: state.enabled,
                accounts: state.accounts,
                last_results: state.last_results,
                message: Some("调度时钟启动失败：未处于异步运行时上下文".into()),
            };
        }

        // 确保所有启用账号均已装载到时钟（此时时钟尚未启动，不会提前派发到期任务）
        let persisted = self.status();
        let enabled_ids = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.list_enabled_account_ids().ok())
            .unwrap_or_default();
        let enabled_set: HashSet<String> = enabled_ids.iter().cloned().collect();
        self.clock.retain_only(&enabled_set);

        let now = now_epoch_ms();
        for account_id in enabled_ids {
            let in_pending = self.lock_inner().pending_due.contains(&account_id);
            if in_pending || self.clock.due_at(&account_id).is_some() {
                continue;
            }
            let saved = persisted
                .accounts
                .get(&account_id)
                .and_then(|a| a.next_at.as_deref())
                .and_then(parse_iso_epoch_ms);
            let next_at = saved
                .map(|ts| ts.max(now))
                .unwrap_or_else(|| self.next_at_from_now(now));
            self.clock.schedule(&account_id, next_at);
            self.note_scheduled(&account_id, Some(next_at));
        }

        // [F21] 先就绪本轮运行态、持久化开关与队列调度代次，最后再启动时钟派发，
        // 避免启动瞬间已到期账号带着旧代次或 running=false 入队而被误取消并丢失下一次内存排期。
        let prev_enabled = persisted.enabled;
        {
            self.lock_inner().running = true;
        }
        if let Ok(repo) = self.repo.lock() {
            let _ = repo.set_scheduler_enabled(true);
        }
        self.queue.bump_scheduler_epoch();

        if !self.clock.start() {
            {
                self.lock_inner().running = false;
            }
            if let Ok(repo) = self.repo.lock() {
                let _ = repo.set_scheduler_enabled(prev_enabled);
            }
            self.queue.bump_scheduler_epoch();
            let state = self.status();
            return SchedulerActionResultDto {
                running: false,
                enabled: state.enabled,
                accounts: state.accounts,
                last_results: state.last_results,
                message: Some("调度时钟启动失败：未处于异步运行时上下文".into()),
            };
        }
        self.emit_scheduler_changed();

        let state = self.status();
        SchedulerActionResultDto {
            running: state.running,
            enabled: state.enabled,
            accounts: state.accounts,
            last_results: state.last_results,
            message: Some("调度器已启动".into()),
        }
    }

    fn stop_locked(&self) -> SchedulerActionResultDto {
        let was_running = {
            let mut inner = self.lock_inner();
            let prev = inner.running;
            inner.running = false;
            prev
        };
        if let Ok(repo) = self.repo.lock() {
            let _ = repo.set_scheduler_enabled(false);
        }
        self.clock.stop();
        self.queue.bump_scheduler_epoch();
        if was_running {
            self.emit_scheduler_changed();
        }
        let state = self.status();
        SchedulerActionResultDto {
            running: state.running,
            enabled: state.enabled,
            accounts: state.accounts,
            last_results: state.last_results,
            message: Some(if was_running {
                "已请求停止".into()
            } else {
                "调度器未运行".into()
            }),
        }
    }

    pub fn stop(&self) -> SchedulerActionResultDto {
        let _lifecycle = self.lock_lifecycle();
        self.stop_locked()
    }

    /// 停机 / 更新期排空调度器：`preserve_enabled = true` 时保留数据库里的启用标志供更新重启后自动恢复。
    pub fn drain(&self, preserve_enabled: bool) {
        let _lifecycle = self.lock_lifecycle();
        let should_restore = preserve_enabled
            && self
                .repo
                .lock()
                .ok()
                .and_then(|r| r.read_scheduler_summary().ok())
                .is_some_and(|s| s.enabled);
        let _ = self.stop_locked();
        if should_restore {
            if let Ok(repo) = self.repo.lock() {
                let _ = repo.set_scheduler_enabled(true);
            }
        }
    }

    /// 新增或重新启用账号时，若调度器正在运行则为其补齐排期。
    pub fn schedule_account_if_running(&self, account_id: &str) {
        if !self.is_running() {
            return;
        }
        let already = self.lock_inner().pending_due.contains(account_id)
            || self.clock.due_at(account_id).is_some();
        if already {
            return;
        }
        let next_at = self.next_at_from_now(now_epoch_ms());
        self.clock.schedule(account_id, next_at);
        self.note_scheduled(account_id, Some(next_at));
    }

    pub fn unschedule_account(&self, account_id: &str, delete_persisted: bool) {
        self.clock.unschedule(account_id);
        {
            let mut inner = self.lock_inner();
            inner.pending_due.remove(account_id);
            inner.busy_accounts.remove(account_id);
            if delete_persisted {
                inner.last_results.remove(account_id);
            }
        }
        if delete_persisted {
            if let Ok(repo) = self.repo.lock() {
                let _ = repo.delete_scheduler_account(account_id);
            }
        }
    }

    fn handle_due(&self, account_id: String) {
        // 先登记 pending_due 再 submit：队列同步复验失败时终态回调可能在 submit 内部立即触发。
        {
            self.lock_inner().pending_due.insert(account_id.clone());
        }
        let submitted = self.queue.submit(QueueSubmitRequest {
            account_id: account_id.clone(),
            work_kind: WorkKind::AccountRun,
            dedupe_params: DedupeParams::default(),
            source: WorkSource::Scheduled,
            operation_kind: Some("account-run".into()),
            message: Some("等待自动对话".into()),
        });
        if submitted.is_err() {
            self.lock_inner().pending_due.remove(&account_id);
            if self.is_running() {
                // 入队失败（非 draining）时 60 秒后重试，避免账号永久丢失排期
                self.clock
                    .schedule(&account_id, now_epoch_ms().saturating_add(60_000));
            }
        }
    }

    /// 队列 `account-run` 终态结算：释放忙碌态、为到期任务重排下一次并落盘结果。
    pub fn on_account_run_settled(&self, event: &QueueSettledEvent) {
        if event.work_kind != WorkKind::AccountRun {
            return;
        }
        self.note_busy(&event.account_id, false);
        let was_pending = { self.lock_inner().pending_due.remove(&event.account_id) };
        if !was_pending {
            return;
        }
        // 生命周期取消（stop / 停用 / 退出）：不重排、不写结果
        if !event.settles_run {
            return;
        }
        // 账号已删除或已停用则撤期
        let enabled = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.is_account_enabled(&event.account_id).ok())
            .unwrap_or(false);
        if !enabled {
            return;
        }

        let now = now_epoch_ms();
        let next_at = self.next_at_from_now(now);
        self.clock.schedule(&event.account_id, next_at);
        if event.effective_source != WorkSource::Scheduled {
            // 到期意图合并进了用户触发条目：手动结果不算自动运行结果，只重排下次时间
            self.note_scheduled(&event.account_id, Some(next_at));
        } else {
            self.note_completed(
                &event.account_id,
                now,
                event.ok,
                event.reason.clone(),
                Some(next_at),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overdue_recovery_orders_earliest_first_and_splits_future() {
        let now = now_epoch_ms();
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "acc-late-overdue".into(),
            SchedulerAccountSummaryDto {
                next_at: Some(format_epoch_ms_iso(now - 10_000)),
                last_at: None,
                busy: false,
            },
        );
        accounts.insert(
            "acc-earliest-overdue".into(),
            SchedulerAccountSummaryDto {
                next_at: Some(format_epoch_ms_iso(now - 60_000)),
                last_at: None,
                busy: false,
            },
        );
        accounts.insert(
            "acc-future".into(),
            SchedulerAccountSummaryDto {
                next_at: Some(format_epoch_ms_iso(now + 120_000)),
                last_at: None,
                busy: false,
            },
        );

        let (overdue, future) = plan_overdue_recovery(&accounts, now);
        assert_eq!(overdue.len(), 2);
        assert_eq!(overdue[0].0, "acc-earliest-overdue");
        assert_eq!(overdue[1].0, "acc-late-overdue");
        assert_eq!(future.len(), 1);
        assert_eq!(future[0].0, "acc-future");
    }

    #[tokio::test]
    async fn schedule_clock_fires_due_account_once_and_stops_cleanly() {
        let clock = Arc::new(ScheduleClock::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        clock.set_on_due(Arc::new(move |id| {
            let _ = tx.send(id);
        }));

        let now = now_epoch_ms();
        clock.schedule("acc-b", now + 80);
        clock.schedule("acc-a", now + 20);
        clock.start();

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, "acc-a");
        assert_eq!(second, "acc-b");
        clock.stop();
        assert!(!clock.is_running());
    }

    #[test]
    fn sync_thread_without_tokio_runtime_refuses_to_publish_fake_running_state() {
        std::thread::spawn(|| {
            assert!(tokio::runtime::Handle::try_current().is_err());
            let clock = Arc::new(ScheduleClock::new());
            assert!(!clock.start(), "无 Tokio 运行时时 start() 必须返回 false");
            assert!(!clock.is_running(), "时钟不得留下假 running=true 状态");
        })
        .join()
        .unwrap();
    }
}
