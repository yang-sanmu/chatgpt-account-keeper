//! 账号级互斥锁、“交互占锁”登记、隔离（quarantine）与释放通知。
//!
//! 统一协调：
//! - `try_acquire` / `acquire`：互斥执行巡检、登录、对话、Profile 维护；
//! - `mark_held` / `release_held`：标记打开网页等长占锁交互窗口，避免后台任务重入同一 Profile；
//! - `quarantine` / `release_quarantine`：`close_failed` 时锁定账号直至进程树确认归零；
//! - `subscribe_release`：锁、长占锁或隔离释放且账号完全空闲时触发通知，驱动后台队列事件唤醒。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, Mutex as AsyncMutex, OwnedMutexGuard};

use crate::error::{codes, CoreError};

/// 账号独占操作守卫，Drop 时自动释放账号锁并触发释放通知。
pub struct AccountLockGuard {
    account_id: String,
    guard: Option<OwnedMutexGuard<()>>,
    busy: Arc<Mutex<HashSet<String>>>,
    held: Arc<Mutex<HashMap<String, String>>>,
    quarantined: Arc<Mutex<HashMap<String, String>>>,
    release_tx: broadcast::Sender<String>,
}

impl Drop for AccountLockGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.busy.lock() {
            set.remove(&self.account_id);
        }
        // 先释放底层异步互斥锁，再广播空闲通知，确保收到通知的队列能立刻 try_acquire 成功。
        drop(self.guard.take());
        notify_if_free(
            &self.account_id,
            &self.busy,
            &self.held,
            &self.quarantined,
            &self.release_tx,
        );
    }
}

fn notify_if_free(
    account_id: &str,
    busy: &Mutex<HashSet<String>>,
    held: &Mutex<HashMap<String, String>>,
    quarantined: &Mutex<HashMap<String, String>>,
    release_tx: &broadcast::Sender<String>,
) {
    let is_busy = busy.lock().map(|s| s.contains(account_id)).unwrap_or(false);
    let is_held = held
        .lock()
        .map(|m| m.contains_key(account_id))
        .unwrap_or(false);
    let is_quarantined = quarantined
        .lock()
        .map(|m| m.contains_key(account_id))
        .unwrap_or(false);
    if !is_busy && !is_held && !is_quarantined {
        let _ = release_tx.send(account_id.to_string());
    }
}

/// 账号锁注册表：
/// - `try_acquire` / `acquire`：互斥执行巡检、登录、自动对话与 Profile 维护；
/// - `mark_held` / `release_held`：标记打开网页等长占锁交互窗口，避免后台任务重入同一 Profile；
/// - `quarantine` / `release_quarantine`：`close_failed` 僵尸 Chrome 隔离保护。
pub struct AccountLockRegistry {
    mutexes: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    busy: Arc<Mutex<HashSet<String>>>,
    held: Arc<Mutex<HashMap<String, String>>>,
    quarantined: Arc<Mutex<HashMap<String, String>>>,
    release_tx: broadcast::Sender<String>,
}

impl Default for AccountLockRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountLockRegistry {
    pub fn new() -> Self {
        let (release_tx, _) = broadcast::channel(256);
        Self {
            mutexes: Mutex::new(HashMap::new()),
            busy: Arc::new(Mutex::new(HashSet::new())),
            held: Arc::new(Mutex::new(HashMap::new())),
            quarantined: Arc::new(Mutex::new(HashMap::new())),
            release_tx,
        }
    }

    /// 订阅账号锁完全释放事件（供 `BackgroundQueue` 事件驱动唤醒等待账号锁的条目）。
    pub fn subscribe_release(&self) -> broadcast::Receiver<String> {
        self.release_tx.subscribe()
    }

