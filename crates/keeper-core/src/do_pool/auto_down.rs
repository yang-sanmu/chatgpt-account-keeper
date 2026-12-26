//! DO 节点池定时一键全删停费调度器（支持多个每日本地固定时间 + 一次性倒计时）。
//!
//! 关键不变量：
//! - 后台协程仅持有 `Weak<KeeperCore>`，不阻碍停机/自更新释放核心与 SQLite 文件句柄；
//! - 睡眠步长上限 30 秒并按真实系统时钟重算，免疫 Windows 休眠/睡眠期间单调时钟停摆与系统校时漂移；
//! - 到点时若与同步/拉起/构建快照等 DO 任务冲突，进入有界等待重试态（最长 15 分钟，按单调时钟计时），
//!   并在任意 DO 任务租约释放时立刻唤醒补执行，绝不静默丢弃停费指令；
//! - 冲突等待期间支持独立取消倒计时或移除特定固定时间点，并同步刷新 `waiting_busy_retry` 状态，零竞态闪烁；
//! - 固定时间若因系统长时间休眠错过超过 15 分钟，记为 `missed` 并顺延至下一周期，避免久后突然误删。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use jiff::Timestamp;

use super::manager::ScheduledDownMeta;
use super::model::{
    DoPoolAutoDownCountdownInput, DoPoolAutoDownScheduleInput, DoPoolAutoDownState, DoPoolDownInput,
};
use super::store::RawDoAutoDownRow;
use crate::error::{codes, CoreError};
use crate::runtime::{format_epoch_ms_iso, now_epoch_ms, parse_iso_epoch_ms};
use crate::KeeperCore;

/// 睡眠切片上限：防止 Windows 休眠暂停 monotonic clock 导致到点延误。
const MAX_SLEEP_SLICE: Duration = Duration::from_secs(30);
/// 冲突任务（如同步/拉起/构建快照）占用期间的轮询重试间隔（同时也会在租约释放时被 Notify 立即唤醒）。
const BUSY_RETRY_POLL: Duration = Duration::from_secs(5);
/// 冲突任务最长等待补执行窗口（15 分钟，按单调时钟计量，不受 NTP 校时干扰）。
const MAX_BUSY_RETRY_WINDOW: Duration = Duration::from_secs(15 * 60);
/// 应用持续运行期间因系统短时休眠导致固定时间晚到的最大宽限窗口（15 分钟）。
const FIXED_MISSED_GRACE_MS: i64 = 15 * 60_000;
/// 检测到系统时间向回跳变超过 1 分钟时，重新布防当日固定时间。
const CLOCK_BACKWARD_THRESHOLD_MS: i64 = 60_000;

pub(crate) fn format_duration_minutes_cn(minutes: u32) -> String {
    if minutes < 60 {
        return format!("{minutes} 分钟");
    }
    let days = minutes / (24 * 60);
    let rem_after_days = minutes % (24 * 60);
    let hours = rem_after_days / 60;
    let mins = rem_after_days % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days} 天"));
    }
    if hours > 0 {
        parts.push(format!("{hours} 小时"));
    }
    if mins > 0 {
        parts.push(format!("{mins} 分钟"));
    }
    parts.join(" ")
}

fn parse_hhmm(slot: &str) -> Option<(i8, i8)> {
    let (h, m) = slot.split_once(':')?;
    let hour: i8 = h.parse().ok()?;
    let minute: i8 = m.parse().ok()?;
    if (0..=23).contains(&hour) && (0..=59).contains(&minute) {
        Some((hour, minute))
    } else {
        None
    }
}

