//! Profile 目录级互斥：缓存清理与浏览器启动不能同时作用于同一个 user-data-dir。
//!
//! 所有浏览器都经由 `BrowserLauncher` 启动，所以这里是唯一需要接入的位置，
//! 各功能（ChatGPT、临时窗口、iCloud、DO）无需各自加检查。
//!
//! 时序约定：
//! - 启动方在创建 Profile 目录之前 `claim_launch`，在 `BrowserRunRegistry::register` 之后才释放；
//! - 清理方先 `try_begin_maintenance`，拿到后再检查运行登记与 Chrome 锁文件。
//!
//! 这样清理方要么看到启动方的占用，要么看到已登记的运行，不存在两者都看不到的窗口。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::error::{codes, CoreError};
use crate::profile::manager::path_key;

/// 启动方等待清理结束的上限。单个 Profile 的缓存清理通常在数秒内完成。
pub const LAUNCH_WAIT_LIMIT: Duration = Duration::from_secs(60);

enum LeaseState {
    Maintenance,
    Launching(u32),
}

#[derive(Default)]
pub struct ProfileLeaseRegistry {
    state: Mutex<HashMap<String, LeaseState>>,
    /// 只读探测（扫描时探测 Chrome 文件锁）。与清理共存，但同样挡住启动。
    probes: Mutex<HashMap<String, u32>>,
    released: Notify,
}

