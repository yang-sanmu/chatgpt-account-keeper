//! 后台 Profile 缓存自动维护服务（对齐 `src/profileMaintenance.js`）。
//!
//! 规则：
//! - 缓存上限 128 MiB，单账号 1 小时冷却；
//! - 仅在 `profile_auto_clean_enabled == true` 且账号未被长驻窗口占用且非共享 Profile 时执行；
//! - 启动后延迟 30 秒错峰扫描，关窗/任务结束后延迟 1 秒触发；
//! - 磁盘检查与清理在 `tokio::task::spawn_blocking` 中串行执行，避免阻塞异步运行时；支持 `stop()` 与停机排空等待。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use crate::browser::locks::AccountLockRegistry;
use crate::profile::manager::{ProfileAccountRef, ProfileManager};
use crate::storage::repository::KeeperRepository;
use crate::storage::sealing::SealingBox;

pub const PROFILE_CACHE_LIMIT_BYTES: u64 = 128 * 1024 * 1024;
const CHECK_COOLDOWN: Duration = Duration::from_secs(60 * 60);
const STARTUP_DELAY: Duration = Duration::from_secs(30);
const CLOSE_DELAY: Duration = Duration::from_secs(1);

struct MaintenanceState {
    started: bool,
    paused: bool,
    stopped: bool,
    last_checked_at: HashMap<String, Instant>,
    scheduled: HashSet<String>,
}

pub struct ProfileMaintenanceService {
    repo: Arc<Mutex<KeeperRepository>>,
    sealing: SealingBox,
    locks: Arc<AccountLockRegistry>,
    profiles: Arc<ProfileManager>,
    state: Mutex<MaintenanceState>,
    serial_lock: AsyncMutex<()>,
    cancel: CancellationToken,
    active_tx: watch::Sender<usize>,
}

impl ProfileMaintenanceService {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        sealing: SealingBox,
        locks: Arc<AccountLockRegistry>,
        profiles: Arc<ProfileManager>,
    ) -> Arc<Self> {
        let (active_tx, _) = watch::channel(0usize);
        Arc::new(Self {
            repo,
            sealing,
            locks,
            profiles,
            state: Mutex::new(MaintenanceState {
                started: false,
                paused: false,
                stopped: false,
                last_checked_at: HashMap::new(),
                scheduled: HashSet::new(),
            }),
            serial_lock: AsyncMutex::new(()),
            cancel: CancellationToken::new(),
            active_tx,
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, MaintenanceState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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

    pub fn pause(&self) {
        self.lock_state().paused = true;
    }

    pub fn resume(&self) {
        self.lock_state().paused = false;
    }

    pub fn stop(&self) {
        let mut st = self.lock_state();
        st.stopped = true;
        st.paused = true;
        drop(st);
        self.cancel.cancel();
    }

    fn recently_checked(&self, account_id: &str) -> bool {
        self.lock_state()
            .last_checked_at
            .get(account_id)
            .is_some_and(|at| at.elapsed() < CHECK_COOLDOWN)
    }

    pub fn start(self: &Arc<Self>) {
        {
            let mut st = self.lock_state();
            if st.started || st.stopped {
                return;
            }
            st.started = true;
        }
        let svc = Arc::clone(self);
        let cancel = self.cancel.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(STARTUP_DELAY) => {}
                    _ = cancel.cancelled() => return,
                }
                let ids = svc
                    .repo
                    .lock()
                    .ok()
                    .and_then(|r| r.list_all_account_ids().ok())
                    .unwrap_or_default();
                for (index, id) in ids.into_iter().enumerate() {
                    if cancel.is_cancelled() {
                        break;
                    }
                    svc.schedule_with_delay(id, Duration::from_millis((index as u64) * 250));
                }
            });
        }
    }

    pub fn schedule(self: &Arc<Self>, account_id: &str) {
        self.schedule_with_delay(account_id.to_string(), CLOSE_DELAY);
    }

    pub fn schedule_with_delay(self: &Arc<Self>, account_id: String, delay: Duration) {
        if account_id.trim().is_empty() {
            return;
        }
        {
            let mut st = self.lock_state();
            if st.stopped || st.paused || !st.scheduled.insert(account_id.clone()) {
                return;
            }
        }
        let svc = Arc::clone(self);
        let cancel = self.cancel.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if !delay.is_zero() {
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancel.cancelled() => {
                            svc.lock_state().scheduled.remove(&account_id);
                            return;
                        }
                    }
                }
                let _serial = svc.serial_lock.lock().await;
                if !cancel.is_cancelled() {
                    let _ = svc.run_now(&account_id, false).await;
                }
                svc.lock_state().scheduled.remove(&account_id);
            });
        } else {
            self.lock_state().scheduled.remove(&account_id);
        }
    }

    pub async fn run_now(&self, account_id: &str, force: bool) -> &'static str {
        if self.cancel.is_cancelled() || self.lock_state().paused {
            return "cancelled";
        }
        let enabled = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.get_settings().ok())
            .is_some_and(|s| s.profile_auto_clean_enabled);
        if !enabled && !force {
            return "disabled";
        }
        if !force && self.recently_checked(account_id) {
            return "recently-checked";
        }
        if self.locks.is_held(account_id) {
            return "window-open";
        }

        let Ok(_lock_guard) = self.locks.try_acquire(account_id) else {
            return "busy";
        };

        let _active_guard = ActiveCounterGuard::new(&self.active_tx);

        let (target_ref, is_shared) = {
            let Ok(repo) = self.repo.lock() else {
                return "error";
            };
            let Ok(accounts) = repo.list_accounts(&self.sealing) else {
                return "error";
            };
            let Some(account) = accounts.iter().find(|a| a.id == account_id) else {
                return "missing-account";
            };
            let target_dir = account.profile_dir.to_ascii_lowercase();
            let shared = accounts.iter().any(|other| {
                other.id != account.id && other.profile_dir.to_ascii_lowercase() == target_dir
            });
            let label = account
                .email
                .clone()
                .or_else(|| account.gpt_name.clone())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!account.note.trim().is_empty()).then(|| account.note.clone()))
                .unwrap_or_else(|| account.id.clone());
            (
                ProfileAccountRef {
                    id: account.id.clone(),
                    label,
                    profile_dir: account.profile_dir.clone(),
                },
                shared,
            )
        };

        if is_shared {
            return "shared-profile";
        }

        let profiles = Arc::clone(&self.profiles);
        let outcome = tokio::task::spawn_blocking(move || -> &'static str {
            let Ok(inspected) = profiles.inspect_account_cache(&target_ref, true) else {
                return "error";
            };
            if inspected.missing {
                return "missing";
            }
            if inspected.cache_bytes <= PROFILE_CACHE_LIMIT_BYTES {
                return "below-limit";
            }
            match profiles.clean_account_cache(&target_ref, true) {
                Ok(_) => "cleaned",
                Err(_) => "error",
            }
        })
        .await
        .unwrap_or("error");

        self.lock_state()
            .last_checked_at
            .insert(account_id.to_string(), Instant::now());
        outcome
    }
}

struct ActiveCounterGuard {
    tx: watch::Sender<usize>,
}

impl ActiveCounterGuard {
    fn new(tx: &watch::Sender<usize>) -> Self {
        tx.send_modify(|c| *c = c.saturating_add(1));
        Self { tx: tx.clone() }
    }
}

impl Drop for ActiveCounterGuard {
    fn drop(&mut self) {
        self.tx.send_modify(|c| *c = c.saturating_sub(1));
    }
}
