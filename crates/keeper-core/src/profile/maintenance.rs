//! 后台 Profile 缓存自动维护服务（对齐 `src/profileMaintenance.js`）。
//!
//! 规则：
//! - 缓存上限 128 MiB，单个 Profile 1 小时冷却；
//! - 仅在 `profile_auto_clean_enabled == true` 时执行；ChatGPT 账号还要求未被长驻窗口占用且非共享 Profile；
//! - 覆盖四类 Profile：ChatGPT 账号按账号 ID 调度，临时窗口 / iCloud / DO 按 `类型:目录名` 调度；
//! - 启动后延迟 30 秒错峰扫描，任何浏览器关闭、ChatGPT 任务结束后延迟 1 秒触发；
//! - 磁盘检查与清理在 `tokio::task::spawn_blocking` 中串行执行，避免阻塞异步运行时；支持 `stop()` 与停机排空等待。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use crate::browser::locks::AccountLockRegistry;
use crate::error::codes;
use crate::events::CoreEvent;
use crate::profile::manager::{ProfileAccountRef, ProfileManager};
use crate::profile::storage::ProfileKind;
use crate::storage::repository::KeeperRepository;
use crate::storage::sealing::SealingBox;

pub const PROFILE_CACHE_LIMIT_BYTES: u64 = 128 * 1024 * 1024;
const CHECK_COOLDOWN: Duration = Duration::from_secs(60 * 60);
const STARTUP_DELAY: Duration = Duration::from_secs(30);
const CLOSE_DELAY: Duration = Duration::from_secs(1);
/// 浏览器关闭事件发出时，所属功能可能还没撤销会话（例如临时窗口要等进程退出）。
/// 这种「刚关闭仍显示占用」的情况按递增间隔重试几次，之后等下一次关闭再说。
const BUSY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
];