impl ProfileLeaseRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, LeaseState>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 清理方占用。目录正在启动浏览器或已被另一项清理占用时返回 `None`。
    pub fn try_begin_maintenance(self: &Arc<Self>, profile_dir: &Path) -> Option<MaintenanceLease> {
        let key = path_key(profile_dir);
        let mut map = self.lock();
        if map.contains_key(&key) {
            return None;
        }
        map.insert(key.clone(), LeaseState::Maintenance);
        Some(MaintenanceLease {
            registry: Arc::clone(self),
            key,
        })
    }

    fn lock_probes(&self) -> std::sync::MutexGuard<'_, HashMap<String, u32>> {
        self.probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 只读探测占用。目录正在启动浏览器时返回 `None`；与清理、其它探测互不排斥。
    pub fn try_begin_probe(self: &Arc<Self>, profile_dir: &Path) -> Option<ProbeLease> {
        let key = path_key(profile_dir);
        // 先锁 state 再锁 probes，与 try_claim_launch 的顺序一致。
        let map = self.lock();
        if matches!(map.get(&key), Some(LeaseState::Launching(_))) {
            return None;
        }
        *self.lock_probes().entry(key.clone()).or_insert(0) += 1;
        drop(map);
        Some(ProbeLease {
            registry: Arc::clone(self),
            key,
        })
    }

    fn release_probe(&self, key: &str) {
        let emptied = {
            let mut probes = self.lock_probes();
            match probes.get_mut(key) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    probes.remove(key);
                    true
                }
                None => false,
            }
        };
        if emptied {
            self.released.notify_waiters();
        }
    }

    /// 删除整个 Profile 目录前调用：等待正在进行的缓存清理或扫描探测结束，再独占该目录。
    ///
    /// 各功能自己的删除（临时窗口移入回收站 / 清除数据、删除 iCloud / DO 账号的 Profile）
    /// 不能和缓存清理同时在一个目录里删文件：Windows 上会互相拿着句柄，导致其中一方失败、
    /// 留下删了一半的目录。
    pub async fn acquire_for_removal(
        self: &Arc<Self>,
        profile_dir: &Path,
    ) -> Result<MaintenanceLease, CoreError> {
        let key = path_key(profile_dir);
        let deadline = tokio::time::Instant::now() + LAUNCH_WAIT_LIMIT;
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut map = self.lock();
                if !map.contains_key(&key) && !self.lock_probes().contains_key(&key) {
                    map.insert(key.clone(), LeaseState::Maintenance);
                    return Ok(MaintenanceLease {
                        registry: Arc::clone(self),
                        key,
                    });
                }
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "该 Profile 正在清理缓存或启动浏览器，请稍后重试",
                        true,
                    ));
                }
            }
        }
    }

    /// `acquire_for_removal` 的非阻塞版本，供同步删除路径使用。与 `try_begin_maintenance`
    /// 不同，它也要求没有扫描探测在打开该目录里的文件：删除时有句柄开着，Windows 上会删不干净。
    pub fn try_acquire_for_removal(
        self: &Arc<Self>,
        profile_dir: &Path,
    ) -> Option<MaintenanceLease> {
        let key = path_key(profile_dir);
        let mut map = self.lock();
        if map.contains_key(&key) || self.lock_probes().contains_key(&key) {
            return None;
        }
        map.insert(key.clone(), LeaseState::Maintenance);
        Some(MaintenanceLease {
            registry: Arc::clone(self),
            key,
        })
    }

    pub fn is_under_maintenance(&self, profile_dir: &Path) -> bool {
        matches!(
            self.lock().get(&path_key(profile_dir)),
            Some(LeaseState::Maintenance)
        )
    }

    fn try_claim_launch(self: &Arc<Self>, key: &str) -> Option<LaunchClaim> {
        let mut map = self.lock();
        if self.lock_probes().contains_key(key) {
            return None;
        }
        match map.get_mut(key) {
            Some(LeaseState::Maintenance) => None,
            Some(LeaseState::Launching(count)) => {
                *count += 1;
                Some(LaunchClaim {
                    registry: Arc::clone(self),
                    key: key.to_string(),
                })
            }
            None => {
                map.insert(key.to_string(), LeaseState::Launching(1));
                Some(LaunchClaim {
                    registry: Arc::clone(self),
                    key: key.to_string(),
                })
            }
        }
    }

    /// 启动方占用。目录正在清理缓存时等待清理结束（最长 `LAUNCH_WAIT_LIMIT`）。
    pub async fn claim_launch(
        self: &Arc<Self>,
        profile_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<LaunchClaim, CoreError> {
        self.claim_launch_within(profile_dir, cancel, LAUNCH_WAIT_LIMIT)
            .await
    }

    pub async fn claim_launch_within(
        self: &Arc<Self>,
        profile_dir: &Path,
        cancel: &CancellationToken,
        limit: Duration,
    ) -> Result<LaunchClaim, CoreError> {
        let key = path_key(profile_dir);
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(claim) = self.try_claim_launch(&key) {
                return Ok(claim);
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "该 Profile 正在清理缓存，请稍后重试",
                        true,
                    ));
                }
                _ = cancel.cancelled() => {
                    return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
                }
            }
        }
    }

    fn release_maintenance(&self, key: &str) {
        let removed = {
            let mut map = self.lock();
            matches!(map.get(key), Some(LeaseState::Maintenance)) && map.remove(key).is_some()
        };
        if removed {
            self.released.notify_waiters();
        }
    }

    fn release_launch(&self, key: &str) {
        let mut map = self.lock();
        let drop_entry = match map.get_mut(key) {
            Some(LeaseState::Launching(count)) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            _ => false,
        };
        if drop_entry {
            map.remove(key);
            drop(map);
            self.released.notify_waiters();
        }
    }
}

/// 清理期间持有；Drop 时释放并唤醒等待中的启动方。
pub struct MaintenanceLease {
    registry: Arc<ProfileLeaseRegistry>,
    key: String,
}

impl Drop for MaintenanceLease {
    fn drop(&mut self) {
        self.registry.release_maintenance(&self.key);
    }
}

/// 扫描探测期间持有；Drop 时释放并唤醒等待中的启动方。
pub struct ProbeLease {
    registry: Arc<ProfileLeaseRegistry>,
    key: String,
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        self.registry.release_probe(&self.key);
    }
}

/// 启动期间持有，直到浏览器运行已登记。
pub struct LaunchClaim {
    registry: Arc<ProfileLeaseRegistry>,
    key: String,
}

