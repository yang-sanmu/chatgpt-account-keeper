//! 轻量手动浏览模式 CDP 控制适配器（对齐 `docs/SINGLE_PROCESS_ARCHITECTURE.md` §4.1 与 `src/manualBrowser.js`）。
//!
//! 关键不变量：
//! - 仅开启 `Target.setDiscoverTargets(filter: [{ type: "page" }])`，**不启用** `Runtime` / `Network` / `Log`；
//! - 导航、ChatGPT 会话采样均采用按需临时 `Target.attachToTarget` → 单次调用 → 立即 `Target.detachFromTarget`；
//! - 最后一个普通页面关闭或 WebSocket 断开时自动发出关闭通知，驱动 `BrowserRun` 回收进程树。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, Notify};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::cdp::client::{CdpClient, CdpError, WaitUntil, DEFAULT_CDP_COMMAND_TIMEOUT};

#[derive(Debug, Clone)]
pub struct ManualPageInfo {
    pub target_id: String,
    pub url: String,
}

pub struct ManualBrowser {
    client: CdpClient,
    pages: Arc<Mutex<HashMap<String, ManualPageInfo>>>,
    tz_sessions: Arc<Mutex<HashMap<String, String>>>,
    closed: Arc<AtomicBool>,
    closed_notify: Arc<Notify>,
    abort: AbortHandle,
}