struct MaintenanceState {
    started: bool,
    watching: bool,
    paused: bool,
    stopped: bool,
    last_checked_at: HashMap<String, Instant>,
    scheduled: HashSet<String>,
    /// 暂停（准备更新）期间到期的检查，恢复后补做。
    deferred: HashSet<String>,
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
    close_delay: Duration,
    busy_retry_delays: Vec<Duration>,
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
                watching: false,
                paused: false,
                stopped: false,
                last_checked_at: HashMap::new(),
                scheduled: HashSet::new(),
                deferred: HashSet::new(),
            }),
            serial_lock: AsyncMutex::new(()),
            cancel: CancellationToken::new(),
            active_tx,
            close_delay: CLOSE_DELAY,
            busy_retry_delays: BUSY_RETRY_DELAYS.to_vec(),
        })
    }

    #[cfg(test)]
    fn with_test_delays(mut svc: Arc<Self>, close: Duration, retries: Vec<Duration>) -> Arc<Self> {
        let inner = Arc::get_mut(&mut svc).expect("测试中尚未共享");
        inner.close_delay = close;
        inner.busy_retry_delays = retries;
        svc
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

    pub fn resume(self: &Arc<Self>) {
        let deferred: Vec<String> = {
            let mut st = self.lock_state();
            st.paused = false;
            if st.stopped {
                return;
            }
            st.deferred.drain().collect()
        };
        for key in deferred {
            self.schedule_with_delay(key, self.close_delay);
        }
    }

    pub fn deferred_count(&self) -> usize {
        self.lock_state().deferred.len()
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
                let mut ids = svc
                    .repo
                    .lock()
                    .ok()
                    .and_then(|r| r.list_all_account_ids().ok())
                    .unwrap_or_default();
                let profiles = Arc::clone(&svc.profiles);
                let owned = tokio::task::spawn_blocking(move || {
                    ProfileKind::OWNED
                        .into_iter()
                        .flat_map(|kind| {
                            profiles
                                .owned_dir_names(kind)
                                .into_iter()
                                .map(move |name| owned_key(kind, &name))
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                ids.extend(owned);
                for (index, id) in ids.into_iter().enumerate() {
                    if cancel.is_cancelled() {
                        break;
                    }
                    svc.schedule_with_delay(id, Duration::from_millis((index as u64) * 250));
                }
            });
        }
    }

    /// 监听浏览器运行关闭事件：临时窗口、iCloud、DO 的浏览器关闭后检查对应 Profile。
    ///
    /// 必须在 Tokio runtime 内调用（由 `start_background_services` 调用）。桌面端在没有
    /// runtime 的线程上打开核心，放在构造阶段会静默不生效。
    pub fn watch_browser_runs(self: &Arc<Self>, mut rx: broadcast::Receiver<CoreEvent>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        {
            let mut st = self.lock_state();
            if st.watching || st.stopped {
                return;
            }
            st.watching = true;
        }
        let weak = Arc::downgrade(self);
        let cancel = self.cancel.clone();
        handle.spawn(async move {
            loop {
                let received = tokio::select! {
                    received = rx.recv() => received,
                    _ = cancel.cancelled() => break,
                };
                match received {
                    Ok(ev) if ev.name == "browserRun.changed" => {
                        let closed =
                            ev.payload.get("state").and_then(|v| v.as_str()) == Some("closed");
                        let path = ev.payload.get("profilePath").and_then(|v| v.as_str());
                        if let (true, Some(path)) = (closed, path) {
                            let Some(svc) = weak.upgrade() else { break };
                            svc.schedule_path(std::path::Path::new(path));
                        }
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            if let Some(svc) = weak.upgrade() {
                svc.lock_state().watching = false;
            }
        });
    }

    pub fn is_watching_browser_runs(&self) -> bool {
        self.lock_state().watching
    }

    pub fn schedule(self: &Arc<Self>, account_id: &str) {
        self.schedule_with_delay(account_id.to_string(), CLOSE_DELAY);
    }

    /// 浏览器关闭后按 Profile 路径调度。ChatGPT 账号由队列与关闭网页触发，这里只处理其余三类。
    pub fn schedule_path(self: &Arc<Self>, profile_path: &std::path::Path) {
        if let Some((kind, name)) = self.profiles.classify_profile_path(profile_path) {
            if kind != ProfileKind::Chatgpt {
                self.schedule_with_delay(owned_key(kind, &name), self.close_delay);
            }
        }
    }

    pub fn schedule_with_delay(self: &Arc<Self>, account_id: String, delay: Duration) {
        if account_id.trim().is_empty() {
            return;
        }
        {
            let mut st = self.lock_state();
            if st.stopped {
                return;
            }
            if st.paused {
                st.deferred.insert(account_id);
                return;
            }
            if !st.scheduled.insert(account_id.clone()) {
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
                let retry_delays = svc.busy_retry_delays.clone();
                let mut retries = retry_delays.iter();
                loop {
                    let outcome = {
                        let _serial = svc.serial_lock.lock().await;
                        if cancel.is_cancelled() {
                            break;
                        }
                        svc.run_now(&account_id, false).await
                    };
                    if outcome == "cancelled" && !cancel.is_cancelled() {
                        // 被暂停打断：记下来，恢复后补做，而不是就此丢掉。
                        let mut st = svc.lock_state();
                        if !st.stopped {
                            st.deferred.insert(account_id.clone());
                        }
                        break;
                    }
                    if outcome != "busy" || parse_owned_key(&account_id).is_none() {
                        break;
                    }
                    let Some(wait) = retries.next() else { break };
                    tokio::select! {
                        _ = tokio::time::sleep(*wait) => {}
                        _ = cancel.cancelled() => break,
                    }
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
        if let Some((kind, name)) = parse_owned_key(account_id) {
            return self.run_owned(account_id, kind, name).await;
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

impl ProfileMaintenanceService {
    async fn run_owned(&self, key: &str, kind: ProfileKind, name: String) -> &'static str {
        let _active_guard = ActiveCounterGuard::new(&self.active_tx);
        let profiles = Arc::clone(&self.profiles);
        let outcome = tokio::task::spawn_blocking(move || -> &'static str {
            let inspected = match profiles.inspect_owned_cache(kind, &name) {
                Ok(report) => report,
                Err(_) => return "error",
            };
            if inspected.missing {
                return "missing";
            }
            if inspected.cache_bytes <= PROFILE_CACHE_LIMIT_BYTES {
                return "below-limit";
            }
            match profiles.clean_owned_cache(kind, &name) {
                Ok(_) => "cleaned",
                Err(err) if matches!(err.code, codes::RESOURCE_BUSY | codes::PROFILE_IN_USE) => {
                    "busy"
                }
                Err(_) => "error",
            }
        })
        .await
        .unwrap_or("error");
        // 占用中不记冷却：关窗后会再次触发，届时应当能清理。
        if outcome != "busy" {
            self.lock_state()
                .last_checked_at
                .insert(key.to_string(), Instant::now());
        }
        outcome
    }
}

const OWNED_KEY_PREFIX: &str = "profile:";

fn owned_key(kind: ProfileKind, name: &str) -> String {
    format!("{OWNED_KEY_PREFIX}{}:{name}", kind.as_str())
}

fn parse_owned_key(key: &str) -> Option<(ProfileKind, String)> {
    let rest = key.strip_prefix(OWNED_KEY_PREFIX)?;
    let (kind, name) = rest.split_once(':')?;
    Some((ProfileKind::parse(kind)?, name.to_string()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_keys_roundtrip_and_never_collide_with_account_ids() {
        let key = owned_key(ProfileKind::Icloud, "icloud_abc");
        assert_eq!(
            parse_owned_key(&key),
            Some((ProfileKind::Icloud, "icloud_abc".to_string()))
        );
        // ChatGPT 账号 ID 不会被误认成其它类型的 Profile。
        assert_eq!(parse_owned_key("acc_123"), None);
        assert_eq!(parse_owned_key("profile:unknown:x"), None);
    }

    /// 关闭事件到达时所属功能可能还显示占用；必须稍后重试，而不是等下一次关闭。
    #[tokio::test]
    async fn busy_owned_profile_is_retried_after_close() {
        use crate::profile::storage::{OwnerSources, ProfileOwner, ProfileOwners};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let dir =
            std::env::temp_dir().join(format!("keeper-maint-{}", uuid::Uuid::new_v4().simple()));
        let cache = dir.join("do-profiles/doacc_a/Default/Cache/data_1");
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, vec![0u8; (PROFILE_CACHE_LIMIT_BYTES + 1) as usize]).unwrap();

        let repo = Arc::new(Mutex::new(KeeperRepository::open_in_memory(None).unwrap()));
        {
            let r = repo.lock().unwrap();
            r.update_settings(&crate::dto::AppSettingsPatch {
                profile_auto_clean_enabled: Some(true),
                ..Default::default()
            })
            .unwrap();
        }
        let sealing = SealingBox::from_master_key(&crate::storage::sealing::MasterKey::generate());
        let locks = Arc::new(AccountLockRegistry::new());
        let busy = Arc::new(AtomicBool::new(true));
        let checks = Arc::new(AtomicU32::new(0));
        let (b, c) = (Arc::clone(&busy), Arc::clone(&checks));
        let pm = Arc::new(
            ProfileManager::new(dir.clone(), Arc::clone(&locks)).with_owner_sources(OwnerSources {
                owners: Arc::new(|| {
                    Ok(ProfileOwners {
                        do_accounts: vec![ProfileOwner {
                            id: "doacc_a".into(),
                            label: "DO A".into(),
                            dir_name: "doacc_a".into(),
                        }],
                        ..Default::default()
                    })
                }),
                busy: Arc::new(move |_kind, owner| {
                    if owner.is_some() {
                        c.fetch_add(1, Ordering::SeqCst);
                    }
                    owner.is_some() && b.load(Ordering::SeqCst)
                }),
            }),
        );
        let svc = ProfileMaintenanceService::with_test_delays(
            ProfileMaintenanceService::new(repo, sealing, locks, pm),
            Duration::from_millis(10),
            vec![Duration::from_millis(50); 3],
        );
        svc.schedule_path(&dir.join("do-profiles").join("doacc_a"));

        // 第一次检查时仍占用
        for _ in 0..200 {
            if checks.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(cache.exists());
        // 会话随后撤销，重试应当清掉缓存
        busy.store(false, Ordering::SeqCst);
        for _ in 0..400 {
            if !cache.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        svc.stop();
        let cleaned = !cache.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(cleaned, "占用解除后必须在重试中完成清理");
    }

    /// 准备更新时会暂停维护；暂停期间到期的检查必须在恢复后补做，不能就此丢掉。
    #[tokio::test]
    async fn checks_during_pause_run_after_resume() {
        let dir =
            std::env::temp_dir().join(format!("keeper-maint-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("icloud-profiles").join("icloud_a")).unwrap();
        let repo = Arc::new(Mutex::new(KeeperRepository::open_in_memory(None).unwrap()));
        repo.lock()
            .unwrap()
            .update_settings(&crate::dto::AppSettingsPatch {
                profile_auto_clean_enabled: Some(true),
                ..Default::default()
            })
            .unwrap();
        let sealing = SealingBox::from_master_key(&crate::storage::sealing::MasterKey::generate());
        let locks = Arc::new(AccountLockRegistry::new());
        let pm = Arc::new(ProfileManager::new(dir.clone(), Arc::clone(&locks)));
        let svc = ProfileMaintenanceService::with_test_delays(
            ProfileMaintenanceService::new(repo, sealing, locks, pm),
            Duration::from_millis(10),
            vec![Duration::from_millis(10)],
        );
        svc.pause();
        svc.schedule_path(&dir.join("icloud-profiles").join("icloud_a"));
        let key = owned_key(ProfileKind::Icloud, "icloud_a");
        assert_eq!(svc.deferred_count(), 1);
        assert!(!svc.lock_state().scheduled.contains(&key));
        svc.resume();
        assert_eq!(svc.deferred_count(), 0);
        let mut checked = false;
        for _ in 0..200 {
            if svc.lock_state().last_checked_at.contains_key(&key) {
                checked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        svc.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(checked, "恢复后必须补做暂停期间的检查");
    }

    #[tokio::test]
    async fn closed_browser_run_schedules_owned_profile_check() {
        let dir =
            std::env::temp_dir().join(format!("keeper-maint-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("icloud-profiles").join("icloud_a")).unwrap();
        let repo = Arc::new(Mutex::new(KeeperRepository::open_in_memory(None).unwrap()));
        let sealing = SealingBox::from_master_key(&crate::storage::sealing::MasterKey::generate());
        let locks = Arc::new(AccountLockRegistry::new());
        let pm = Arc::new(ProfileManager::new(dir.clone(), Arc::clone(&locks)));
        let svc = ProfileMaintenanceService::new(repo, sealing, locks, pm);
        let (tx, _) = broadcast::channel(16);
        svc.watch_browser_runs(tx.subscribe());
        assert!(svc.is_watching_browser_runs());

        let profile_path = dir.join("icloud-profiles").join("icloud_a");
        tx.send(CoreEvent::new(
            "browserRun.changed",
            serde_json::json!({
                "state": "closed",
                "profilePath": profile_path.to_string_lossy(),
            }),
        ))
        .unwrap();
        let key = owned_key(ProfileKind::Icloud, "icloud_a");
        let mut seen = false;
        for _ in 0..50 {
            if svc.lock_state().scheduled.contains(&key) {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        svc.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(seen, "浏览器关闭后必须调度该 Profile 的缓存检查");
    }
}
