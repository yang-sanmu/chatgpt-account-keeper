//! “打开网页”管理器（对齐 `src/openPage.js`）：
//! - 以轻量手动浏览模式（仅 `Target.*`）打开指定账号的持久化 Chrome Profile；
//! - 启动前精准抢占同账号后台 Headless run，并长期持有账号锁避免并发写同一 Profile；
//! - 保留支付白名单 `OPEN_PAGE_PROXY_BYPASS`；
//! - 窗口打开期间按 10 秒周期按需临时 attach 采样 ChatGPT 会话状态，同步回填邮箱 / 名称 / 状态，
//!   并在设置 `openPageTimeoutMinutes > 0` 时执行超时自动关闭；
//! - 窗口由用户关闭或主动调用 `close_page` 时统一经 `BrowserRunRegistry` 回收进程树并释放锁。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::browser::health::{
    check_session_on_manual, merge_status_observation, HealthProbeOptions, SESSION_OK,
};
use crate::browser::inspection::status_dto_from_account_view;
use crate::browser::launcher::{BrowserLauncher, ManualBrowserHandle};
use crate::browser::locks::AccountLockRegistry;
use crate::browser::page_scripts::read_chatgpt_url;
use crate::browser::runs::BrowserRunRegistry;
use crate::cdp::WaitUntil;
use crate::dto::{OpenPageEntryDto, OpenPageResultDto};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::storage::repository::{now_iso, KeeperRepository};
use crate::storage::sealing::SealingBox;

pub const OPEN_PAGE_PROXY_BYPASS: &[&str] = &["gw.alipayobjects.com", "sv.creditcard.ecitic.com"];

const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
const INITIAL_NAVIGATE_TIMEOUT: Duration = Duration::from_secs(30);

struct OpenSession {
    url: String,
    opened_at: String,
    ready: bool,
    run_id: Option<String>,
    manual: Option<Arc<crate::cdp::ManualBrowser>>,
    primary_target_id: Option<String>,
    cancel: CancellationToken,
    launch_rx: watch::Receiver<Option<Result<OpenPageResultDto, CoreError>>>,
    closed_rx: watch::Receiver<bool>,
}

pub struct OpenPageManager {
    repo: Arc<Mutex<KeeperRepository>>,
    sealing: SealingBox,
    locks: Arc<AccountLockRegistry>,
    runs: Arc<BrowserRunRegistry>,
    launcher: Arc<BrowserLauncher>,
    events_tx: broadcast::Sender<CoreEvent>,
    data_dir: PathBuf,
    resource_root: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<OpenSession>>>>>,
}

