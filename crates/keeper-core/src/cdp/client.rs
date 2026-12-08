//! 生产级薄 CDP WebSocket 客户端（`tokio-tungstenite` + `serde_json`）。
//!
//! 承接 P0 `cdp_oopif_spike.rs` 已验证模型：
//! - 单条 WebSocket 连接多路复用浏览器级命令与扁平化 `sessionId` 子会话命令；
//! - `Target.detachedFromTarget` 立即拒绝该会话全部在途请求（`-32001`）；
//! - 取消/超时主动清理 `pending` 表，防止长生命周期手动窗口积累悬挂条目；
//! - 仅允许连接 `127.0.0.1` 本地回环调试端点。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{codes, CoreError};

pub const DEFAULT_CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CdpError {
    #[error("Chrome CDP 错误 {code}: {message}")]
    Protocol { code: i64, message: String },
    #[error("Chrome CDP 传输错误：{0}")]
    Transport(String),
    #[error("Chrome CDP 命令超时：{0}")]
    Timeout(String),
    #[error("Chrome CDP 操作已取消")]
    Cancelled,
}

impl CdpError {
    pub fn is_missing_session(&self) -> bool {
        matches!(
            self,
            Self::Protocol { code: -32001, message } if message == "Session with given id not found."
        )
    }

    pub fn is_duplicate_locale(&self) -> bool {
        matches!(
            self,
            Self::Protocol { code: -32000, message }
                if message == "Another locale override is already in effect"
        )
    }
}