/// 按指定时区计算严格晚于 `after_ms` 的下一次固定时间点 `(epoch_ms, "HH:MM")`。
pub(crate) fn compute_next_fixed_occurrence(
    fixed_times: &[String],
    after_ms: i64,
    tz: &TimeZone,
) -> Option<(i64, String)> {
    if fixed_times.is_empty() {
        return None;
    }
    let after_ts = Timestamp::from_millisecond(after_ms).ok()?;
    let zoned_now = after_ts.to_zoned(tz.clone());
    let d0 = zoned_now.date();
    let d1 = d0.tomorrow().ok();
    let d2 = d1.and_then(|d| d.tomorrow().ok());
    let dates = [Some(d0), d1, d2];

    let mut best: Option<(i64, String)> = None;
    for date in dates.into_iter().flatten() {
        for slot in fixed_times {
            let Some((hour, minute)) = parse_hhmm(slot) else {
                continue;
            };
            let dt = date.at(hour, minute, 0, 0);
            let Ok(cand_zoned) = tz.to_zoned(dt) else {
                continue;
            };
            let cand_ms = cand_zoned.timestamp().as_millisecond();
            if cand_ms > after_ms {
                let replace = match &best {
                    None => true,
                    Some((best_ms, best_slot)) => {
                        cand_ms < *best_ms || (cand_ms == *best_ms && slot < best_slot)
                    }
                };
                if replace {
                    best = Some((cand_ms, slot.clone()));
                }
            }
        }
    }
    best
}

pub(crate) fn build_auto_down_state(
    row: &RawDoAutoDownRow,
    now_ms: i64,
    tz: &TimeZone,
    waiting_busy_retry: bool,
) -> DoPoolAutoDownState {
    let next_fixed = if row.fixed_times_enabled && !row.fixed_times.is_empty() {
        compute_next_fixed_occurrence(&row.fixed_times, now_ms, tz)
    } else {
        None
    };
    let next_fixed_at = next_fixed.as_ref().map(|(ms, _)| format_epoch_ms_iso(*ms));
    let next_fixed_slot = next_fixed.as_ref().map(|(_, slot)| slot.clone());

    let countdown_target_ms = row
        .countdown_target_at
        .as_deref()
        .and_then(parse_iso_epoch_ms);
    let countdown_active = countdown_target_ms.is_some();

    let (next_run_at, next_run_kind) = match (countdown_target_ms, next_fixed.as_ref()) {
        (Some(c_ms), Some((f_ms, _))) => {
            if c_ms <= *f_ms {
                (
                    row.countdown_target_at.clone(),
                    Some("countdown".to_string()),
                )
            } else {
                (next_fixed_at.clone(), Some("fixed_time".to_string()))
            }
        }
        (Some(_), None) => (
            row.countdown_target_at.clone(),
            Some("countdown".to_string()),
        ),
        (None, Some(_)) => (next_fixed_at.clone(), Some("fixed_time".to_string())),
        (None, None) => (None, None),
    };

    DoPoolAutoDownState {
        fixed_times_enabled: row.fixed_times_enabled,
        fixed_times: row.fixed_times.clone(),
        countdown_active,
        countdown_duration_minutes: row.countdown_duration_minutes,
        countdown_target_at: row.countdown_target_at.clone(),
        include_temp_mothers: row.include_temp_mothers,
        remove_imported_proxies: row.remove_imported_proxies,
        next_fixed_at,
        next_fixed_slot,
        next_run_at,
        next_run_kind,
        waiting_busy_retry,
        last_triggered_at: row.last_triggered_at.clone(),
        last_trigger_kind: row.last_trigger_kind.clone(),
        last_trigger_label: row.last_trigger_label.clone(),
        last_status: row.last_status.clone(),
        last_summary: row.last_summary.clone(),
        last_run_id: row.last_run_id.clone(),
        updated_at: row.updated_at.clone(),
    }
}