impl Drop for LaunchClaim {
    fn drop(&mut self) {
        self.registry.release_launch(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        std::env::temp_dir().join("keeper-lease-test").join(name)
    }

    #[tokio::test]
    async fn maintenance_and_launch_exclude_each_other() {
        let reg = ProfileLeaseRegistry::new();
        let cancel = CancellationToken::new();

        let claim = reg.claim_launch(&dir("a"), &cancel).await.unwrap();
        assert!(
            reg.try_begin_maintenance(&dir("a")).is_none(),
            "启动中的目录不能开始清理"
        );
        drop(claim);

        let lease = reg.try_begin_maintenance(&dir("a")).unwrap();
        assert!(reg.try_begin_maintenance(&dir("a")).is_none());
        assert!(reg.is_under_maintenance(&dir("a")));
        let err = reg
            .claim_launch_within(&dir("a"), &cancel, Duration::from_millis(50))
            .await
            .err()
            .expect("清理中的目录启动必须等待并超时");
        assert_eq!(err.code, codes::RESOURCE_BUSY);

        // 不同目录互不影响
        let other = reg.claim_launch(&dir("b"), &cancel).await.unwrap();
        drop(other);
        drop(lease);
        assert!(!reg.is_under_maintenance(&dir("a")));
    }

    #[tokio::test]
    async fn launch_waits_for_maintenance_to_finish() {
        let reg = ProfileLeaseRegistry::new();
        let lease = reg.try_begin_maintenance(&dir("w")).unwrap();
        let reg2 = Arc::clone(&reg);
        let waiter = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            reg2.claim_launch(&dir("w"), &cancel).await.map(|_| ())
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "清理未结束时启动必须等待");
        drop(lease);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("释放清理后启动应立即继续")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn probe_coexists_with_maintenance_but_blocks_launch() {
        let reg = ProfileLeaseRegistry::new();
        let cancel = CancellationToken::new();
        let probe = reg.try_begin_probe(&dir("p")).unwrap();
        // 扫描探测期间，清理照常进行（不再因为后台扫描而被跳过）
        let lease = reg.try_begin_maintenance(&dir("p")).unwrap();
        drop(lease);
        let err = reg
            .claim_launch_within(&dir("p"), &cancel, Duration::from_millis(50))
            .await
            .err()
            .expect("探测期间启动必须等待");
        assert_eq!(err.code, codes::RESOURCE_BUSY);
        drop(probe);
        let claim = reg.claim_launch(&dir("p"), &cancel).await.unwrap();
        assert!(
            reg.try_begin_probe(&dir("p")).is_none(),
            "启动中的目录不能探测"
        );
        drop(claim);
    }

    #[tokio::test]
    async fn removal_waits_for_running_clean_then_blocks_new_ones() {
        let reg = ProfileLeaseRegistry::new();
        let clean = reg.try_begin_maintenance(&dir("r")).unwrap();
        let reg2 = Arc::clone(&reg);
        let removal =
            tokio::spawn(async move { reg2.acquire_for_removal(&dir("r")).await.map(|_l| ()) });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!removal.is_finished(), "清理未结束时删除必须等待");
        drop(clean);
        tokio::time::timeout(Duration::from_secs(2), removal)
            .await
            .expect("清理结束后删除应立即继续")
            .unwrap()
            .unwrap();

        let probe = reg.try_begin_probe(&dir("r")).unwrap();
        assert!(
            reg.try_acquire_for_removal(&dir("r")).is_none(),
            "有探测开着文件时不能删除"
        );
        drop(probe);
        let held = reg.acquire_for_removal(&dir("r")).await.unwrap();
        assert!(
            reg.try_begin_maintenance(&dir("r")).is_none(),
            "删除期间不能开始清理"
        );
        drop(held);
    }

    #[tokio::test]
    async fn concurrent_launch_claims_are_counted() {
        let reg = ProfileLeaseRegistry::new();
        let cancel = CancellationToken::new();
        let a = reg.claim_launch(&dir("c"), &cancel).await.unwrap();
        let b = reg.claim_launch(&dir("c"), &cancel).await.unwrap();
        drop(a);
        assert!(
            reg.try_begin_maintenance(&dir("c")).is_none(),
            "仍有启动方持有时不能清理"
        );
        drop(b);
        assert!(reg.try_begin_maintenance(&dir("c")).is_some());
    }

    #[tokio::test]
    async fn cancelled_launch_wait_returns_cancelled() {
        let reg = ProfileLeaseRegistry::new();
        let _lease = reg.try_begin_maintenance(&dir("x")).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = reg.claim_launch(&dir("x"), &cancel).await.err().unwrap();
        assert_eq!(err.code, codes::CANCELLED);
    }
}
