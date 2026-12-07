//! 账号级互斥锁与“交互占锁”登记（避免同一 Profile 并发启动多个浏览器实例）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::error::{codes, CoreError};

/// 账号独占操作守卫，Drop 时自动释放账号锁。
pub struct AccountLockGuard {
    account_id: String,
    _guard: OwnedMutexGuard<()>,
    busy: Arc<Mutex<HashSet<String>>>,
}

impl Drop for AccountLockGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.busy.lock() {
            set.remove(&self.account_id);
        }
    }
}

/// 账号锁注册表：
/// - `try_acquire` / `acquire`：互斥执行巡检、登录等短任务；
/// - `mark_held` / `release_held`：标记打开网页等长占锁交互窗口，避免后台任务重入同一 Profile。
pub struct AccountLockRegistry {
    mutexes: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    busy: Arc<Mutex<HashSet<String>>>,
    held: Mutex<HashMap<String, String>>,
}

impl Default for AccountLockRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountLockRegistry {
    pub fn new() -> Self {
        Self {
            mutexes: Mutex::new(HashMap::new()),
            busy: Arc::new(Mutex::new(HashSet::new())),
            held: Mutex::new(HashMap::new()),
        }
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

    pub fn is_busy(&self, account_id: &str) -> bool {
        self.is_held(account_id)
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
        if let Ok(mut map) = self.held.lock() {
            map.remove(account_id);
        }
    }

    /// 非阻塞尝试占用账号锁（若已有交互窗口占锁或正在执行任务则返回 `BUSY`）。
    pub fn try_acquire(&self, account_id: &str) -> Result<AccountLockGuard, CoreError> {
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
        if let Some(reason) = self.held_reason(account_id) {
            drop(guard);
            return Err(CoreError::new(codes::BUSY, reason, true));
        }
        if let Ok(mut set) = self.busy.lock() {
            set.insert(account_id.to_string());
        }
        Ok(AccountLockGuard {
            account_id: account_id.to_string(),
            _guard: guard,
            busy: Arc::clone(&self.busy),
        })
    }

    /// 仅非阻塞尝试占用短任务互斥锁（忽略 `held`，供已为自身置 `held` 的打开网页启动阶段使用）。
    pub fn try_acquire_short(&self, account_id: &str) -> Result<AccountLockGuard, CoreError> {
        let mutex = self.mutex_for(account_id);
        let guard = mutex.try_lock_owned().map_err(|_| {
            CoreError::new(
                codes::RESOURCE_BUSY,
                "该账号正在执行其它浏览器操作，请稍后重试打开网页",
                true,
            )
        })?;
        if let Ok(mut set) = self.busy.lock() {
            set.insert(account_id.to_string());
        }
        Ok(AccountLockGuard {
            account_id: account_id.to_string(),
            _guard: guard,
            busy: Arc::clone(&self.busy),
        })
    }

    /// 异步等待占用账号锁（允许等待抢占中的后台任务收尾）。
    pub async fn acquire(&self, account_id: &str) -> Result<AccountLockGuard, CoreError> {
        let mutex = self.mutex_for(account_id);
        let guard = mutex.lock_owned().await;
        if let Ok(mut set) = self.busy.lock() {
            set.insert(account_id.to_string());
        }
        Ok(AccountLockGuard {
            account_id: account_id.to_string(),
            _guard: guard,
            busy: Arc::clone(&self.busy),
        })
    }
}