    fn mutex_for(&self, account_id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self
            .mutexes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            map.entry(account_id.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    pub fn is_held(&self, account_id: &str) -> bool {
        self.held
            .lock()
            .map(|m| m.contains_key(account_id))
            .unwrap_or(false)
    }

    pub fn held_reason(&self, account_id: &str) -> Option<String> {
        self.held
            .lock()
            .ok()
            .and_then(|m| m.get(account_id).cloned())
    }

    pub fn is_quarantined(&self, account_id: &str) -> bool {
        self.quarantined
            .lock()
            .map(|m| m.contains_key(account_id))
            .unwrap_or(false)
    }

    pub fn quarantine_reason(&self, account_id: &str) -> Option<String> {
        self.quarantined
            .lock()
            .ok()
            .and_then(|m| m.get(account_id).cloned())
    }

    pub fn list_quarantined(&self) -> Vec<(String, String)> {
        let mut items: Vec<(String, String)> = self
            .quarantined
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    }

    pub fn quarantine(&self, account_id: &str, reason: impl Into<String>) {
        if let Ok(mut map) = self.quarantined.lock() {
            map.insert(account_id.to_string(), reason.into());
        }
    }

    pub fn release_quarantine(&self, account_id: &str) -> bool {
        let removed = self
            .quarantined
            .lock()
            .map(|mut map| map.remove(account_id).is_some())
            .unwrap_or(false);
        if removed {
            notify_if_free(
                account_id,
                &self.busy,
                &self.held,
                &self.quarantined,
                &self.release_tx,
            );
        }
        removed
    }

    pub fn is_busy(&self, account_id: &str) -> bool {
        self.is_held(account_id)
            || self.is_quarantined(account_id)
            || self
                .busy
                .lock()
                .map(|s| s.contains(account_id))
                .unwrap_or(false)
    }

    pub fn mark_held(&self, account_id: &str, reason: impl Into<String>) {
        if let Ok(mut map) = self.held.lock() {
            map.insert(account_id.to_string(), reason.into());
        }
    }

    pub fn release_held(&self, account_id: &str) {
        let removed = self
            .held
            .lock()
            .map(|mut map| map.remove(account_id).is_some())
            .unwrap_or(false);
        if removed {
            notify_if_free(
                account_id,
                &self.busy,
                &self.held,
                &self.quarantined,
                &self.release_tx,
            );
        }
    }

    fn make_guard(&self, account_id: &str, guard: OwnedMutexGuard<()>) -> AccountLockGuard {
        AccountLockGuard {
            account_id: account_id.to_string(),
            guard: Some(guard),
            busy: Arc::clone(&self.busy),
            held: Arc::clone(&self.held),
            quarantined: Arc::clone(&self.quarantined),
            release_tx: self.release_tx.clone(),
        }
    }

    /// 非阻塞尝试占用账号锁（若已隔离、已有交互窗口占锁或正在执行任务则返回错误）。
    pub fn try_acquire(&self, account_id: &str) -> Result<AccountLockGuard, CoreError> {
        if let Some(reason) = self.quarantine_reason(account_id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }
        if let Some(reason) = self.held_reason(account_id) {
            return Err(CoreError::new(codes::BUSY, reason, true));
        }
        let mutex = self.mutex_for(account_id);
        let guard = mutex.try_lock_owned().map_err(|_| {
            CoreError::new(
                codes::BUSY,
                "该账号正在执行其他浏览器操作，请稍后再试",
                true,
            )
        })?;
        if let Some(reason) = self.quarantine_reason(account_id) {
            drop(guard);
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }
        if let Some(reason) = self.held_reason(account_id) {
            drop(guard);
            return Err(CoreError::new(codes::BUSY, reason, true));
        }
        if let Ok(mut set) = self.busy.lock() {
            set.insert(account_id.to_string());
        }
        Ok(self.make_guard(account_id, guard))
    }

    /// 仅非阻塞尝试占用短任务互斥锁（忽略 `held`，供已为自身置 `held` 的打开网页启动阶段使用）。
    pub fn try_acquire_short(&self, account_id: &str) -> Result<AccountLockGuard, CoreError> {
        if let Some(reason) = self.quarantine_reason(account_id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }
        let mutex = self.mutex_for(account_id);
        let guard = mutex.try_lock_owned().map_err(|_| {
            CoreError::new(
                codes::RESOURCE_BUSY,
                "该账号正在执行其它浏览器操作，请稍后重试打开网页",
                true,
            )
        })?;
        if let Some(reason) = self.quarantine_reason(account_id) {
            drop(guard);
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }
        if let Ok(mut set) = self.busy.lock() {
            set.insert(account_id.to_string());
        }
        Ok(self.make_guard(account_id, guard))
    }

    /// 异步等待占用账号锁（允许等待抢占中的后台任务收尾；若处于隔离态则立刻返回 `PROFILE_IN_USE`）。
    pub async fn acquire(&self, account_id: &str) -> Result<AccountLockGuard, CoreError> {
        if let Some(reason) = self.quarantine_reason(account_id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }
        let mutex = self.mutex_for(account_id);
        let guard = mutex.lock_owned().await;
        if let Some(reason) = self.quarantine_reason(account_id) {
            drop(guard);
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }
        if let Ok(mut set) = self.busy.lock() {
            set.insert(account_id.to_string());
        }
        Ok(self.make_guard(account_id, guard))
    }
}