/// 冲突等待中的定时停费触发项。
///
/// `fixed_slot` 与 `countdown_target_iso` 独立追踪：
/// 若同时触发的两者中仅有一方被用户取消/关闭，可精准降级保留另一方，绝不误删也绝不漏删。
#[derive(Debug, Clone)]
pub(crate) struct PendingAutoDownTrigger {
    pub fixed_slot: Option<String>,
    pub countdown_target_iso: Option<String>,
    pub countdown_duration_minutes: Option<u32>,
    pub include_temp_mothers: bool,
    pub remove_imported_proxies: bool,
    pub first_attempt: Instant,
}

impl PendingAutoDownTrigger {
    pub(crate) fn kind(&self) -> &'static str {
        if self.fixed_slot.is_some() {
            "fixed_time"
        } else {
            "countdown"
        }
    }

    pub(crate) fn label(&self) -> String {
        match (&self.fixed_slot, &self.countdown_target_iso) {
            (Some(slot), Some(_)) => format!("固定时间 {slot} + 倒计时"),
            (Some(slot), None) => format!("固定时间 {slot}"),
            (None, Some(_)) => self
                .countdown_duration_minutes
                .map(|m| format!("倒计时 {}", format_duration_minutes_cn(m)))
                .unwrap_or_else(|| "倒计时停费".into()),
            (None, None) => "定时停费".into(),
        }
    }

    /// 按最新持久化配置对账，返回是否仍有有效待执行来源。
    pub(crate) fn reconcile(
        &mut self,
        fixed_times_enabled: bool,
        fixed_times: &[String],
        countdown_target_at: Option<&str>,
    ) -> bool {
        if let Some(ref slot) = self.fixed_slot {
            if !fixed_times_enabled || !fixed_times.iter().any(|t| t == slot) {
                self.fixed_slot = None;
            }
        }
        if let Some(ref expected) = self.countdown_target_iso {
            if countdown_target_at != Some(expected.as_str()) {
                self.countdown_target_iso = None;
                self.countdown_duration_minutes = None;
            }
        }
        self.fixed_slot.is_some() || self.countdown_target_iso.is_some()
    }
}

impl KeeperCore {
    pub fn do_pool_auto_down_state(&self) -> Result<DoPoolAutoDownState, CoreError> {
        let row = self.lock_repo()?.do_pool_auto_down_raw()?;
        let tz = TimeZone::system();
        Ok(build_auto_down_state(
            &row,
            now_epoch_ms(),
            &tz,
            self.do_pool.is_auto_down_waiting_retry(),
        ))
    }

    pub fn do_pool_save_auto_down_schedule(
        self: &Arc<Self>,
        input: DoPoolAutoDownScheduleInput,
    ) -> Result<DoPoolAutoDownState, CoreError> {
        self.ensure_not_draining()?;
        let row = self.lock_repo()?.do_pool_save_auto_down_schedule(input)?;
        self.do_pool.reconcile_auto_down_pending(
            row.fixed_times_enabled,
            &row.fixed_times,
            row.countdown_target_at.as_deref(),
        );
        self.start_do_pool_auto_down_scheduler();
        self.do_pool.notify_auto_down();
        self.emit_do_pool_changed();
        let tz = TimeZone::system();
        Ok(build_auto_down_state(
            &row,
            now_epoch_ms(),
            &tz,
            self.do_pool.is_auto_down_waiting_retry(),
        ))
    }

    pub fn do_pool_start_auto_down_countdown(
        self: &Arc<Self>,
        input: DoPoolAutoDownCountdownInput,
    ) -> Result<DoPoolAutoDownState, CoreError> {
        self.ensure_not_draining()?;
        if !(1..=10_080).contains(&input.duration_minutes) {
            return Err(CoreError::validation(
                "倒计时时长需在 1 分钟至 7 天（10080 分钟）之间",
            ));
        }
        let now_ms = now_epoch_ms();
        let target_ms = now_ms.saturating_add(i64::from(input.duration_minutes) * 60_000);
        let target_iso = format_epoch_ms_iso(target_ms);
        let row = self.lock_repo()?.do_pool_start_auto_down_countdown(
            input.duration_minutes,
            &target_iso,
            input.include_temp_mothers,
            input.remove_imported_proxies,
        )?;
        self.do_pool.reconcile_auto_down_pending(
            row.fixed_times_enabled,
            &row.fixed_times,
            row.countdown_target_at.as_deref(),
        );
        self.start_do_pool_auto_down_scheduler();
        self.do_pool.notify_auto_down();
        self.emit_do_pool_changed();
        let tz = TimeZone::system();
        Ok(build_auto_down_state(
            &row,
            now_ms,
            &tz,
            self.do_pool.is_auto_down_waiting_retry(),
        ))
    }

