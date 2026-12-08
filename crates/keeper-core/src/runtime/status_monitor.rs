//! 后台状态巡检定时器服务（对齐 `src/statusMonitor.js`）。
//!
//! 仅维护单一定时器，到期时把非忙碌/非长驻窗口的账号提交到统一 `BackgroundQueue` 后立即返回，
//! 并发控制与重入去重完全交由 `BackgroundQueue` + `SlotManager` 承担。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::browser::locks::AccountLockRegistry;
use crate::runtime::queue::{
    BackgroundQueue, DedupeParams, QueueSubmitRequest, WorkKind, WorkSource,
};
use crate::storage::repository::KeeperRepository;

struct MonitorState {
    generation: u64,
    task: Option<JoinHandle<()>>,
}

pub struct StatusMonitorService {
    repo: Arc<Mutex<KeeperRepository>>,
    locks: Arc<AccountLockRegistry>,
    queue: Arc<BackgroundQueue>,
    state: Mutex<MonitorState>,
}

impl StatusMonitorService {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        locks: Arc<AccountLockRegistry>,
        queue: Arc<BackgroundQueue>,
    ) -> Arc<Self> {
        Arc::new(Self {
            repo,
            locks,
            queue,
            state: Mutex::new(MonitorState {
                generation: 0,
                task: None,
            }),
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, MonitorState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 执行一次巡检投递：跳过已被窗口长驻或正忙的账号，把其余账号提交到统一队列。
    pub fn tick(&self) -> usize {
        let account_ids = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.list_all_account_ids().ok())
            .unwrap_or_default();
        let mut enqueued = 0;
        for account_id in account_ids {
            if self.locks.is_held(&account_id) || self.locks.is_busy(&account_id) {
                continue;
            }
            if self
                .queue
                .submit(QueueSubmitRequest {
                    account_id,
                    work_kind: WorkKind::StatusCheck,
                    dedupe_params: DedupeParams {
                        capture_access_token: true,
                        ..Default::default()
                    },
                    source: WorkSource::Background,
                    operation_kind: Some("account-status-refresh".into()),
                    message: Some("等待状态巡检".into()),
                })
                .is_ok()
            {
                enqueued += 1;
            }
        }
        enqueued
    }

    pub fn start(self: &Arc<Self>) {
        self.reset(true);
    }

    /// 设置更新后重算下一次周期，不立即触发首次巡检。
    pub fn restart(self: &Arc<Self>) {
        self.reset(false);
    }

    pub fn stop(&self) -> bool {
        let task = {
            let mut st = self.lock_state();
            st.generation += 1;
            st.task.take()
        };
        if let Some(handle) = task {
            handle.abort();
            true
        } else {
            false
        }
    }

    fn reset(self: &Arc<Self>, is_startup: bool) {
        let settings = self.repo.lock().ok().and_then(|r| r.get_settings().ok());
        let Some(settings) = settings else {
            return;
        };

        let run_immediately = is_startup && settings.status_check_on_startup;
        if !settings.status_check_enabled {
            let _ = self.stop();
            if run_immediately {
                let _ = self.tick();
            }
            return;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // 无 Tokio 运行时上下文时保留既有定时任务，避免先停掉运行中巡检却无法重建。
            return;
        };

        let _ = self.stop();
        if run_immediately {
            let _ = self.tick();
        }
        let minutes = settings.status_check_minutes.max(1.0);
        let interval = Duration::from_secs_f64(minutes * 60.0);

        let generation = {
            let mut st = self.lock_state();
            st.generation += 1;
            st.generation
        };
        let svc = Arc::clone(self);
        let task = handle.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let active = { svc.lock_state().generation == generation };
                if !active {
                    break;
                }
                let _ = svc.tick();
            }
        });
        let mut st = self.lock_state();
        if st.generation == generation {
            st.task = Some(task);
        } else {
            task.abort();
        }
    }
}