impl From<CdpError> for CoreError {
    fn from(error: CdpError) -> Self {
        match error {
            CdpError::Timeout(msg) => CoreError::new(codes::TIMEOUT, msg, true),
            CdpError::Cancelled => CoreError::new(codes::CANCELLED, "操作已取消", false),
            other => CoreError::internal(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    Commit,
    DomContentLoaded,
    Load,
}

type PendingEntry = (Option<String>, oneshot::Sender<Result<Value, CdpError>>);

enum OutboundMessage {
    Command {
        id: u64,
        payload: String,
        session_id: Option<String>,
        tx: oneshot::Sender<Result<Value, CdpError>>,
    },
    Cancel(u64),
    Close,
}

#[derive(Clone)]
pub struct CdpClient {
    cmd_tx: mpsc::UnboundedSender<OutboundMessage>,
    events_tx: broadcast::Sender<CdpEvent>,
    next_id: Arc<AtomicU64>,
    connected: Arc<AtomicBool>,
    intentional_close: Arc<AtomicBool>,
    closed_rx: watch::Receiver<bool>,
}

impl CdpClient {
    /// 连接到本机回环 `ws://127.0.0.1:...` 或 `http://127.0.0.1:...`（自动解析 `/json/version`）。
    pub async fn connect_endpoint(endpoint: &str, timeout: Duration) -> Result<Self, CdpError> {
        let ws_url = resolve_ws_endpoint(endpoint, timeout).await?;
        Self::connect(&ws_url, timeout).await
    }

    /// 连接到已验证的本机回环 `ws://127.0.0.1:...` CDP WebSocket 地址。
    pub async fn connect(ws_url: &str, timeout: Duration) -> Result<Self, CdpError> {
        validate_loopback_ws_url(ws_url)?;

        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(64 << 20))
            .max_frame_size(Some(64 << 20));
        let (ws_stream, _) = tokio::time::timeout(
            timeout,
            tokio_tungstenite::connect_async_with_config(ws_url, Some(ws_config), false),
        )
        .await
        .map_err(|_| CdpError::Timeout("连接 Chrome CDP WebSocket 超时".into()))?
        .map_err(|e| CdpError::Transport(format!("连接 Chrome CDP WebSocket 失败：{e}")))?;

        let (mut ws_sink, mut ws_read) = ws_stream.split();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<OutboundMessage>();
        let (events_tx, _) = broadcast::channel::<CdpEvent>(4096);
        let connected = Arc::new(AtomicBool::new(true));
        let intentional_close = Arc::new(AtomicBool::new(false));
        let (closed_tx, closed_rx) = watch::channel(false);

        let events_tx_bg = events_tx.clone();
        let connected_bg = Arc::clone(&connected);

        tokio::spawn(async move {
            let mut pending: HashMap<u64, PendingEntry> = HashMap::new();

            loop {
                tokio::select! {
                    maybe_out = cmd_rx.recv() => {
                        match maybe_out {
                            Some(OutboundMessage::Command { id, payload, session_id, tx }) => {
                                pending.insert(id, (session_id, tx));
                                if let Err(err) = ws_sink.send(Message::Text(payload.into())).await {
                                    if let Some((_, tx)) = pending.remove(&id) {
                                        let _ = tx.send(Err(CdpError::Transport(err.to_string())));
                                    }
                                    break;
                                }
                            }
                            Some(OutboundMessage::Cancel(id)) => {
                                pending.remove(&id);
                            }
                            Some(OutboundMessage::Close) | None => {
                                let _ = ws_sink.close().await;
                                break;
                            }
                        }
                    }
                    maybe_msg = ws_read.next() => {
                        let Some(Ok(msg)) = maybe_msg else { break; };
                        let text = match msg {
                            Message::Text(t) => t.to_string(),
                            Message::Binary(b) => match String::from_utf8(b.to_vec()) {
                                Ok(s) => s,
                                Err(_) => continue,
                            },
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        let Ok(val) = serde_json::from_str::<Value>(&text) else { continue; };

                        if let Some(id) = val.get("id").and_then(Value::as_u64) {
                            if let Some((_, tx)) = pending.remove(&id) {
                                if let Some(err) = val.get("error") {
                                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                                    let message = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown")
                                        .to_string();
                                    let _ = tx.send(Err(CdpError::Protocol { code, message }));
                                } else {
                                    let result = val.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result));
                                }
                            }
                            continue;
                        }

                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let session_id = val
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            let params = val.get("params").cloned().unwrap_or(Value::Null);

                            if method == "Target.detachedFromTarget" {
                                if let Some(detached) = params.get("sessionId").and_then(Value::as_str) {
                                    let doomed: Vec<u64> = pending
                                        .iter()
                                        .filter_map(|(&id, (sid, _))| {
                                            (sid.as_deref() == Some(detached)).then_some(id)
                                        })
                                        .collect();
                                    for id in doomed {
                                        if let Some((_, tx)) = pending.remove(&id) {
                                            let _ = tx.send(Err(CdpError::Protocol {
                                                code: -32001,
                                                message: "Session with given id not found.".to_string(),
                                            }));
                                        }
                                    }
                                }
                            }

                            let _ = events_tx_bg.send(CdpEvent {
                                session_id,
                                method: method.to_string(),
                                params,
                            });
                        }
                    }
                }
            }

            connected_bg.store(false, Ordering::SeqCst);
            for (_, (_, tx)) in pending.drain() {
                let _ = tx.send(Err(CdpError::Transport("CDP WebSocket 已关闭".into())));
            }
            let _ = closed_tx.send(true);
        });

        Ok(Self {
            cmd_tx,
            events_tx,
            next_id: Arc::new(AtomicU64::new(1)),
            connected,
            intentional_close,
            closed_rx,
        })
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn was_intentionally_closed(&self) -> bool {
        self.intentional_close.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub async fn wait_closed(&self) {
        let mut rx = self.closed_rx.clone();
        let _ = rx.wait_for(|&closed| closed).await;
    }

    /// 主动关闭底层 WebSocket（不向 Chrome 发送 `Browser.close`）。
    pub fn close(&self) {
        self.intentional_close.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(OutboundMessage::Close);
    }

    /// 发送 `Browser.close` 请求 Chrome 优雅落盘并退出，随后关闭 WebSocket。
    pub async fn browser_close(&self, timeout: Duration) -> Result<(), CdpError> {
        self.intentional_close.store(true, Ordering::SeqCst);
        let res = self.send("Browser.close", json!({}), None, timeout).await;
        self.close();
        match res {
            Ok(_) => Ok(()),
            // Chrome 优雅退出时连接常先于应答断开，视为正常收口。
            Err(CdpError::Transport(_)) if !self.is_connected() => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub async fn send(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let cancel = CancellationToken::new();
        self.send_cancellable(method, params, session_id, timeout, &cancel)
            .await
    }

    pub async fn send_cancellable(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, CdpError> {
        if cancel.is_cancelled() {
            return Err(CdpError::Cancelled);
        }
        if !self.is_connected() {
            return Err(CdpError::Transport(
                "Chrome CDP WebSocket 当前不可用".into(),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut body = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            body["sessionId"] = json!(sid);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(OutboundMessage::Command {
                id,
                payload: body.to_string(),
                session_id: session_id.map(ToOwned::to_owned),
                tx,
            })
            .map_err(|_| CdpError::Transport("Chrome CDP 通道已关闭".into()))?;

        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = self.cmd_tx.send(OutboundMessage::Cancel(id));
                Err(CdpError::Cancelled)
            }
            res = tokio::time::timeout(timeout, rx) => {
                match res {
                    Ok(Ok(inner)) => inner,
                    Ok(Err(_)) => Err(CdpError::Transport("Chrome CDP 响应通道已关闭".into())),
                    Err(_) => {
                        let _ = self.cmd_tx.send(OutboundMessage::Cancel(id));
                        Err(CdpError::Timeout(method.to_string()))
                    }
                }
            }
        }
    }

    pub async fn evaluate(
        &self,
        session_id: &str,
        expression: &str,
        await_promise: bool,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, CdpError> {
        let result = self
            .send_cancellable(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": await_promise,
                    "returnByValue": true,
                }),
                Some(session_id),
                timeout,
                cancel,
            )
            .await?;
        if let Some(exc) = result.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("Runtime.evaluate exception");
            return Err(CdpError::Protocol {
                code: -32000,
                message: desc.to_string(),
            });
        }
        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn navigate_and_wait(
        &self,
        session_id: &str,
        url: &str,
        wait_until: WaitUntil,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        if cancel.is_cancelled() {
            return Err(CdpError::Cancelled);
        }
        let deadline = Instant::now() + timeout;
        let remaining_budget = |stage: &str| -> Result<Duration, CdpError> {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                Err(CdpError::Timeout(format!(
                    "页面导航（{stage}）超过 {}ms",
                    timeout.as_millis()
                )))
            } else {
                Ok(rem)
            }
        };

        let mut rx = self.subscribe();
        self.send_cancellable(
            "Page.enable",
            json!({}),
            Some(session_id),
            remaining_budget("Page.enable")?.min(Duration::from_secs(5)),
            cancel,
        )
        .await?;
        self.send_cancellable(
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
            Some(session_id),
            remaining_budget("Page.setLifecycleEventsEnabled")?.min(Duration::from_secs(5)),
            cancel,
        )
        .await?;

        let nav = self
            .send_cancellable(
                "Page.navigate",
                json!({ "url": url }),
                Some(session_id),
                remaining_budget("Page.navigate")?,
                cancel,
            )
            .await?;
        if let Some(err_text) = nav.get("errorText").and_then(Value::as_str) {
            return Err(CdpError::Protocol {
                code: -32000,
                message: format!("页面导航失败：{err_text}"),
            });
        }
        if wait_until == WaitUntil::Commit {
            return Ok(());
        }
        let Some(loader_id) = nav.get("loaderId").and_then(Value::as_str) else {
            return Ok(());
        };
        let frame_id = nav.get("frameId").and_then(Value::as_str).unwrap_or("");
        let target_event = match wait_until {
            WaitUntil::Commit => return Ok(()),
            WaitUntil::DomContentLoaded => "DOMContentLoaded",
            WaitUntil::Load => "load",
        };

        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CdpError::Timeout(format!(
                    "页面导航等待 {target_event} 超过 {}ms",
                    timeout.as_millis()
                )));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(CdpError::Cancelled),
                _ = self.wait_closed() => {
                    return Err(CdpError::Transport("导航期间 CDP 连接已关闭".into()));
                }
                recv = tokio::time::timeout(remaining, rx.recv()) => {
                    match recv {
                        Ok(Ok(evt))
                            if evt.session_id.as_deref() == Some(session_id)
                                && evt.method == "Page.lifecycleEvent"
                                && evt.params.get("loaderId").and_then(Value::as_str) == Some(loader_id)
                                && evt.params.get("frameId").and_then(Value::as_str) == Some(frame_id)
                                && evt.params.get("name").and_then(Value::as_str) == Some(target_event) =>
                        {
                            return Ok(());
                        }
                        Ok(Ok(evt))
                            if evt.method == "Target.detachedFromTarget"
                                && evt.params.get("sessionId").and_then(Value::as_str) == Some(session_id) =>
                        {
                            return Err(CdpError::Transport("导航期间页面已关闭".into()));
                        }
                        Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(broadcast::error::RecvError::Closed)) => {
                            return Err(CdpError::Transport("导航期间 CDP 连接已关闭".into()));
                        }
                        Err(_) => {
                            return Err(CdpError::Timeout(format!(
                                "页面导航等待 {target_event} 超过 {}ms",
                                timeout.as_millis()
                            )));
                        }
                    }
                }
            }
        }
    }