    pub fn do_pool_cancel_auto_down_countdown(
        self: &Arc<Self>,
    ) -> Result<DoPoolAutoDownState, CoreError> {
        self.ensure_not_draining()?;
        let row = self.lock_repo()?.do_pool_cancel_auto_down_countdown()?;
        self.do_pool.reconcile_auto_down_pending(
            row.fixed_times_enabled,
            &row.fixed_times,
            row.countdown_target_at.as_deref(),
        );
        self.do_pool.notify_auto_down();
        self.emit_do_pool_changed();
        let tz = TimeZone::system();
        Ok(build_auto_down_state(
            &row,
            now_epoch_ms(),
            &tz,
            self.do_pool.is_auto_down_waiting_retry(),
        ))
    }

    #[cfg(test)]
    pub(crate) fn do_pool_start_auto_down_countdown_at_ms_for_test(
        self: &Arc<Self>,
        duration_minutes: u32,
        target_ms: i64,
        include_temp_mothers: Option<bool>,
        remove_imported_proxies: Option<bool>,
        api_base_override: Option<String>,
    ) -> Result<DoPoolAutoDownState, CoreError> {
        self.ensure_not_draining()?;
        let target_iso = format_epoch_ms_iso(target_ms);
        let row = self.lock_repo()?.do_pool_start_auto_down_countdown(
            duration_minutes,
            &target_iso,
            include_temp_mothers,
            remove_imported_proxies,
        )?;
        self.do_pool.reconcile_auto_down_pending(
            row.fixed_times_enabled,
            &row.fixed_times,
            row.countdown_target_at.as_deref(),
        );
        self.start_do_pool_auto_down_scheduler_inner(api_base_override);
        self.do_pool.notify_auto_down();
        self.emit_do_pool_changed();
        let tz = TimeZone::system();
        Ok(build_auto_down_state(
            &row,
            now_epoch_ms(),
            &tz,
            self.do_pool.is_auto_down_waiting_retry(),
        ))
    }

    /// 启动 DO 节点池定时一键全删停费后台调度协程（幂等；仅持 `Weak<KeeperCore>`）。
    pub fn start_do_pool_auto_down_scheduler(self: &Arc<Self>) {
        self.start_do_pool_auto_down_scheduler_inner(None);
    }

    pub(crate) fn start_do_pool_auto_down_scheduler_inner(
        self: &Arc<Self>,
        api_base_override: Option<String>,
    ) {
        if self.shutdown_cancel.is_cancelled() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .do_pool
            .auto_down_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.do_pool.notify_auto_down();
            return;
        }

        let generation = self
            .do_pool
            .auto_down_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let weak = Arc::downgrade(self);
        let notify = Arc::clone(&self.do_pool.auto_down_notify);
        let started_flag = Arc::clone(&self.do_pool.auto_down_started);
        let gen_counter = Arc::clone(&self.do_pool.auto_down_generation);
        let shutdown = self.shutdown_cancel.clone();

