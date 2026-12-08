//! 全局资源槽位与错峰启动许可管理器（对齐 `src/application/resourceSlots.js`）。
//!
//! 严格维持全局资源偏序：**工作槽 < 账号锁 < Chrome 槽**，反向释放，彻底消除死锁环：
//! - 后台队列任务：工作槽 → 账号锁（try-lock）→ Chrome 槽（后台队列）
//! - 交互任务（登录 / 打开网页 / 临时窗口 / iCloud）：账号锁 → Chrome 槽（交互优先 FIFO）
//! - Profile 维护：仅账号锁

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use crate::dto::SlotUsageDto;
use crate::error::{codes, CoreError};

pub const DEFAULT_WORK_SLOTS: usize = 4;
pub const DEFAULT_CHROME_SLOTS: usize = 4;
pub const DEFAULT_LAUNCH_INTERVAL_MS: u64 = 1_000;

struct SlotWaiter {
    tx: oneshot::Sender<ChromeSlotGuard>,
    label: Option<String>,
}

struct SlotState {
    work_used: usize,
    work_limit: usize,
    chrome_used: usize,
    chrome_limit: usize,
    admission_paused: bool,
    interactive_waiters: VecDeque<SlotWaiter>,
    background_waiters: VecDeque<SlotWaiter>,
}

#[derive(Debug, Clone)]
pub struct SlotSnapshot {
    pub work_slots: SlotUsageDto,
    pub chrome_slots: SlotUsageDto,
    pub interactive_waiting: usize,
    pub background_waiting: usize,
    pub admission_paused: bool,
}

/// 持有工作槽的 RAII 守卫；Drop 时归还工作槽并广播释放事件唤醒后台队列。
pub struct WorkSlotGuard {
    state: Arc<Mutex<SlotState>>,
    work_freed_tx: broadcast::Sender<()>,
    released: bool,
}

impl WorkSlotGuard {
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Ok(mut guard) = self.state.lock() {
            guard.work_used = guard.work_used.saturating_sub(1);
        }
        let _ = self.work_freed_tx.send(());
    }
}

impl Drop for WorkSlotGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

/// 持有 Chrome 槽的 RAII 守卫；Drop 时归还槽位并优先唤醒交互队列等待者。
pub struct ChromeSlotGuard {
    label: Option<String>,
    state: Arc<Mutex<SlotState>>,
    released: bool,
}

impl ChromeSlotGuard {
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        release_chrome_slot_and_pump(&self.state);
    }
}

impl Drop for ChromeSlotGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn release_chrome_slot_and_pump(state: &Arc<Mutex<SlotState>>) {
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.chrome_used = guard.chrome_used.saturating_sub(1);

    while guard.chrome_used < guard.chrome_limit {
        // 交互优先：先唤醒交互 FIFO 队列，队列为空才轮到后台任务
        let next = guard
            .interactive_waiters
            .pop_front()
            .or_else(|| guard.background_waiters.pop_front());
        let Some(waiter) = next else {
            break;
        };
        // 直接把带 Drop 归还语义的 ChromeSlotGuard 放进 oneshot 通道：
        // 若接收端在下次 poll 前被丢弃/取消，通道析构会自动 Drop 该守卫并归还槽位；
        // 若通道已关闭发送失败，先置 released=true 再丢弃以避免同线程锁重入。
        let slot_guard = ChromeSlotGuard {
            label: waiter.label,
            state: Arc::clone(state),
            released: false,
        };
        match waiter.tx.send(slot_guard) {
            Ok(()) => {
                guard.chrome_used += 1;
            }
            Err(mut returned) => {
                returned.released = true;
            }
        }
    }
}

pub struct SlotManager {
    state: Arc<Mutex<SlotState>>,
    work_freed_tx: broadcast::Sender<()>,
    launch_interval: Duration,
    next_launch_at: AsyncMutex<Option<Instant>>,
}

impl Default for SlotManager {
    fn default() -> Self {
        Self::new(
            DEFAULT_WORK_SLOTS,
            DEFAULT_CHROME_SLOTS,
            Duration::from_millis(DEFAULT_LAUNCH_INTERVAL_MS),
        )
    }
}