impl OpenPageManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        sealing: SealingBox,
        locks: Arc<AccountLockRegistry>,
        runs: Arc<BrowserRunRegistry>,
        launcher: Arc<BrowserLauncher>,
        events_tx: broadcast::Sender<CoreEvent>,
        data_dir: PathBuf,
        resource_root: PathBuf,
    ) -> Self {
        Self {
            repo,
            sealing,
            locks,
            runs,
            launcher,
            events_tx,
            data_dir,
            resource_root,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn list_open_pages(&self) -> BTreeMap<String, OpenPageEntryDto> {
        let mut out = BTreeMap::new();
        let Ok(map) = self.sessions.lock() else {
            return out;
        };
        for (account_id, session_arc) in map.iter() {
            if let Ok(s) = session_arc.lock() {
                if s.ready && !s.cancel.is_cancelled() {
                    out.insert(
                        account_id.clone(),
                        OpenPageEntryDto {
                            url: s.url.clone(),
                            opened_at: s.opened_at.clone(),
                        },
                    );
                }
            }
        }
        out
    }

    pub fn is_page_open(&self, account_id: &str) -> bool {
        let Ok(map) = self.sessions.lock() else {
            return false;
        };
        map.get(account_id)
            .and_then(|s| s.lock().ok().map(|g| g.ready && !g.cancel.is_cancelled()))
            .unwrap_or(false)
    }

    /// 打开或聚焦指定账号的有头 Chrome 窗口；浏览器启动并完成初始导航后返回，后台继续守护直至用户关窗。
    pub async fn open_page(
        self: &Arc<Self>,
        account_id: &str,
        url: Option<&str>,
        operation_id: Option<String>,
    ) -> Result<OpenPageResultDto, CoreError> {
        let account_id = account_id.trim();
        if account_id.is_empty() {
            return Err(CoreError::validation("accountId 不能为空"));
        }

        // 1. 去重：若该账号已有打开中/已打开的会话，等待其就绪并置前
        let existing = self
            .sessions
            .lock()
            .ok()
            .and_then(|map| map.get(account_id).cloned());
        if let Some(session_arc) = existing {
            return focus_existing_session(session_arc).await;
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

        let target_url = url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| read_chatgpt_url(&self.data_dir, &self.resource_root));
        if !(target_url.starts_with("http://") || target_url.starts_with("https://")) {
            return Err(CoreError::validation("打开网址须为有效的 HTTP/HTTPS 地址"));
        }

        let (launch_tx, mut launch_rx) =
            watch::channel::<Option<Result<OpenPageResultDto, CoreError>>>(None);
        let (closed_tx, closed_rx) = watch::channel(false);
        let cancel = CancellationToken::new();
        let opened_at = now_iso();

        let session_arc = Arc::new(Mutex::new(OpenSession {
            url: target_url.clone(),
            opened_at: opened_at.clone(),
            ready: false,
            run_id: None,
            manual: None,
            primary_target_id: None,
            cancel: cancel.clone(),
            launch_rx: launch_rx.clone(),
            closed_rx,
        }));

        // 原子占位并与 mark_held 处于同一会话表临界区内，杜绝旧会话收尾误释放新会话锁
        let race_existing = {
            let mut map = self
                .sessions
                .lock()
                .map_err(|_| CoreError::internal("会话锁已损坏"))?;
            if let Some(existing) = map.get(account_id).cloned() {
                Some(existing)
            } else {
                map.insert(account_id.to_string(), Arc::clone(&session_arc));
                self.locks
                    .mark_held(account_id, "该账号已打开网页窗口，请先关闭窗口");
                None
            }
        };
        if let Some(existing) = race_existing {
            return focus_existing_session(existing).await;
        }

        let mgr = Arc::clone(self);
        let aid = account_id.to_string();
        let sess_for_task = Arc::clone(&session_arc);
        tokio::spawn(async move {
            mgr.run_session_task(
                aid,
                target_url,
                opened_at,
                operation_id,
                sess_for_task,
                launch_tx,
                closed_tx,
            )
            .await;
        });

        loop {
            if let Some(res) = launch_rx.borrow().clone() {
                return res;
            }
            if launch_rx.changed().await.is_err() {
                return Err(CoreError::internal("打开网页任务意外结束"));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_session_task(
        self: Arc<Self>,
        account_id: String,
        target_url: String,
        opened_at: String,
        operation_id: Option<String>,
        session_arc: Arc<Mutex<OpenSession>>,
        launch_tx: watch::Sender<Option<Result<OpenPageResultDto, CoreError>>>,
        closed_tx: watch::Sender<bool>,
    ) {
        let cancel = session_arc
            .lock()
            .map(|s| s.cancel.clone())
            .unwrap_or_default();
        let mut notified_open = false;
        let mut handle_opt: Option<ManualBrowserHandle> = None;

        let launch_outcome: Result<ManualBrowserHandle, CoreError> = async {
            // 1. 抢占同账号正在运行的 Headless run（如状态巡检）
            let headless_ids = self.runs.active_headless_ids_for_account(&account_id);
            let interrupted = headless_ids.len();
            if interrupted > 0 {
                self.runs
                    .close_headless_for_account(&account_id, "preempted-by-open-page")
                    .await;
            }
            if cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "已取消打开 Chrome", false));
            }
            // 未抢占到已登记 Run 时非阻塞尝试取得短任务锁，避免排在尚未登记 Run 的巡检之后
            let _lock_guard = if interrupted > 0 {
                self.locks.acquire(&account_id).await?
            } else {
                self.locks.try_acquire_short(&account_id)?
            };
            if cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "已取消打开 Chrome", false));
            }

            let bypass: Vec<String> = OPEN_PAGE_PROXY_BYPASS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let (_, spec) = self
                .launcher
                .prepare_account_spec(
                    super::launcher::AccountLaunchRequest {
                        account_id: &account_id,
                        headless: false,
                        purpose: "open-page",
                        effective_source: Some("manual".into()),
                        operation_id,
                        override_proxy_url: None,
                        proxy_bypass: bypass,
                    },
                    &cancel,
                )
                .await?;

            let handle = self.launcher.launch_manual(spec, &cancel).await?;
            if cancel.is_cancelled() {
                handle.close("open-page-cancelled").await;
                return Err(CoreError::new(codes::CANCELLED, "已取消打开 Chrome", false));
            }

            // 初始导航与置前
            if let Err(err) = handle
                .manual
                .navigate(
                    &handle.primary_target_id,
                    &target_url,
                    WaitUntil::DomContentLoaded,
                    INITIAL_NAVIGATE_TIMEOUT,
                    &cancel,
                )
                .await
            {
                handle.close("open-page-navigate-failed").await;
                return Err(CoreError::from(err));
            }
            let _ = handle.manual.activate(&handle.primary_target_id).await;

            // 标记就绪（加锁内复核是否已被 close_page 取消，避免发出孤立的 open: true 事件）
            let cancelled_before_ready = {
                let mut s = session_arc
                    .lock()
                    .map_err(|_| CoreError::internal("会话锁已损坏"))?;
                if s.cancel.is_cancelled() {
                    true
                } else {
                    s.ready = true;
                    s.run_id = Some(handle.run_id.clone());
                    s.manual = Some(Arc::clone(&handle.manual));
                    s.primary_target_id = Some(handle.primary_target_id.clone());
                    false
                }
            };
            if cancelled_before_ready {
                handle.close("open-page-cancelled").await;
                return Err(CoreError::new(codes::CANCELLED, "已取消打开 Chrome", false));
            }

            Ok(handle)
        }
        .await;

        match launch_outcome {
            Ok(handle) => {
                let result = OpenPageResultDto {
                    ok: true,
                    url: Some(target_url.clone()),
                    message: Some("窗口已打开，用完请手动关闭浏览器窗口".into()),
                    reused: None,
                };
                let _ = launch_tx.send(Some(Ok(result)));
                notified_open = true;
                let _ = self.events_tx.send(CoreEvent::new(
                    "openPage.changed",
                    json!({
                        "accountId": account_id,
                        "open": true,
                        "pageOpen": true,
                        "url": target_url,
                        "openedAt": opened_at,
                    }),
                ));

                // 守护循环：定期采样会话状态，监听关窗或超时
                self.watch_session(&account_id, &handle, &cancel).await;
                handle_opt = Some(handle);
            }
            Err(err) => {
                let _ = launch_tx.send(Some(Err(err)));
            }
        }

        // 收尾：保持会话占位直至浏览器进程树完全回收，随后在同一临界区内释放 held 并移出占位
        if let Some(handle) = handle_opt {
            let reason = if cancel.is_cancelled() {
                "user-requested"
            } else {
                "user-closed"
            };
            handle.close(reason).await;
        }

        let owns_session = self
            .sessions
            .lock()
            .ok()
            .map(|mut map| {
                let matches = map
                    .get(&account_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &session_arc));
                if matches {
                    self.locks.release_held(&account_id);
                    map.remove(&account_id);
                }
                matches
            })
            .unwrap_or(false);

        if owns_session && notified_open {
            let _ = self.events_tx.send(CoreEvent::new(
                "openPage.changed",
                json!({
                    "accountId": account_id,
                    "open": false,
                    "pageOpen": false,
                }),
            ));
        }
        let _ = closed_tx.send(true);
    }

    async fn watch_session(
        &self,
        account_id: &str,
        handle: &ManualBrowserHandle,
        cancel: &CancellationToken,
    ) {
        let timeout_minutes = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.get_settings().ok())
            .map(|s| s.open_page_timeout_minutes)
            .unwrap_or(0.0);
        let deadline = if timeout_minutes > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(timeout_minutes * 60.0))
        } else {
            None
        };

        while !cancel.is_cancelled() && !handle.manual.is_closed() {
            if let Some(limit) = deadline {
                if Instant::now() >= limit {
                    break;
                }
            }
            if handle.manual.pages().is_empty() {
                break;
            }
            self.sample_open_page(account_id, handle, cancel).await;
            if cancel.is_cancelled()
                || handle.manual.is_closed()
                || handle.manual.pages().is_empty()
            {
                break;
            }
            let sleep_for = match deadline {
                Some(limit) => limit
                    .saturating_duration_since(Instant::now())
                    .min(SAMPLE_INTERVAL),
                None => SAMPLE_INTERVAL,
            };
            if sleep_for.is_zero() {
                break;
            }
            tokio::select! {
                _ = handle.manual.wait_closed() => break,
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    }

    async fn sample_open_page(
        &self,
        account_id: &str,
        handle: &ManualBrowserHandle,
        cancel: &CancellationToken,
    ) {
        let pages = handle.manual.pages();
        let target = pages
            .iter()
            .find(|p| p.target_id == handle.primary_target_id && is_chatgpt_url(&p.url))
            .or_else(|| pages.iter().find(|p| is_chatgpt_url(&p.url)));
        let Some(page) = target else {
            return;
        };
        let Ok(health) = check_session_on_manual(
            &handle.manual,
            &page.target_id,
            "https://chatgpt.com",
            &self.data_dir,
            &HealthProbeOptions {
                capture_access_token: false,
                ..HealthProbeOptions::default()
            },
            cancel,
        )
        .await
        else {
            return;
        };
        if cancel.is_cancelled() || handle.manual.is_closed() {
            return;
        }

        let updated_view = {
            let Ok(repo) = self.repo.lock() else {
                return;
            };
            let Ok(Some(latest)) = repo.get_account(account_id, &self.sealing) else {
                return;
            };
            if health.state == SESSION_OK {
                if let Some(ref email) = health.email {
                    if latest.email.as_deref() != Some(email.as_str())
                        || latest.gpt_name != health.name
                    {
                        let _ = repo.update_account_profile_identity(
                            account_id,
                            Some(email.as_str()),
                            health.name.as_deref(),
                        );
                    }
                }
            }
            let prev = repo.get_account_status(account_id).ok().flatten();
            let next = merge_status_observation(
                prev.as_ref(),
                &health.state,
                health.email.as_deref(),
                health.detail.as_deref(),
                None,
                None,
            );
            let _ = repo.save_account_status(account_id, &next);
            repo.get_account(account_id, &self.sealing).ok().flatten()
        };

        if let Some(mut view) = updated_view {
            view.page_open = self.is_page_open(account_id);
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

    /// 接管已登录成功且选择保留窗口的有头 Chrome（对齐 `src/openPage.js:retainLoginPage`）。
    /// 调用方须在交接前释放短任务锁，否则此处将无法立即持有账号锁。
    pub async fn retain_login_page(
        self: &Arc<Self>,
        account_id: &str,
        handle: ManualBrowserHandle,
        url: String,
    ) -> Result<OpenPageResultDto, CoreError> {
        let account_id = account_id.trim();
        let opened_at = now_iso();
        let result = OpenPageResultDto {
            ok: true,
            url: Some(url.clone()),
            message: Some("登录成功，已保留当前浏览器窗口".into()),
            reused: None,
        };
        let (_, launch_rx) = watch::channel(Some(Ok(result.clone())));
        let (closed_tx, closed_rx) = watch::channel(false);
        let cancel = CancellationToken::new();

        let session_arc = Arc::new(Mutex::new(OpenSession {
            url: url.clone(),
            opened_at: opened_at.clone(),
            ready: true,
            run_id: Some(handle.run_id.clone()),
            manual: Some(Arc::clone(&handle.manual)),
            primary_target_id: Some(handle.primary_target_id.clone()),
            cancel: cancel.clone(),
            launch_rx,
            closed_rx,
        }));

        let already_open = {
            let mut map = self
                .sessions
                .lock()
                .map_err(|_| CoreError::internal("会话锁已损坏"))?;
            if map.contains_key(account_id) {
                true
            } else {
                map.insert(account_id.to_string(), Arc::clone(&session_arc));
                self.locks
                    .mark_held(account_id, "该账号已打开网页窗口，请先关闭窗口");
                false
            }
        };
        if already_open {
            handle.close("retain-conflict").await;
            return Err(CoreError::new(
                codes::ALREADY_OPEN,
                "该账号已打开网页窗口",
                false,
            ));
        }

        let _ = self.events_tx.send(CoreEvent::new(
            "openPage.changed",
            json!({
                "accountId": account_id,
                "open": true,
                "pageOpen": true,
                "url": url,
                "openedAt": opened_at,
            }),
        ));

        let mgr = Arc::clone(self);
        let aid = account_id.to_string();
        let sess_for_task = Arc::clone(&session_arc);
        tokio::spawn(async move {
            mgr.watch_session(&aid, &handle, &cancel).await;
            let reason = if cancel.is_cancelled() {
                "user-requested"
            } else {
                "user-closed"
            };
            handle.close(reason).await;

            let owns_session = mgr
                .sessions
                .lock()
                .ok()
                .map(|mut map| {
                    let matches = map
                        .get(&aid)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &sess_for_task));
                    if matches {
                        mgr.locks.release_held(&aid);
                        map.remove(&aid);
                    }
                    matches
                })
                .unwrap_or(false);

            if owns_session {
                let _ = mgr.events_tx.send(CoreEvent::new(
                    "openPage.changed",
                    json!({
                        "accountId": aid,
                        "open": false,
                        "pageOpen": false,
                    }),
                ));
            }
            let _ = closed_tx.send(true);
        });

        Ok(result)
    }

    /// 主动关闭指定账号已打开的网页窗口（等待会话任务统一完成进程回收、锁释放与状态广播）。
    pub async fn close_page(&self, account_id: &str) -> Result<bool, CoreError> {
        let session_arc = self
            .sessions
            .lock()
            .ok()
            .and_then(|map| map.get(account_id).cloned());
        let Some(session_arc) = session_arc else {
            return Ok(false);
        };
        let (run_id_opt, mut closed_rx) = {
            let s = session_arc
                .lock()
                .map_err(|_| CoreError::internal("会话锁已损坏"))?;
            s.cancel.cancel();
            (s.run_id.clone(), s.closed_rx.clone())
        };
        if let Some(run_id) = run_id_opt {
            let _ = self.runs.close(&run_id, "user-requested").await;
        }
        let _ = closed_rx.wait_for(|&done| done).await;
        Ok(true)
    }

    pub async fn close_all(&self) {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .ok()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        for id in ids {
            let _ = self.close_page(&id).await;
        }
    }
}