        let task = handle.spawn(async move {
            struct LoopGuard {
                generation: u64,
                gen_counter: Arc<AtomicU64>,
                started: Arc<AtomicBool>,
            }
            impl Drop for LoopGuard {
                fn drop(&mut self) {
                    if self.gen_counter.load(Ordering::SeqCst) == self.generation {
                        self.started.store(false, Ordering::SeqCst);
                    }
                }
            }
            let _guard = LoopGuard {
                generation,
                gen_counter: Arc::clone(&gen_counter),
                started: started_flag,
            };

            run_auto_down_loop(
                weak,
                notify,
                shutdown,
                generation,
                gen_counter,
                api_base_override,
            )
            .await;
        });

        self.do_pool.set_auto_down_task(task);
    }
}

pub(crate) enum DispatchOutcome {
    Done,
    BusyRetry,
    Draining,
}

pub(crate) fn attempt_dispatch_trigger(
    core: &Arc<KeeperCore>,
    trigger: &PendingAutoDownTrigger,
    api_base_override: Option<&str>,
) -> DispatchOutcome {
    if core.is_draining() || core.do_pool.is_auto_down_draining() {
        return DispatchOutcome::Draining;
    }

    // 检查是否存在已配置 API Token 的 DO 账号；若无则记录跳过而非报错重试。
    let has_token_account = core
        .lock_repo()
        .ok()
        .and_then(|r| r.do_accounts_raw().ok())
        .is_some_and(|accs| accs.iter().any(|a| a.has_api_token));
    if !has_token_account {
        if let Ok(repo) = core.lock_repo() {
            let _ = repo.do_pool_record_auto_down_trigger(
                trigger.kind(),
                &trigger.label(),
                "skipped",
                Some("未检测到已配置 API Token 的 DO 账号，已跳过本次定时停费"),
                None,
                trigger.countdown_target_iso.as_deref(),
            );
        }
        core.emit_do_pool_changed();
        return DispatchOutcome::Done;
    }

    let down_input = DoPoolDownInput {
        mode: "by_tag".into(),
        account_ids: Vec::new(),
        tag: None,
        droplets: Vec::new(),
        include_temp_mothers: trigger.include_temp_mothers,
        remove_imported_proxies: trigger.remove_imported_proxies,
    };

    match core.do_pool_start_down_scheduled(
        down_input,
        ScheduledDownMeta {
            trigger_kind: trigger.kind().into(),
            trigger_label: trigger.label(),
            clear_countdown_target: trigger.countdown_target_iso.clone(),
        },
        api_base_override.map(ToString::to_string),
    ) {
        Ok(_op) => DispatchOutcome::Done,
        Err(err) if err.code == codes::AGENT_DRAINING => DispatchOutcome::Draining,
        Err(err) if err.code == codes::CONFLICT || err.code == codes::RESOURCE_BUSY => {
            DispatchOutcome::BusyRetry
        }
        Err(err) => {
            if let Ok(repo) = core.lock_repo() {
                let _ = repo.do_pool_record_auto_down_trigger(
                    trigger.kind(),
                    &trigger.label(),
                    "failed",
                    Some(&format!("定时停费启动失败：{}", err.message)),
                    None,
                    trigger.countdown_target_iso.as_deref(),
                );
            }
            core.emit_do_pool_changed();
            DispatchOutcome::Done
        }
    }
}

