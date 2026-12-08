//! ChatGPT 交互式登录任务管理器（对齐 `src/login.js` 与 `src/loginProvider.js`）。
//!
//! 关键语义：
//! - 普通登录保留旧会话；重新登录（`force = true`）须先彻底清会话并通过核验；
//! - `closeOnSuccess = false` 成功时不关窗，将同一有头 Chrome 平滑移交给 `OpenPageManager::retain_login_page`；
//! - `checkPromoOnSuccess = true` 复用登录页完成优惠检查与套餐回填；
//! - 任务表带 10 分钟 TTL 与 50 条上限修剪，状态变更经 `tokio::sync::watch` 推送给 `Operation`。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::browser::health::{
    check_session_on_automation, merge_status_observation, HealthCheckResult, HealthProbeOptions,
    SESSION_OK, SESSION_OUT, SESSION_REAUTH,
};
use crate::browser::inspection::{should_backfill_plan, status_dto_from_account_view};
use crate::browser::launcher::{AccountLaunchRequest, BrowserLauncher};
use crate::browser::locks::AccountLockRegistry;
use crate::browser::open_page::{OpenPageManager, OPEN_PAGE_PROXY_BYPASS};
use crate::browser::page_scripts::read_chatgpt_url;
use crate::browser::promo::probe_promo_and_plan_on_automation;
use crate::browser::session_policy::prepare_session_for_login;
use crate::dto::LoginTaskDto;
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::storage::repository::{now_iso, KeeperRepository};
use crate::storage::sealing::SealingBox;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const LOGIN_POLL_INTERVAL: Duration = Duration::from_secs(1);
const LOGIN_TASK_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_LOGIN_TASKS: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct LoginOptions {
    pub force: bool,
    pub close_on_success: bool,
    pub check_promo_on_success: bool,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            force: false,
            close_on_success: true,
            check_promo_on_success: false,
        }
    }
}

pub fn is_terminal_login_status(status: &str) -> bool {
    matches!(status, "success" | "failed" | "timeout")
}

struct ManagedLoginTask {
    dto: LoginTaskDto,
    finished_instant: Option<Instant>,
    cancel: CancellationToken,
    tx: watch::Sender<LoginTaskDto>,
    rx: watch::Receiver<LoginTaskDto>,
    bring_to_front_client: Option<(crate::cdp::CdpClient, String)>,
}

pub struct StartedLoginTask {
    pub task_id: String,
    pub task: LoginTaskDto,
    pub updates: watch::Receiver<LoginTaskDto>,
    pub reused: bool,
}

type LoginReuseCandidate = (
    String,
    LoginTaskDto,
    watch::Receiver<LoginTaskDto>,
    Option<(crate::cdp::CdpClient, String)>,
);

pub struct LoginManager {
    repo: Arc<Mutex<KeeperRepository>>,
    sealing: SealingBox,
    locks: Arc<AccountLockRegistry>,
    launcher: Arc<BrowserLauncher>,
    open_pages: Arc<OpenPageManager>,
    events_tx: broadcast::Sender<CoreEvent>,
    data_dir: PathBuf,
    resource_root: PathBuf,
    tasks: Arc<Mutex<HashMap<String, ManagedLoginTask>>>,
    active_by_account: Arc<Mutex<HashMap<String, String>>>,
}