impl ManualBrowser {
    /// 在已建立的 `CdpClient` 上启动轻量手动模式。
    /// `timezone_override` 仅用于非固定环境的继承分组时区覆盖（不启用 `Runtime`/`Network`/`Log`）。
    pub async fn attach(
        client: CdpClient,
        timezone_override: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Self, CdpError> {
        let pages: Arc<Mutex<HashMap<String, ManualPageInfo>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let tz_sessions: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let initialized = Arc::new(AtomicBool::new(false));
        let closed_notify = Arc::new(Notify::new());

        let tz_opt = timezone_override.filter(|s| !s.trim().is_empty());
        let mut rx = client.subscribe();

        let bg_client = client.clone();
        let bg_pages = Arc::clone(&pages);
        let bg_tz_sessions = Arc::clone(&tz_sessions);
        let bg_closed = Arc::clone(&closed);
        let bg_init = Arc::clone(&initialized);
        let bg_notify = Arc::clone(&closed_notify);
        let bg_tz = tz_opt.clone();

        let task = tokio::spawn(async move {
            loop {
                let evt = match rx.recv().await {
                    Ok(e) => e,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                match evt.method.as_str() {
                    "Target.targetCreated" | "Target.targetInfoChanged" => {
                        if let Some(info) = evt.params.get("targetInfo") {
                            let is_new = record_page_target(&bg_pages, &bg_closed, info);
                            if is_new {
                                if let (Some(ref tz), Some(tid)) =
                                    (&bg_tz, info.get("targetId").and_then(Value::as_str))
                                {
                                    let c = bg_client.clone();
                                    let tz_map = Arc::clone(&bg_tz_sessions);
                                    let tz_val = tz.clone();
                                    let tid_owned = tid.to_string();
                                    tokio::spawn(async move {
                                        let _ = apply_timezone_to_target(
                                            &c, &tz_map, &tid_owned, &tz_val,
                                        )
                                        .await;
                                    });
                                }
                            }
                        }
                    }
                    "Target.targetDestroyed" => {
                        if let Some(tid) = evt.params.get("targetId").and_then(Value::as_str) {
                            let removed = bg_pages
                                .lock()
                                .ok()
                                .and_then(|mut g| g.remove(tid))
                                .is_some();
                            let detach_sid =
                                bg_tz_sessions.lock().ok().and_then(|mut g| g.remove(tid));
                            if let Some(sid) = detach_sid {
                                let c = bg_client.clone();
                                tokio::spawn(async move {
                                    let _ = c
                                        .send(
                                            "Target.detachFromTarget",
                                            json!({ "sessionId": sid }),
                                            None,
                                            Duration::from_secs(3),
                                        )
                                        .await;
                                });
                            }
                            if removed
                                && bg_init.load(Ordering::SeqCst)
                                && bg_pages.lock().map(|g| g.is_empty()).unwrap_or(true)
                            {
                                bg_closed.store(true, Ordering::SeqCst);
                                bg_notify.notify_waiters();
                            }
                        }
                    }
                    _ => {}
                }
            }
            bg_closed.store(true, Ordering::SeqCst);
            bg_notify.notify_waiters();
        });
        let abort = task.abort_handle();

        let filter = json!([{ "type": "page" }]);
        let setup_res = async {
            client
                .send_cancellable(
                    "Target.setDiscoverTargets",
                    json!({ "discover": true, "filter": filter }),
                    None,
                    DEFAULT_CDP_COMMAND_TIMEOUT,
                    cancel,
                )
                .await?;
            let targets = client
                .send_cancellable(
                    "Target.getTargets",
                    json!({ "filter": [{ "type": "page" }] }),
                    None,
                    DEFAULT_CDP_COMMAND_TIMEOUT,
                    cancel,
                )
                .await?;
            if let Some(arr) = targets.get("targetInfos").and_then(Value::as_array) {
                for info in arr {
                    record_page_target(&pages, &closed, info);
                }
            }
            if let Some(ref tz) = tz_opt {
                let ids: Vec<String> = pages
                    .lock()
                    .map(|g| g.keys().cloned().collect())
                    .unwrap_or_default();
                for tid in ids {
                    let _ = apply_timezone_to_target(&client, &tz_sessions, &tid, tz).await;
                }
            }
            initialized.store(true, Ordering::SeqCst);
            Ok::<(), CdpError>(())
        }
        .await;

        if let Err(err) = setup_res {
            abort.abort();
            return Err(err);
        }

        Ok(Self {
            client,
            pages,
            tz_sessions,
            closed,
            closed_notify,
            abort,
        })
    }

    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || !self.client.is_connected()
    }

    pub async fn wait_closed(&self) {
        if self.is_closed() {
            return;
        }
        let notified = self.closed_notify.notified();
        if self.is_closed() {
            return;
        }
        tokio::select! {
            _ = notified => {}
            _ = self.client.wait_closed() => {}
        }
    }

    pub fn pages(&self) -> Vec<ManualPageInfo> {
        self.pages
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn ensure_primary_page(
        &self,
        cancel: &CancellationToken,
    ) -> Result<String, CdpError> {
        let existing = self.pages();
        if let Some(blank) = existing.iter().find(|p| p.url == "about:blank") {
            return Ok(blank.target_id.clone());
        }
        if let Some(first) = existing.first() {
            return Ok(first.target_id.clone());
        }
        let created = self
            .client
            .send_cancellable(
                "Target.createTarget",
                json!({ "url": "about:blank" }),
                None,
                DEFAULT_CDP_COMMAND_TIMEOUT,
                cancel,
            )
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::Transport("Target.createTarget 缺少 targetId".into()))?
            .to_string();
        if let Ok(mut guard) = self.pages.lock() {
            guard.insert(
                target_id.clone(),
                ManualPageInfo {
                    target_id: target_id.clone(),
                    url: "about:blank".into(),
                },
            );
        }
        Ok(target_id)
    }

    pub async fn activate(&self, target_id: &str) -> Result<(), CdpError> {
        self.client
            .send(
                "Target.activateTarget",
                json!({ "targetId": target_id }),
                None,
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    /// 按需临时 attach → 导航等待 → 立即 detach。
    pub async fn navigate(
        &self,
        target_id: &str,
        url: &str,
        wait_until: WaitUntil,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        let attached = self
            .client
            .send_cancellable(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
                Duration::from_secs(5),
                cancel,
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::Transport("Target.attachToTarget 缺少 sessionId".into()))?
            .to_string();
        let nav_res = self
            .client
            .navigate_and_wait(&session_id, url, wait_until, timeout, cancel)
            .await;
        let _ = self
            .client
            .send(
                "Target.detachFromTarget",
                json!({ "sessionId": session_id }),
                None,
                Duration::from_secs(3),
            )
            .await;
        nav_res
    }

    /// 仅在匹配预期源（如 `https://chatgpt.com`）的页面上按需临时 attach 执行一次 `Runtime.evaluate` 后立即 detach。
    pub async fn evaluate_on_origin(
        &self,
        target_id: &str,
        expected_origin: &str,
        expression: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, CdpError> {
        let current_url = self
            .pages
            .lock()
            .ok()
            .and_then(|g| g.get(target_id).map(|p| p.url.clone()))
            .ok_or_else(|| CdpError::Transport("浏览器页面已关闭".into()))?;
        let parsed =
            Url::parse(&current_url).map_err(|_| CdpError::Transport("页面 URL 无效".into()))?;
        if parsed.origin().ascii_serialization() != expected_origin {
            return Err(CdpError::Transport("页面源不匹配，跳过采样".into()));
        }

        let origin_json = serde_json::to_string(expected_origin)
            .map_err(|e| CdpError::Transport(e.to_string()))?;
        let guarded_expr = format!(
            "(() => {{ if (location.origin !== {origin_json}) throw new Error('Page origin changed'); return ({expression}); }})()"
        );

        let attached = self
            .client
            .send_cancellable(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
                Duration::from_secs(5),
                cancel,
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::Transport("Target.attachToTarget 缺少 sessionId".into()))?
            .to_string();

        let eval_res = self
            .client
            .evaluate(&session_id, &guarded_expr, true, timeout, cancel)
            .await;
        let _ = self
            .client
            .send(
                "Target.detachFromTarget",
                json!({ "sessionId": session_id }),
                None,
                Duration::from_secs(3),
            )
            .await;
        eval_res
    }
}

impl Drop for ManualBrowser {
    fn drop(&mut self) {
        self.abort.abort();
        if let Ok(mut guard) = self.tz_sessions.lock() {
            guard.clear();
        }
    }
}

fn record_page_target(
    pages: &Arc<Mutex<HashMap<String, ManualPageInfo>>>,
    closed: &Arc<AtomicBool>,
    info: &Value,
) -> bool {
    if closed.load(Ordering::SeqCst) {
        return false;
    }
    if info.get("type").and_then(Value::as_str) != Some("page") {
        return false;
    }
    if info.get("subtype").and_then(Value::as_str) == Some("prerender") {
        return false;
    }
    let Some(target_id) = info.get("targetId").and_then(Value::as_str) else {
        return false;
    };
    let url = info
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Ok(mut guard) = pages.lock() else {
        return false;
    };
    let is_new = !guard.contains_key(target_id);
    guard.insert(
        target_id.to_string(),
        ManualPageInfo {
            target_id: target_id.to_string(),
            url,
        },
    );
    is_new
}

async fn apply_timezone_to_target(
    client: &CdpClient,
    tz_sessions: &Arc<Mutex<HashMap<String, String>>>,
    target_id: &str,
    timezone_id: &str,
) -> Result<(), CdpError> {
    if tz_sessions
        .lock()
        .map(|g| g.contains_key(target_id))
        .unwrap_or(false)
    {
        return Ok(());
    }
    let attached = client
        .send(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
            Duration::from_secs(5),
        )
        .await?;
    let Some(session_id) = attached.get("sessionId").and_then(Value::as_str) else {
        return Ok(());
    };
    let res = client
        .send(
            "Emulation.setTimezoneOverride",
            json!({ "timezoneId": timezone_id }),
            Some(session_id),
            Duration::from_secs(5),
        )
        .await;
    if res.is_ok() {
        if let Ok(mut guard) = tz_sessions.lock() {
            guard.insert(target_id.to_string(), session_id.to_string());
        }
    } else {
        let _ = client
            .send(
                "Target.detachFromTarget",
                json!({ "sessionId": session_id }),
                None,
                Duration::from_secs(3),
            )
            .await;
    }
    res.map(|_| ())
}