async fn focus_existing_session(
    session_arc: Arc<Mutex<OpenSession>>,
) -> Result<OpenPageResultDto, CoreError> {
    let (mut launch_rx, cancelled) = {
        let s = session_arc
            .lock()
            .map_err(|_| CoreError::internal("会话锁已损坏"))?;
        (s.launch_rx.clone(), s.cancel.is_cancelled())
    };
    if cancelled {
        return Err(CoreError::new(
            codes::RESOURCE_BUSY,
            "Chrome 窗口正在关闭，请稍后重试",
            true,
        ));
    }

    let launched = loop {
        if let Some(res) = launch_rx.borrow().clone() {
            break res?;
        }
        if launch_rx.changed().await.is_err() {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "Chrome 窗口正在关闭，请稍后重试",
                true,
            ));
        }
    };

    let (manual_opt, target_id_opt, still_cancelled) = session_arc
        .lock()
        .ok()
        .map(|s| {
            (
                s.manual.clone(),
                s.primary_target_id.clone(),
                s.cancel.is_cancelled(),
            )
        })
        .unwrap_or((None, None, true));
    let (Some(manual), Some(target_id)) = (manual_opt, target_id_opt) else {
        return Err(CoreError::new(
            codes::RESOURCE_BUSY,
            "Chrome 窗口正在关闭，请稍后重试",
            true,
        ));
    };
    if still_cancelled || manual.is_closed() {
        return Err(CoreError::new(
            codes::RESOURCE_BUSY,
            "Chrome 窗口正在关闭，请稍后重试",
            true,
        ));
    }
    if manual.activate(&target_id).await.is_err() {
        // [F10] 初始标签页已关闭但同窗口仍有其他存活页面时，自动改选存活页面置前。
        let mut candidates = manual.pages();
        candidates.sort_by_key(|p| !is_chatgpt_url(&p.url));
        let mut activated_target = None;
        for page in candidates {
            if page.target_id == target_id {
                continue;
            }
            if manual.activate(&page.target_id).await.is_ok() {
                activated_target = Some(page.target_id);
                break;
            }
        }
        let Some(next_target_id) = activated_target else {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "Chrome 窗口正在关闭，请稍后重试",
                true,
            ));
        };
        if let Ok(mut s) = session_arc.lock() {
            s.primary_target_id = Some(next_target_id);
        }
    }
    Ok(OpenPageResultDto {
        ok: true,
        url: launched.url,
        message: Some("已切换到现有 Chrome 窗口".into()),
        reused: Some(true),
    })
}

fn is_chatgpt_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .is_some_and(|u| u.scheme() == "https" && u.host_str() == Some("chatgpt.com"))
}