impl SlotManager {
    pub fn new(work_limit: usize, chrome_limit: usize, launch_interval: Duration) -> Self {
        let (work_freed_tx, _) = broadcast::channel(64);
        Self {
            state: Arc::new(Mutex::new(SlotState {
                work_used: 0,
                work_limit: work_limit.max(1),
                chrome_used: 0,
                chrome_limit: chrome_limit.max(1),
                admission_paused: false,
                interactive_waiters: VecDeque::new(),
                background_waiters: VecDeque::new(),
            })),
            work_freed_tx,
            launch_interval,
            next_launch_at: AsyncMutex::new(None),
        }
    }

    pub fn subscribe_work_freed(&self) -> broadcast::Receiver<()> {
        self.work_freed_tx.subscribe()
    }

    pub fn pause_admission(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.admission_paused = true;
    }

    pub fn resume_admission(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.admission_paused = false;
        drop(guard);
        let _ = self.work_freed_tx.send(());
    }

    pub fn work_slots_available(&self) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !guard.admission_paused && guard.work_used < guard.work_limit
    }

    pub fn snapshot(&self) -> SlotSnapshot {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        SlotSnapshot {
            work_slots: SlotUsageDto {
                used: guard.work_used as u32,
                limit: guard.work_limit as u32,
            },
            chrome_slots: SlotUsageDto {
                used: guard.chrome_used as u32,
                limit: guard.chrome_limit as u32,
            },
            interactive_waiting: guard.interactive_waiters.len(),
            background_waiting: guard.background_waiters.len(),
            admission_paused: guard.admission_paused,
        }
    }

    pub fn try_acquire_work_slot(&self) -> Option<WorkSlotGuard> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.admission_paused || guard.work_used >= guard.work_limit {
            return None;
        }
        guard.work_used += 1;
        Some(WorkSlotGuard {
            state: Arc::clone(&self.state),
            work_freed_tx: self.work_freed_tx.clone(),
            released: false,
        })
    }

    /// 申请 Chrome 槽位；`interactive = true` 严格优先于后台等待队列。
    pub async fn acquire_chrome_slot(
        &self,
        interactive: bool,
        cancel: &CancellationToken,
        label: Option<String>,
    ) -> Result<ChromeSlotGuard, CoreError> {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
        }

        let rx_opt = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let can_take_now =
                guard.chrome_used < guard.chrome_limit && guard.interactive_waiters.is_empty();
            if can_take_now {
                guard.chrome_used += 1;
                None
            } else {
                let (tx, rx) = oneshot::channel();
                let waiter = SlotWaiter {
                    tx,
                    label: label.clone(),
                };
                if interactive {
                    guard.interactive_waiters.push_back(waiter);
                } else {
                    guard.background_waiters.push_back(waiter);
                }
                Some(rx)
            }
        };

        let Some(mut rx) = rx_opt else {
            return Ok(ChromeSlotGuard {
                label,
                state: Arc::clone(&self.state),
                released: false,
            });
        };

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // 即使通道内此时已有已发送的 ChromeSlotGuard，离开作用域时 rx 析构也会自动 Drop 它并归还槽位。
                Err(CoreError::new(codes::CANCELLED, "操作已取消", false))
            }
            res = &mut rx => {
                match res {
                    Ok(slot_guard) => Ok(slot_guard),
                    Err(_) => Err(CoreError::new(codes::CANCELLED, "操作已取消", false)),
                }
            }
        }
    }

    /// 全局 Chrome 启动错峰许可，避免多个实例同时冷启动造成磁盘与 CPU 瞬时尖峰。
    pub async fn await_launch_permit(&self, cancel: &CancellationToken) -> Result<(), CoreError> {
        if self.launch_interval.is_zero() {
            return if cancel.is_cancelled() {
                Err(CoreError::new(codes::CANCELLED, "操作已取消", false))
            } else {
                Ok(())
            };
        }
        loop {
            if cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
            }
            let wait_until = {
                let mut next_guard = self.next_launch_at.lock().await;
                let now = Instant::now();
                match *next_guard {
                    None => {
                        *next_guard = Some(now + self.launch_interval);
                        None
                    }
                    Some(earliest) if now >= earliest => {
                        *next_guard = Some(now + self.launch_interval);
                        None
                    }
                    Some(earliest) => Some(earliest),
                }
            };
            let Some(deadline) = wait_until else {
                return Ok(());
            };
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                _ = cancel.cancelled() => {
                    return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interactive_waiter_precedes_background_waiters_and_cancellation_does_not_leak() {
        let slots = Arc::new(SlotManager::new(2, 1, Duration::ZERO));
        let cancel = CancellationToken::new();

        let first = slots
            .acquire_chrome_slot(false, &cancel, Some("first".into()))
            .await
            .unwrap();
        assert_eq!(slots.snapshot().chrome_slots.used, 1);

        let bg_slots = Arc::clone(&slots);
        let bg_cancel = CancellationToken::new();
        let bg_cancel_clone = bg_cancel.clone();
        let bg_task = tokio::spawn(async move {
            bg_slots
                .acquire_chrome_slot(false, &bg_cancel_clone, Some("bg".into()))
                .await
        });

        // 等待后台任务进入等待队列
        tokio::time::sleep(Duration::from_millis(20)).await;

        let int_slots = Arc::clone(&slots);
        let int_cancel = CancellationToken::new();
        let int_task = tokio::spawn(async move {
            int_slots
                .acquire_chrome_slot(true, &int_cancel, Some("interactive".into()))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(slots.snapshot().background_waiting, 1);
        assert_eq!(slots.snapshot().interactive_waiting, 1);

        // 释放首槽 -> 交互任务必须先拿到
        drop(first);
        let int_guard = tokio::time::timeout(Duration::from_secs(1), int_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(int_guard.label(), Some("interactive"));
        assert!(!bg_task.is_finished(), "交互任务持槽期间后台任务不得插队");

        // 取消后台等待者，确认释放交互槽后 chrome_used 回到 0（零泄漏）
        bg_cancel.cancel();
        let bg_res = bg_task.await.unwrap();
        assert!(bg_res.is_err());
        drop(int_guard);
        assert_eq!(slots.snapshot().chrome_slots.used, 0);
    }

    #[tokio::test]
    async fn dropped_waiter_after_permit_delivered_before_next_poll_does_not_leak_slot() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let slots = Arc::new(SlotManager::new(2, 1, Duration::ZERO));
        let cancel = CancellationToken::new();

        // 1. 占满唯一 Chrome 槽
        let first = slots
            .acquire_chrome_slot(false, &cancel, Some("first".into()))
            .await
            .unwrap();
        assert_eq!(slots.snapshot().chrome_slots.used, 1);

        // 2. 手动仅 poll 一次等待 Future，使其登记进 background_waiters 并挂在 rx.await 上
        let mut waiter_fut =
            Box::pin(slots.acquire_chrome_slot(false, &cancel, Some("never-polled-again".into())));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(waiter_fut.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(slots.snapshot().background_waiting, 1);

        // 3. 释放首槽 -> 许可已通过通道交付并占用 chrome_used=1
        drop(first);
        assert_eq!(slots.snapshot().background_waiting, 0);
        assert_eq!(slots.snapshot().chrome_slots.used, 1);

        // 4. 在不再次 poll 等待者的情况下直接丢弃 Future -> 通道内的 RAII ChromeSlotGuard 自动归还槽位
        drop(waiter_fut);
        assert_eq!(
            slots.snapshot().chrome_slots.used,
            0,
            "已交付但未再次 poll 的等待者被丢弃后绝不能永久占槽"
        );

        // 5. 新申请必须立即拿到槽位
        let next = tokio::time::timeout(
            Duration::from_millis(200),
            slots.acquire_chrome_slot(false, &cancel, Some("next".into())),
        )
        .await
        .expect("槽位归还后后续申请必须立刻成功")
        .unwrap();
        drop(next);
        assert_eq!(slots.snapshot().chrome_slots.used, 0);
    }
}