async fn run_auto_down_loop(
    weak_core: Weak<KeeperCore>,
    notify: Arc<tokio::sync::Notify>,
    shutdown: tokio_util::sync::CancellationToken,
    generation: u64,
    gen_counter: Arc<AtomicU64>,
    api_base_override: Option<String>,
) {
    let mut armed_fixed: Option<(i64, String)> = None;
    let mut armed_fixed_sig: Option<(bool, Vec<String>)> = None;
    let mut last_seen_now_ms: Option<i64> = None;

    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if shutdown.is_cancelled() || gen_counter.load(Ordering::SeqCst) != generation {
            break;
        }
        let Some(core) = weak_core.upgrade() else {
            break;
        };

        if core.is_draining() || core.do_pool.is_auto_down_draining() {
            drop(core);
            tokio::select! {
                _ = &mut notified => continue,
                _ = shutdown.cancelled() => break,
            }
        }

        let row = match core.lock_repo().and_then(|r| r.do_pool_auto_down_raw()) {
            Ok(r) => r,
            Err(_) => {
                drop(core);
                tokio::select! {
                    _ = tokio::time::sleep(BUSY_RETRY_POLL) => continue,
                    _ = &mut notified => continue,
                    _ = shutdown.cancelled() => break,
                }
            }
        };

        let now_ms = now_epoch_ms();
        let tz = TimeZone::system();

        // 若系统时钟向回跳变超过 1 分钟，强制重新布防当日固定时间。
        let clock_jumped_back = last_seen_now_ms
            .is_some_and(|prev| now_ms.saturating_add(CLOCK_BACKWARD_THRESHOLD_MS) < prev);
        last_seen_now_ms = Some(now_ms);

        // 1. 同步固定时间配置签名；若用户修改了开关/时间列表或时钟回拨，立即重新布防。
        let current_sig = (row.fixed_times_enabled, row.fixed_times.clone());
        if clock_jumped_back || armed_fixed_sig.as_ref() != Some(&current_sig) {
            armed_fixed_sig = Some(current_sig);
            armed_fixed = if row.fixed_times_enabled && !row.fixed_times.is_empty() {
                compute_next_fixed_occurrence(&row.fixed_times, now_ms, &tz)
            } else {
                None
            };
        }

        // 2. 与最新持久化配置对账待重试触发项（精确识别移除单点或仅取消倒计时）。
        if core.do_pool.reconcile_auto_down_pending(
            row.fixed_times_enabled,
            &row.fixed_times,
            row.countdown_target_at.as_deref(),
        ) {
            core.emit_do_pool_changed();
        }

        // 3. 如有待补执行的冲突重试，优先尝试派发（使用 peek 避免并发查询闪烁或复活已取消项）。
        if let Some(mut trigger) = core.do_pool.peek_auto_down_pending() {
            trigger.include_temp_mothers = row.include_temp_mothers;
            trigger.remove_imported_proxies = row.remove_imported_proxies;

            match attempt_dispatch_trigger(&core, &trigger, api_base_override.as_deref()) {
                DispatchOutcome::Done => {
                    core.do_pool.clear_auto_down_pending();
                    // 刚发起整池停费：若等待期间已有固定时间点到点，直接合并顺延到下一周期，避免紧接着连删两次。
                    if let Some((target_ms, _)) = armed_fixed.as_ref() {
                        if now_ms >= *target_ms {
                            armed_fixed = if row.fixed_times_enabled && !row.fixed_times.is_empty()
                            {
                                compute_next_fixed_occurrence(
                                    &row.fixed_times,
                                    now_ms.max(*target_ms),
                                    &tz,
                                )
                            } else {
                                None
                            };
                        }
                    }
                    core.emit_do_pool_changed();
                    continue;
                }
                DispatchOutcome::Draining => {
                    // 正在排空准备更新：保留待执行触发项不落盘不丢失，挂起等待恢复或退出。
                    drop(core);
                    tokio::select! {
                        _ = &mut notified => continue,
                        _ = shutdown.cancelled() => break,
                    }
                }
                DispatchOutcome::BusyRetry => {
                    if trigger.first_attempt.elapsed() >= MAX_BUSY_RETRY_WINDOW {
                        core.do_pool.clear_auto_down_pending();
                        if let Ok(repo) = core.lock_repo() {
                            let _ = repo.do_pool_record_auto_down_trigger(
                                trigger.kind(),
                                &trigger.label(),
                                "failed",
                                Some("等待其他 DO 任务释放超时（15 分钟），本次定时停费未执行，请手动确认停费"),
                                None,
                                trigger.countdown_target_iso.as_deref(),
                            );
                        }
                        core.emit_do_pool_changed();
                        continue;
                    }
                    drop(core);
                    tokio::select! {
                        _ = tokio::time::sleep(BUSY_RETRY_POLL) => continue,
                        _ = &mut notified => continue,
                        _ = shutdown.cancelled() => break,
                    }
                }
            }
        }

        // 4. 检查固定时间与倒计时是否已到点。
        let mut due_fixed_slot: Option<String> = None;
        if let Some((target_ms, slot)) = armed_fixed.clone() {
            if now_ms >= target_ms {
                let lateness = now_ms - target_ms;
                armed_fixed = if row.fixed_times_enabled && !row.fixed_times.is_empty() {
                    compute_next_fixed_occurrence(&row.fixed_times, now_ms.max(target_ms), &tz)
                } else {
                    None
                };
                if lateness > FIXED_MISSED_GRACE_MS {
                    if let Ok(repo) = core.lock_repo() {
                        let _ = repo.do_pool_record_auto_down_trigger(
                            "fixed_time",
                            &format!("固定时间 {slot}"),
                            "missed",
                            Some(&format!(
                                "系统休眠或时钟跳变已错过固定时间 {slot} 超过 15 分钟，已顺延至下一周期"
                            )),
                            None,
                            None,
                        );
                    }
                    core.emit_do_pool_changed();
                } else {
                    due_fixed_slot = Some(slot);
                }
            }
        }

        let countdown_due: Option<String> = row.countdown_target_at.as_ref().and_then(|iso| {
            let target_ms = parse_iso_epoch_ms(iso)?;
            (now_ms >= target_ms).then(|| iso.clone())
        });

        let trigger = if due_fixed_slot.is_some() || countdown_due.is_some() {
            Some(PendingAutoDownTrigger {
                fixed_slot: due_fixed_slot,
                countdown_target_iso: countdown_due,
                countdown_duration_minutes: row.countdown_duration_minutes,
                include_temp_mothers: row.include_temp_mothers,
                remove_imported_proxies: row.remove_imported_proxies,
                first_attempt: Instant::now(),
            })
        } else {
            None
        };

        if let Some(trig) = trigger {
            match attempt_dispatch_trigger(&core, &trig, api_base_override.as_deref()) {
                DispatchOutcome::Done => {
                    continue;
                }
                DispatchOutcome::Draining => {
                    core.do_pool.set_auto_down_pending(Some(trig));
                    drop(core);
                    tokio::select! {
                        _ = &mut notified => continue,
                        _ = shutdown.cancelled() => break,
                    }
                }
                DispatchOutcome::BusyRetry => {
                    if core.do_pool.set_auto_down_pending(Some(trig)) {
                        core.emit_do_pool_changed();
                    }
                    drop(core);
                    tokio::select! {
                        _ = tokio::time::sleep(BUSY_RETRY_POLL) => continue,
                        _ = &mut notified => continue,
                        _ = shutdown.cancelled() => break,
                    }
                }
            }
        }

        // 5. 计算距离下一次触发的等待时长（切片上限 30 秒），挂起前务必释放强引用 Arc<KeeperCore>。
        let next_fixed_ms = armed_fixed.as_ref().map(|(ms, _)| *ms);
        let next_countdown_ms = row
            .countdown_target_at
            .as_deref()
            .and_then(parse_iso_epoch_ms);
        let earliest_ms = match (next_fixed_ms, next_countdown_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        drop(core);

        match earliest_ms {
            None => {
                tokio::select! {
                    _ = &mut notified => {}
                    _ = shutdown.cancelled() => break,
                }
            }
            Some(target_ms) => {
                let delta_ms = (target_ms - now_ms).max(1) as u64;
                let sleep_dur = Duration::from_millis(delta_ms).min(MAX_SLEEP_SLICE);
                tokio::select! {
                    _ = tokio::time::sleep(sleep_dur) => {}
                    _ = &mut notified => {}
                    _ = shutdown.cancelled() => break,
                }
            }
        }
    }
}