    pub async fn click_at(
        &self,
        session_id: &str,
        x: f64,
        y: f64,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        let timeout = Duration::from_secs(5);
        self.send_cancellable(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
            Some(session_id),
            timeout,
            cancel,
        )
        .await?;
        self.send_cancellable(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            Some(session_id),
            timeout,
            cancel,
        )
        .await?;
        self.send_cancellable(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            Some(session_id),
            timeout,
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn dispatch_key_event(
        &self,
        session_id: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        self.send_cancellable(
            "Input.dispatchKeyEvent",
            params,
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn insert_text(
        &self,
        session_id: &str,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        self.send_cancellable(
            "Input.insertText",
            json!({ "text": text }),
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn current_url(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<String, CdpError> {
        let val = self
            .evaluate(
                session_id,
                "location.href",
                false,
                Duration::from_secs(5),
                cancel,
            )
            .await?;
        Ok(val.as_str().unwrap_or("").to_string())
    }

    pub async fn bring_to_front(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        self.send_cancellable(
            "Page.bringToFront",
            json!({}),
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn press_key(
        &self,
        session_id: &str,
        key: &str,
        code: &str,
        windows_vk: i64,
        modifiers: i64,
        text: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        let mut down = json!({
            "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": windows_vk,
            "nativeVirtualKeyCode": windows_vk,
            "modifiers": modifiers,
        });
        if let Some(t) = text {
            down["text"] = json!(t);
            down["unmodifiedText"] = json!(t);
        }
        self.dispatch_key_event(session_id, down, cancel).await?;
        self.dispatch_key_event(
            session_id,
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": windows_vk,
                "nativeVirtualKeyCode": windows_vk,
                "modifiers": modifiers,
            }),
            cancel,
        )
        .await?;
        Ok(())
    }

    /// 在当前聚焦元素上发送全选（Ctrl+A / macOS Meta+A）+ Backspace 清空输入。
    pub async fn select_all_and_delete(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        // CDP modifiers: Alt=1, Ctrl=2, Meta=4, Shift=8
        let modifier = if cfg!(target_os = "macos") { 4 } else { 2 };
        let commands = ["selectAll"];
        self.dispatch_key_event(
            session_id,
            json!({
                "type": "rawKeyDown",
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65,
                "modifiers": modifier,
                "commands": commands,
            }),
            cancel,
        )
        .await?;
        self.dispatch_key_event(
            session_id,
            json!({
                "type": "keyUp",
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65,
                "modifiers": modifier,
            }),
            cancel,
        )
        .await?;
        self.press_key(session_id, "Backspace", "Backspace", 8, 0, None, cancel)
            .await?;
        Ok(())
    }

    /// 插入可能包含换行的文本（行间用 Shift+Enter，兼容 `<textarea>` 与 ProseMirror `contenteditable`）。
    pub async fn insert_multiline_text(
        &self,
        session_id: &str,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let lines: Vec<&str> = normalized.split('\n').collect();
        for (idx, line) in lines.iter().enumerate() {
            if !line.is_empty() {
                self.insert_text(session_id, line, cancel).await?;
            }
            if idx + 1 < lines.len() {
                self.press_key(session_id, "Enter", "Enter", 13, 8, Some("\r"), cancel)
                    .await?;
            }
        }
        Ok(())
    }

    /// 刷新当前页面并等待生命周期事件。
    pub async fn reload_and_wait(
        &self,
        session_id: &str,
        wait_until: WaitUntil,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        if cancel.is_cancelled() {
            return Err(CdpError::Cancelled);
        }
        let deadline = Instant::now() + timeout;
        let mut rx = self.subscribe();
        self.send_cancellable(
            "Page.enable",
            json!({}),
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        self.send_cancellable(
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        let frame_tree = self
            .send_cancellable(
                "Page.getFrameTree",
                json!({}),
                Some(session_id),
                Duration::from_secs(5),
                cancel,
            )
            .await?;
        let main_frame_id = frame_tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        self.send_cancellable(
            "Page.reload",
            json!({}),
            Some(session_id),
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(500)),
            cancel,
        )
        .await?;

        if wait_until == WaitUntil::Commit {
            return Ok(());
        }
        let target_event = match wait_until {
            WaitUntil::Commit => return Ok(()),
            WaitUntil::DomContentLoaded => "DOMContentLoaded",
            WaitUntil::Load => "load",
        };
        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CdpError::Timeout(format!(
                    "页面刷新等待 {target_event} 超过 {}ms",
                    timeout.as_millis()
                )));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(CdpError::Cancelled),
                _ = self.wait_closed() => {
                    return Err(CdpError::Transport("刷新期间 CDP 连接已关闭".into()));
                }
                recv = tokio::time::timeout(remaining, rx.recv()) => {
                    match recv {
                        Ok(Ok(evt))
                            if evt.session_id.as_deref() == Some(session_id)
                                && evt.method == "Page.lifecycleEvent"
                                && (main_frame_id.is_empty()
                                    || evt.params.get("frameId").and_then(Value::as_str) == Some(main_frame_id.as_str()))
                                && evt.params.get("name").and_then(Value::as_str) == Some(target_event) =>
                        {
                            return Ok(());
                        }
                        Ok(Ok(evt))
                            if evt.method == "Target.detachedFromTarget"
                                && evt.params.get("sessionId").and_then(Value::as_str) == Some(session_id) =>
                        {
                            return Err(CdpError::Transport("刷新期间页面已关闭".into()));
                        }
                        Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(broadcast::error::RecvError::Closed)) => {
                            return Err(CdpError::Transport("刷新期间 CDP 连接已关闭".into()));
                        }
                        Err(_) => {
                            return Err(CdpError::Timeout(format!(
                                "页面刷新等待 {target_event} 超过 {}ms",
                                timeout.as_millis()
                            )));
                        }
                    }
                }
            }
        }
    }

    pub async fn clear_browser_cookies(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        self.send_cancellable(
            "Network.clearBrowserCookies",
            json!({}),
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn get_all_cookies(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Value>, CdpError> {
        let res = self
            .send_cancellable(
                "Storage.getCookies",
                json!({}),
                Some(session_id),
                Duration::from_secs(5),
                cancel,
            )
            .await?;
        Ok(res
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn clear_data_for_origin(
        &self,
        session_id: &str,
        origin: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CdpError> {
        self.send_cancellable(
            "Storage.clearDataForOrigin",
            json!({ "origin": origin, "storageTypes": "all" }),
            Some(session_id),
            Duration::from_secs(5),
            cancel,
        )
        .await?;
        Ok(())
    }
}

pub fn validate_loopback_ws_url(ws_url: &str) -> Result<Url, CdpError> {
    let parsed = Url::parse(ws_url)
        .map_err(|_| CdpError::Transport("无效的 Chrome CDP WebSocket 地址".into()))?;
    if parsed.scheme() != "ws" || parsed.host_str() != Some("127.0.0.1") {
        return Err(CdpError::Transport(
            "Chrome CDP 必须使用本机 127.0.0.1 WebSocket 端点".into(),
        ));
    }
    Ok(parsed)
}

pub async fn resolve_ws_endpoint(endpoint: &str, timeout: Duration) -> Result<String, CdpError> {
    let parsed = Url::parse(endpoint)
        .map_err(|_| CdpError::Transport("无效的 Chrome CDP 端点地址".into()))?;
    if parsed.host_str() != Some("127.0.0.1") {
        return Err(CdpError::Transport(
            "Chrome CDP 必须使用本机 127.0.0.1 端点".into(),
        ));
    }
    if parsed.scheme() == "ws" {
        return Ok(endpoint.to_string());
    }
    if parsed.scheme() != "http" {
        return Err(CdpError::Transport("不支持的 Chrome CDP 端点协议".into()));
    }
    let version_url = parsed
        .join("/json/version")
        .map_err(|_| CdpError::Transport("无法构造 /json/version 端点".into()))?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
        .map_err(|e| CdpError::Transport(format!("创建本地 CDP HTTP 客户端失败：{e}")))?;
    let resp = http
        .get(version_url)
        .send()
        .await
        .map_err(|e| CdpError::Transport(format!("读取 /json/version 失败：{e}")))?;
    if !resp.status().is_success() {
        return Err(CdpError::Transport(format!(
            "Chrome DevTools /json/version 返回 HTTP {}",
            resp.status().as_u16()
        )));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| CdpError::Transport(format!("解析 /json/version JSON 失败：{e}")))?;
    let ws = body
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            CdpError::Transport("Chrome DevTools 响应缺少 webSocketDebuggerUrl".into())
        })?;
    validate_loopback_ws_url(ws)?;
    Ok(ws.to_string())
}