impl LoginManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        sealing: SealingBox,
        locks: Arc<AccountLockRegistry>,
        launcher: Arc<BrowserLauncher>,
        open_pages: Arc<OpenPageManager>,
        events_tx: broadcast::Sender<CoreEvent>,
        data_dir: PathBuf,
        resource_root: PathBuf,
    ) -> Self {
        Self {
            repo,
            sealing,
            locks,
            launcher,
            open_pages,
            events_tx,
            data_dir,
            resource_root,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            active_by_account: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn get_task(&self, task_id: &str) -> Option<LoginTaskDto> {
        let mut guard = self.tasks.lock().ok()?;
        prune_login_tasks(&mut guard);
        guard.get(task_id).map(|t| t.dto.clone())
    }

    pub async fn start_login(
        self: &Arc<Self>,
        account_id: &str,
        options: LoginOptions,
        operation_id: Option<String>,
    ) -> Result<StartedLoginTask, CoreError> {
        let account_id = account_id.trim();
        if account_id.is_empty() {
            return Err(CoreError::validation("accountId 不能为空"));
        }

        // 验证账号存在
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            if repo.get_account(account_id, &self.sealing)?.is_none() {
                return Err(CoreError::not_found("账号不存在"));
            }
        }

        enum StartDecision {
            Reuse(LoginReuseCandidate),
            Spawn {
                task_id: String,
                initial_dto: LoginTaskDto,
                rx: watch::Receiver<LoginTaskDto>,
                lock_guard: crate::browser::AccountLockGuard,
                cancel: CancellationToken,
            },
        }

        // 在同一临界区内完成在途任务查找、模式冲突判断、账号锁占用与新任务登记，避免并发竞态返回 RESOURCE_BUSY
        let decision = {
            let mut tasks = self
                .tasks
                .lock()
                .map_err(|_| CoreError::internal("登录任务锁已损坏"))?;
            prune_login_tasks(&mut tasks);
            let mut active = self
                .active_by_account
                .lock()
                .map_err(|_| CoreError::internal("登录任务索引锁已损坏"))?;

            let reuse = if let Some(existing_id) = active.get(account_id).cloned() {
                if let Some(existing) = tasks
                    .get(&existing_id)
                    .filter(|e| !is_terminal_login_status(&e.dto.status))
                {
                    if existing.dto.force != options.force {
                        let mode_label = if existing.dto.force {
                            "重新登录"
                        } else {
                            "普通登录"
                        };
                        return Err(CoreError::new(
                            codes::LOGIN_FORCE_CONFLICT,
                            format!("该账号已有正在进行的{mode_label}任务，请先完成或关闭当前窗口"),
                            false,
                        ));
                    }
                    Some((
                        existing_id,
                        existing.dto.clone(),
                        existing.rx.clone(),
                        existing.bring_to_front_client.clone(),
                    ))
                } else {
                    active.remove(account_id);
                    None
                }
            } else {
                None
            };

            if let Some(cand) = reuse {
                StartDecision::Reuse(cand)
            } else {
                if self.locks.is_held(account_id) {
                    return Err(CoreError::new(
                        codes::ALREADY_OPEN,
                        "该账号已打开网页窗口，请先关闭窗口后再登录",
                        false,
                    ));
                }
                let lock_guard = self.locks.try_acquire(account_id).map_err(|_| {
                    CoreError::new(
                        codes::RESOURCE_BUSY,
                        "该账号正在执行其他浏览器任务，请稍后再试",
                        true,
                    )
                })?;
                let task_id = format!("login_{}", Uuid::new_v4().simple());
                let initial_dto = LoginTaskDto {
                    account_id: account_id.to_string(),
                    force: options.force,
                    status: "opening".into(),
                    message: "正在启动 Chrome 登录窗口…".into(),
                    started_at: now_iso(),
                    finished_at: None,
                    code: None,
                    conflict_task_id: None,
                    email: None,
                    token_status: None,
                };
                let (tx, rx) = watch::channel(initial_dto.clone());
                let cancel = CancellationToken::new();
                tasks.insert(
                    task_id.clone(),
                    ManagedLoginTask {
                        dto: initial_dto.clone(),
                        finished_instant: None,
                        cancel: cancel.clone(),
                        tx,
                        rx: rx.clone(),
                        bring_to_front_client: None,
                    },
                );
                active.insert(account_id.to_string(), task_id.clone());
                StartDecision::Spawn {
                    task_id,
                    initial_dto,
                    rx,
                    lock_guard,
                    cancel,
                }
            }
        };

        match decision {
            StartDecision::Reuse((task_id, task, updates, focus_client)) => {
                if let Some((client, sid)) = focus_client {
                    let c = CancellationToken::new();
                    let _ = client.bring_to_front(&sid, &c).await;
                }
                Ok(StartedLoginTask {
                    task_id,
                    task,
                    updates,
                    reused: true,
                })
            }
            StartDecision::Spawn {
                task_id,
                initial_dto,
                rx,
                lock_guard,
                cancel,
            } => {
                let mgr = Arc::clone(self);
                let tid = task_id.clone();
                let aid = account_id.to_string();
                tokio::spawn(async move {
                    mgr.run_login_task(tid, aid, options, operation_id, Some(lock_guard), cancel)
                        .await;
                });

                Ok(StartedLoginTask {
                    task_id,
                    task: initial_dto,
                    updates: rx,
                    reused: false,
                })
            }
        }
    }

    fn update_task<F>(&self, task_id: &str, mutate: F)
    where
        F: FnOnce(&mut LoginTaskDto),
    {
        let Ok(mut tasks) = self.tasks.lock() else {
            return;
        };
        if let Some(entry) = tasks.get_mut(task_id) {
            mutate(&mut entry.dto);
            if is_terminal_login_status(&entry.dto.status) && entry.finished_instant.is_none() {
                entry.finished_instant = Some(Instant::now());
                entry.dto.finished_at = Some(now_iso());
                entry.bring_to_front_client = None;
            }
            let _ = entry.tx.send(entry.dto.clone());
        }
    }

    fn clear_active_account(&self, account_id: &str, task_id: &str) {
        if let Ok(mut active) = self.active_by_account.lock() {
            if active.get(account_id).map(String::as_str) == Some(task_id) {
                active.remove(account_id);
            }
        }
    }

    async fn run_login_task(
        self: Arc<Self>,
        task_id: String,
        account_id: String,
        options: LoginOptions,
        operation_id: Option<String>,
        mut lock_guard: Option<crate::browser::AccountLockGuard>,
        cancel: CancellationToken,
    ) {
        // 包装以便下面可在保留窗口交接前显式释放锁
        let _ = &mut lock_guard;
        let outcome = self
            .run_login_task_inner(
                &task_id,
                &account_id,
                options,
                operation_id,
                &mut lock_guard,
                &cancel,
            )
            .await;

        drop(lock_guard);

        if let Err((status, code, message)) = outcome {
            self.update_task(&task_id, |dto| {
                dto.status = status.to_string();
                dto.code = code.map(ToString::to_string);
                dto.message = message;
            });
            self.emit_account_snapshot(&account_id);
        }

        self.clear_active_account(&account_id, &task_id);
    }

    async fn run_login_task_inner(
        &self,
        task_id: &str,
        account_id: &str,
        options: LoginOptions,
        operation_id: Option<String>,
        lock_guard: &mut Option<crate::browser::AccountLockGuard>,
        cancel: &CancellationToken,
    ) -> Result<(), (&'static str, Option<&'static str>, String)> {
        let bypass: Vec<String> = OPEN_PAGE_PROXY_BYPASS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let (_, spec) = self
            .launcher
            .prepare_account_spec(
                AccountLaunchRequest {
                    account_id,
                    headless: false,
                    purpose: "login",
                    effective_source: Some("manual".into()),
                    operation_id,
                    override_proxy_url: None,
                    proxy_bypass: bypass,
                },
                cancel,
            )
            .await
            .map_err(|e| ("failed", Some(e.code), e.message))?;

        let handle = self
            .launcher
            .launch_automation(spec, cancel)
            .await
            .map_err(|e| ("failed", Some(e.code), e.message))?;

        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(entry) = tasks.get_mut(task_id) {
                entry.bring_to_front_client =
                    Some((handle.client.clone(), handle.primary_session_id.clone()));
            }
        }
        let _ = handle
            .client
            .bring_to_front(&handle.primary_session_id, cancel)
            .await;

        let target_url = read_chatgpt_url(&self.data_dir, &self.resource_root);
        if options.force {
            self.update_task(task_id, |dto| {
                dto.status = "clearing".into();
                dto.message = "正在清理旧登录态…".into();
            });
        }

        let initial_probe = match prepare_session_for_login(
            &handle.client,
            &handle.primary_session_id,
            &self.data_dir,
            &target_url,
            options.force,
            || self.invalidate_account_session_cache(account_id),
            cancel,
        )
        .await
        {
            Ok(probe) => probe,
            Err(err) => {
                handle.close("login-prepare-failed").await;
                return Err(("failed", Some(err.code), err.message));
            }
        };

        let mut verified: Option<HealthCheckResult> = if initial_probe.state == SESSION_OK {
            Some(initial_probe)
        } else {
            let mut last_non_ok_state = initial_probe.state.clone();
            if !options.force {
                if let Err(err) = self.save_non_ok_observation(account_id, &initial_probe) {
                    handle.close("login-storage-failed").await;
                    return Err(("failed", Some(err.code), err.message));
                }
            }

            self.update_task(task_id, |dto| {
                dto.status = "waiting".into();
                dto.message = "请在弹出的 Chrome 窗口中完成 ChatGPT 登录…".into();
            });

            let deadline = Instant::now() + LOGIN_TIMEOUT;
            let mut found = None;
            let mut last_probe = initial_probe;
            let mut cdp_events = handle.client.subscribe();
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    handle.close("login-cancelled").await;
                    return Err(("failed", Some(codes::CANCELLED), "登录已取消".into()));
                }
                let primary_missing = !handle.client.is_connected()
                    || !handle
                        .barrier
                        .registry()
                        .list_all()
                        .iter()
                        .any(|t| t.session_id == handle.primary_session_id);
                if primary_missing {
                    if !options.force {
                        if let Err(err) = self.save_non_ok_observation(account_id, &last_probe) {
                            handle.close("login-storage-failed").await;
                            return Err(("failed", Some(err.code), err.message));
                        }
                    }
                    handle.close("login-window-closed").await;
                    return Err((
                        "failed",
                        Some("LOGIN_WINDOW_CLOSED"),
                        "登录窗口已关闭，未完成登录".into(),
                    ));
                }
                let tick_sleep = tokio::time::sleep(LOGIN_POLL_INTERVAL);
                tokio::pin!(tick_sleep);
                let closed_during_wait = loop {
                    tokio::select! {
                        _ = &mut tick_sleep => break false,
                        _ = handle.client.wait_closed() => break true,
                        _ = cancel.cancelled() => {
                            handle.close("login-cancelled").await;
                            return Err(("failed", Some(codes::CANCELLED), "登录已取消".into()));
                        }
                        evt = cdp_events.recv() => {
                            match evt {
                                Ok(e)
                                    if (e.method == "Target.detachedFromTarget"
                                        && e.params.get("sessionId").and_then(serde_json::Value::as_str)
                                            == Some(handle.primary_session_id.as_str()))
                                        || (e.method == "Target.targetDestroyed"
                                            && e.params.get("targetId").and_then(serde_json::Value::as_str)
                                                == Some(handle.primary_target_id.as_str())) =>
                                {
                                    break true;
                                }
                                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    if !handle
                                        .barrier
                                        .registry()
                                        .list_all()
                                        .iter()
                                        .any(|t| t.session_id == handle.primary_session_id)
                                    {
                                        break true;
                                    }
                                    continue;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break true,
                            }
                        }
                    }
                };
                if closed_during_wait {
                    if !options.force {
                        if let Err(err) = self.save_non_ok_observation(account_id, &last_probe) {
                            handle.close("login-storage-failed").await;
                            return Err(("failed", Some(err.code), err.message));
                        }
                    }
                    handle.close("login-window-closed").await;
                    return Err((
                        "failed",
                        Some("LOGIN_WINDOW_CLOSED"),
                        "登录窗口已关闭，未完成登录".into(),
                    ));
                }

                let probe = check_session_on_automation(
                    &handle.client,
                    &handle.primary_session_id,
                    &self.data_dir,
                    &HealthProbeOptions {
                        capture_access_token: true,
                        attempts: 1,
                        fetch_timeout_ms: 4_000,
                        retry_delay_ms: 500,
                        hard_timeout: Duration::from_secs(10),
                    },
                    cancel,
                )
                .await;

                if probe.state == SESSION_OK {
                    found = Some(probe);
                    break;
                }
                if probe.state != last_non_ok_state {
                    last_non_ok_state = probe.state.clone();
                    if !options.force {
                        if let Err(err) = self.save_non_ok_observation(account_id, &probe) {
                            handle.close("login-storage-failed").await;
                            return Err(("failed", Some(err.code), err.message));
                        }
                    }
                }
                last_probe = probe;
            }

            if found.is_none() {
                if !options.force {
                    if let Err(err) = self.save_non_ok_observation(account_id, &last_probe) {
                        handle.close("login-storage-failed").await;
                        return Err(("failed", Some(err.code), err.message));
                    }
                }
                handle.close("login-timeout").await;
                return Err((
                    "timeout",
                    Some(codes::TIMEOUT),
                    "等待登录超时（5 分钟）".into(),
                ));
            }
            found
        };

        let mut health = verified.take().unwrap();

        // 可选：登录成功后复用当前页面检查优惠资格
        let promo_eval = if options.check_promo_on_success {
            self.update_task(task_id, |dto| {
                dto.status = "promo".into();
                dto.message = "登录成功，正在检查优惠资格…".into();
            });
            Some(
                probe_promo_and_plan_on_automation(
                    &handle.client,
                    &handle.primary_session_id,
                    &self.data_dir,
                    true,
                    cancel,
                )
                .await,
            )
        } else {
            None
        };

        // 若尚未采集到 accessToken，再做一次快速采集
        if health.access_token.is_none() {
            self.update_task(task_id, |dto| {
                dto.status = "token".into();
                dto.message = "正在采集登录令牌…".into();
            });
            let retry = check_session_on_automation(
                &handle.client,
                &handle.primary_session_id,
                &self.data_dir,
                &HealthProbeOptions {
                    capture_access_token: true,
                    attempts: 2,
                    ..HealthProbeOptions::default()
                },
                cancel,
            )
            .await;
            if retry.access_token.is_some() {
                health.access_token = retry.access_token;
            }
        }

        // 落盘账号身份、状态、accessToken、套餐/优惠
        self.update_task(task_id, |dto| {
            dto.status = "saving".into();
            dto.message = "正在保存登录状态…".into();
        });

        let save_res: Result<String, CoreError> = (|| {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            // 账号身份与登录状态为必要写入，放入单事务并严格传播错误
            repo.in_transaction(|repo| {
                repo.update_account_profile_identity(
                    account_id,
                    health.email.as_deref(),
                    health.name.as_deref(),
                )?;
                let prev = repo.get_account_status(account_id)?;
                let promo_outcome = promo_eval.as_ref().and_then(|e| e.promo.as_ref());
                let next_status = merge_status_observation(
                    prev.as_ref(),
                    &health.state,
                    health.email.as_deref(),
                    health.detail.as_deref(),
                    promo_outcome,
                    None,
                );
                repo.save_account_status(account_id, &next_status)
            })?;

            let mut ts = "unavailable".to_string();
            if let (Some(email), Some(token)) =
                (health.email.as_deref(), health.access_token.as_deref())
            {
                match repo.save_access_token_for_email(&self.sealing, account_id, email, token) {
                    Ok(Some(sealed)) => {
                        ts = "saved".into();
                        if let Some(ref pe) = promo_eval {
                            if let Some(ref plan_type) = pe.plan_type {
                                if should_backfill_plan(
                                    email,
                                    token,
                                    pe.email.as_deref(),
                                    pe.account_id.as_deref(),
                                ) {
                                    let _ =
                                        repo.save_plan(account_id, &sealed, Some(plan_type), None);
                                }
                            }
                        }
                    }
                    Ok(None) => ts = "unavailable".into(),
                    Err(_) => ts = "failed".into(),
                }
            }
            Ok(ts)
        })();

        let token_status = match save_res {
            Ok(ts) => ts,
            Err(err) => {
                handle.close("login-save-failed").await;
                return Err(("failed", Some(err.code), err.message));
            }
        };

        let retained_url = handle
            .client
            .current_url(&handle.primary_session_id, cancel)
            .await
            .ok()
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .unwrap_or(target_url);

        let mut retained = false;
        if !options.close_on_success {
            // 持有原短任务锁完成重连并登记 held，再释放短锁，消除移交空窗期竞态
            match handle.into_manual_handle(cancel).await {
                Ok(manual_handle) => {
                    if self
                        .open_pages
                        .retain_login_page(account_id, manual_handle, retained_url)
                        .await
                        .is_ok()
                    {
                        retained = true;
                    }
                }
                Err(_) => {
                    // 交接失败时安全降级为关闭（into_manual_handle 已回收进程）
                }
            }
            drop(lock_guard.take());
        } else {
            // 留短暂窗口让 Chromium 将刚写入的登录 Cookie/Storage 刷新到磁盘
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
                _ = cancel.cancelled() => {}
            }
            handle.close("login-complete").await;
        }

        self.emit_account_snapshot(account_id);
        let msg = if retained {
            "登录成功，已保留当前浏览器窗口"
        } else {
            "登录成功"
        };
        self.update_task(task_id, |dto| {
            dto.status = "success".into();
            dto.email = health.email.clone();
            dto.token_status = Some(token_status);
            dto.message = msg.into();
        });
        Ok(())
    }

    fn invalidate_account_session_cache(&self, account_id: &str) -> Result<(), CoreError> {
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let prev = repo.get_account_status(account_id)?;
            let next = merge_status_observation(
                prev.as_ref(),
                SESSION_OUT,
                None,
                Some("已清理旧登录态，等待重新登录"),
                None,
                None,
            );
            repo.save_status_and_maybe_clear_token(account_id, &next, true)?;
        }
        self.emit_account_snapshot(account_id);
        Ok(())
    }

    fn save_non_ok_observation(
        &self,
        account_id: &str,
        probe: &HealthCheckResult,
    ) -> Result<(), CoreError> {
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let prev = repo.get_account_status(account_id)?;
            let next = merge_status_observation(
                prev.as_ref(),
                &probe.state,
                probe.email.as_deref(),
                probe.detail.as_deref(),
                None,
                None,
            );
            let clear_token = matches!(probe.state.as_str(), SESSION_OUT | SESSION_REAUTH);
            repo.save_status_and_maybe_clear_token(account_id, &next, clear_token)?;
        }
        self.emit_account_snapshot(account_id);
        Ok(())
    }

    fn emit_account_snapshot(&self, account_id: &str) {
        let view_opt = self
            .repo
            .lock()
            .ok()
            .and_then(|repo| repo.get_account(account_id, &self.sealing).ok().flatten());
        if let Some(mut view) = view_opt {
            view.page_open = self.open_pages.is_page_open(account_id);
            let dto = status_dto_from_account_view(&view, false, None, None);
            if let Ok(payload) = serde_json::to_value(&dto) {
                let _ = self
                    .events_tx
                    .send(CoreEvent::new("accountStatus.changed", payload));
            }
            if let Ok(payload) = serde_json::to_value(&view) {
                let _ = self
                    .events_tx
                    .send(CoreEvent::new("account.changed", payload));
            }
        }
    }

    pub fn cancel_all(&self) {
        if let Ok(tasks) = self.tasks.lock() {
            for entry in tasks.values() {
                entry.cancel.cancel();
            }
        }
    }
}

/// 清理超过 TTL 或超过容量上限的已终态登录任务。
fn prune_login_tasks(tasks: &mut HashMap<String, ManagedLoginTask>) {
    let now = Instant::now();
    tasks.retain(|_, t| {
        !is_terminal_login_status(&t.dto.status)
            || t.finished_instant
                .is_none_or(|done| now.saturating_duration_since(done) < LOGIN_TASK_TTL)
    });
    if tasks.len() > MAX_LOGIN_TASKS {
        let mut finished: Vec<(String, Instant)> = tasks
            .iter()
            .filter_map(|(id, t)| {
                is_terminal_login_status(&t.dto.status)
                    .then_some((id.clone(), t.finished_instant.unwrap_or(now)))
            })
            .collect();
        finished.sort_by_key(|(_, ts)| *ts);
        let overflow = tasks.len().saturating_sub(MAX_LOGIN_TASKS);
        for (id, _) in finished.into_iter().take(overflow) {
            tasks.remove(&id);
        }
    }
}

/// 将 `LoginManager` 与 `AccountLockGuard` 生命周期打包（供 `start_login` 内部 spawn 传参）。
impl LoginManager {
    pub fn has_active_tasks(&self) -> bool {
        self.active_by_account
            .lock()
            .map(|m| !m.is_empty())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_login_tasks_keeps_active_and_caps_terminal_entries() {
        let mut tasks = HashMap::new();
        for i in 0..60 {
            let dto = LoginTaskDto {
                account_id: format!("acc-{i}"),
                force: false,
                status: if i == 0 { "waiting" } else { "success" }.into(),
                message: "ok".into(),
                started_at: "2026-12-07T00:00:00Z".into(),
                finished_at: (i != 0).then(|| "2026-12-07T00:01:00Z".into()),
                code: None,
                conflict_task_id: None,
                email: None,
                token_status: None,
            };
            let (tx, rx) = watch::channel(dto.clone());
            tasks.insert(
                format!("t-{i}"),
                ManagedLoginTask {
                    dto,
                    finished_instant: (i != 0).then(Instant::now),
                    cancel: CancellationToken::new(),
                    tx,
                    rx,
                    bring_to_front_client: None,
                },
            );
        }
        prune_login_tasks(&mut tasks);
        assert_eq!(tasks.len(), MAX_LOGIN_TASKS);
        assert!(tasks.contains_key("t-0"));
    }

    fn make_test_login_manager() -> (
        Arc<LoginManager>,
        Arc<Mutex<KeeperRepository>>,
        SealingBox,
        String,
        PathBuf,
    ) {
        let dir = std::env::temp_dir().join(format!("login-unit-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Arc::new(Mutex::new(
            KeeperRepository::open_in_memory(Some("test")).unwrap(),
        ));
        let sealing = SealingBox::from_master_key(&crate::storage::sealing::MasterKey::generate());
        let acc = repo
            .lock()
            .unwrap()
            .create_account(&crate::dto::CreateAccountInput::default(), &sealing)
            .unwrap();
        let (events_tx, _) = broadcast::channel(64);
        let runs = Arc::new(crate::browser::BrowserRunRegistry::new(events_tx.clone()));
        let locks = Arc::new(AccountLockRegistry::new());
        let proxies = Arc::new(crate::network::ProxyManager::new(
            Arc::clone(&repo),
            dir.clone(),
            dir.clone(),
            dir.clone(),
        ));
        let launcher = Arc::new(BrowserLauncher::new(
            Arc::clone(&runs),
            Arc::new(crate::cdp::HeadlessIdentityCache::default()),
            Arc::clone(&repo),
            sealing.clone(),
            proxies,
            dir.clone(),
        ));
        let open_pages = Arc::new(OpenPageManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&locks),
            Arc::clone(&runs),
            Arc::clone(&launcher),
            events_tx.clone(),
            dir.clone(),
            dir.clone(),
        ));
        let mgr = Arc::new(LoginManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            locks,
            launcher,
            open_pages,
            events_tx,
            dir.clone(),
            dir.clone(),
        ));
        (mgr, repo, sealing, acc.id, dir)
    }

    #[tokio::test]
    async fn concurrent_start_login_reuses_same_mode_and_reports_force_conflict() {
        let (mgr, _repo, _sealing, acc_id, dir) = make_test_login_manager();
        // 先用已登记在途任务模拟并发第二请求的复用与异模式冲突（不实际启动 Chrome）
        let (r1, r2) = tokio::join!(
            mgr.start_login(
                &acc_id,
                LoginOptions {
                    force: false,
                    close_on_success: true,
                    check_promo_on_success: false,
                },
                None
            ),
            mgr.start_login(
                &acc_id,
                LoginOptions {
                    force: false,
                    close_on_success: true,
                    check_promo_on_success: false,
                },
                None
            )
        );
        let a = r1.expect("首个同模式请求应成功");
        let b = r2.expect("并发同模式请求应复用而非 RESOURCE_BUSY");
        assert_eq!(a.task_id, b.task_id);
        assert_ne!(a.reused, b.reused);

        // 异模式请求必须返回 LOGIN_FORCE_CONFLICT，绝不能返回 RESOURCE_BUSY
        let conflict = mgr
            .start_login(
                &acc_id,
                LoginOptions {
                    force: true,
                    close_on_success: true,
                    check_promo_on_success: false,
                },
                None,
            )
            .await;
        match conflict {
            Err(err) => assert_eq!(err.code, codes::LOGIN_FORCE_CONFLICT),
            Ok(_) => panic!("异模式并发登录必须报 LOGIN_FORCE_CONFLICT"),
        }

        mgr.cancel_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_non_ok_observation_clears_token_on_out_and_reauth_but_preserves_on_unknown() {
        let (mgr, repo, sealing, acc_id, dir) = make_test_login_manager();
        repo.lock()
            .unwrap()
            .save_access_token(&sealing, &acc_id, "cached-tok-1")
            .unwrap();

        // unknown 不得清除旧 token
        mgr.save_non_ok_observation(
            &acc_id,
            &HealthCheckResult {
                state: crate::browser::health::SESSION_UNKNOWN.into(),
                email: None,
                name: None,
                detail: Some("网络波动".into()),
                access_token: None,
            },
        )
        .unwrap();
        assert_eq!(
            repo.lock()
                .unwrap()
                .read_access_token(&sealing, &acc_id)
                .unwrap()
                .as_deref(),
            Some("cached-tok-1")
        );

        // reauth 必须清除旧 token
        mgr.save_non_ok_observation(
            &acc_id,
            &HealthCheckResult {
                state: SESSION_REAUTH.into(),
                email: None,
                name: None,
                detail: Some("会话需要重新认证".into()),
                access_token: None,
            },
        )
        .unwrap();
        assert!(repo
            .lock()
            .unwrap()
            .read_access_token(&sealing, &acc_id)
            .unwrap()
            .is_none());

        // out 也必须清除旧 token
        repo.lock()
            .unwrap()
            .save_access_token(&sealing, &acc_id, "cached-tok-2")
            .unwrap();
        mgr.save_non_ok_observation(
            &acc_id,
            &HealthCheckResult {
                state: SESSION_OUT.into(),
                email: None,
                name: None,
                detail: Some("已退出登录".into()),
                access_token: None,
            },
        )
        .unwrap();
        assert!(repo
            .lock()
            .unwrap()
            .read_access_token(&sealing, &acc_id)
            .unwrap()
            .is_none());

        // 清令牌写入失败时必须回滚状态并传播错误，绝不能留下 status=out 却仍可读旧令牌
        repo.lock()
            .unwrap()
            .save_access_token(&sealing, &acc_id, "cached-tok-3")
            .unwrap();
        let ok_status = merge_status_observation(
            None,
            SESSION_OK,
            Some("ok@example.com"),
            Some("在线"),
            None,
            None,
        );
        repo.lock()
            .unwrap()
            .save_account_status(&acc_id, &ok_status)
            .unwrap();
        repo.lock().unwrap().set_query_only_for_tests(true).unwrap();
        let err = mgr.save_non_ok_observation(
            &acc_id,
            &HealthCheckResult {
                state: SESSION_OUT.into(),
                email: None,
                name: None,
                detail: Some("已退出登录".into()),
                access_token: None,
            },
        );
        assert!(err.is_err(), "清令牌失败必须传播存储错误");
        assert_eq!(
            repo.lock()
                .unwrap()
                .get_account_status(&acc_id)
                .unwrap()
                .unwrap()
                .state
                .as_deref(),
            Some(SESSION_OK)
        );
        repo.lock()
            .unwrap()
            .set_query_only_for_tests(false)
            .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn real_chrome_closing_primary_login_tab_with_other_tab_open_ends_task_and_releases_lock()
    {
        if crate::browser::find_chrome_executable().is_err() {
            return;
        }
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    let body = if req.contains("/api/auth/session") {
                        "{}"
                    } else {
                        "<!doctype html><meta charset=\"utf-8\"><body><button data-testid=\"login-button\">Log in</button></body>"
                    };
                    let ct = if req.contains("/api/auth/session") {
                        "application/json"
                    } else {
                        "text/html; charset=utf-8"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let (mgr, _repo, _sealing, acc_id, dir) = make_test_login_manager();
        // 配置本地 config/selectors.json 使登录页指向本地受控未登录页
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let selectors_json = serde_json::json!({
            "url": format!("http://127.0.0.1:{port}/login-wait")
        });
        std::fs::write(
            config_dir.join("selectors.json"),
            serde_json::to_string(&selectors_json).unwrap(),
        )
        .unwrap();

        let mut started = mgr
            .start_login(
                &acc_id,
                LoginOptions {
                    force: false,
                    close_on_success: true,
                    check_promo_on_success: false,
                },
                None,
            )
            .await
            .unwrap();

        // 等待进入 waiting 状态（冷启动真实有头 Chrome 在较慢环境/macOS CI 下可能需要超过 15s）
        let wait_deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < wait_deadline {
            let status = started.updates.borrow().status.clone();
            if status == "waiting" || matches!(status.as_str(), "failed" | "cancelled" | "timeout")
            {
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || tokio::time::timeout(remaining, started.updates.changed())
                    .await
                    .is_err()
            {
                break;
            }
        }
        let snap = started.updates.borrow().clone();
        assert_eq!(
            snap.status, "waiting",
            "预期进入 waiting，实际状态={snap:?}"
        );

        // 打开第二个标签页，再仅关闭原登录主标签（浏览器级 WS 仍保持连通）
        let client = {
            let tasks = mgr.tasks.lock().unwrap();
            tasks
                .get(&started.task_id)
                .and_then(|t| t.bring_to_front_client.as_ref().map(|(c, _)| c.clone()))
                .expect("waiting 状态应已绑定 CDP client")
        };
        let targets_before = client
            .send(
                "Target.getTargets",
                serde_json::json!({}),
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        let primary_tid = targets_before["targetInfos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| {
                t["type"].as_str() == Some("page")
                    && t["url"].as_str().is_some_and(|u| u.contains("/login-wait"))
            })
            .and_then(|t| t["targetId"].as_str())
            .expect("应找到登录主标签 targetId")
            .to_string();

        client
            .send(
                "Target.createTarget",
                serde_json::json!({ "url": "about:blank" }),
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        client
            .send(
                "Target.closeTarget",
                serde_json::json!({ "targetId": primary_tid }),
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();

        // 必须在数秒内自动收口为 LOGIN_WINDOW_CLOSED 并释放账号锁
        let close_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < close_deadline {
            let cur = started.updates.borrow().clone();
            if is_terminal_login_status(&cur.status) {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), started.updates.changed()).await;
        }
        let final_dto = started.updates.borrow().clone();
        assert_eq!(final_dto.status, "failed");
        assert_eq!(final_dto.code.as_deref(), Some("LOGIN_WINDOW_CLOSED"));

        // 等待 run_login_task 释放锁和活跃索引
        let lock_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < lock_deadline
            && (mgr.locks.is_busy(&acc_id) || mgr.has_active_tasks())
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!mgr.locks.is_busy(&acc_id), "关闭登录页后必须释放账号锁");
        assert!(!mgr.has_active_tasks(), "关闭登录页后必须清理活跃任务索引");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
