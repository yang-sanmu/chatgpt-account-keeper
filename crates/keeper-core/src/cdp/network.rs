//! 自动化模式网络响应采集器（`(sessionId, requestId)` 精确配对 + 按需 `Fetch.enable` 逃生阀）。
//!
//! 严格对齐 `docs/SINGLE_PROCESS_ARCHITECTURE.md` §4.1：
//! - 默认通过 `(sessionId, requestId)` 配对 `Network.requestWillBeSent` + `Network.responseReceived` +
//!   `Network.loadingFinished` 后读取 `Network.getResponseBody`；
//! - 仅在确实需要响应拦截逃生阀时启用 `FetchResponseInterceptor`，且严格将 `urlPattern` 与
//!   `requestStage: "Response"` 放在 `patterns` 同一项内，读取完毕立刻 `Fetch.continueResponse` 放行。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::{broadcast, Notify};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::cdp::client::{CdpClient, CdpError};

#[derive(Debug, Clone)]
pub struct CapturedExchange {
    pub session_id: String,
    pub request_id: String,
    pub url: String,
    pub method: String,
    pub post_data: Option<String>,
    pub status: Option<u16>,
    pub headers: HashMap<String, String>,
    pub body: Option<String>,
    pub loading_failed: Option<String>,
}

struct PendingNetRequest {
    url: String,
    method: String,
    post_data: Option<String>,
    status: Option<u16>,
    headers: HashMap<String, String>,
}

/// 按 `(sessionId, requestId)` 采集匹配 URL 的网络请求与响应体。
pub struct NetworkCollector {
    exchanges: Arc<Mutex<Vec<CapturedExchange>>>,
    notify: Arc<Notify>,
    exchange_tx: broadcast::Sender<CapturedExchange>,
    abort: AbortHandle,
}

impl NetworkCollector {
    pub fn start(client: CdpClient, url_substring: impl Into<String>) -> Self {
        let filter = url_substring.into();
        Self::start_matching(client, move |url| {
            filter.is_empty() || url.contains(&filter)
        })
    }

    pub fn start_matching<F>(client: CdpClient, matcher: F) -> Self
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        Self::start_with_history(client, matcher, true)
    }

    /// 流式采集模式：仅通过 `subscribe()` 向在线订阅者派发匹配回包，不在内部累积历史响应体，
    /// 避免长会话或批量操作期间持续保留已消费的大响应正文。
    pub fn start_streaming<F>(client: CdpClient, matcher: F) -> Self
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        Self::start_with_history(client, matcher, false)
    }

    fn start_with_history<F>(client: CdpClient, matcher: F, retain_history: bool) -> Self
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let (exchange_tx, _) = broadcast::channel::<CapturedExchange>(256);
        let mut rx = client.subscribe();

        let out_ref = Arc::clone(&exchanges);
        let notify_ref = Arc::clone(&notify);
        let tx_ref = exchange_tx.clone();
        let task = tokio::spawn(async move {
            let mut inflight: HashMap<(String, String), PendingNetRequest> = HashMap::new();
            loop {
                let evt = match rx.recv().await {
                    Ok(e) => e,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                let Some(sid) = evt.session_id else {
                    continue;
                };
                match evt.method.as_str() {
                    "Network.requestWillBeSent" => {
                        let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let url = evt
                            .params
                            .pointer("/request/url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !matcher(&url) {
                            continue;
                        }
                        let method = evt
                            .params
                            .pointer("/request/method")
                            .and_then(Value::as_str)
                            .unwrap_or("GET")
                            .to_string();
                        let post_data = evt
                            .params
                            .pointer("/request/postData")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        inflight.insert(
                            (sid, req_id.to_string()),
                            PendingNetRequest {
                                url,
                                method,
                                post_data,
                                status: None,
                                headers: HashMap::new(),
                            },
                        );
                    }
                    "Network.responseReceived" => {
                        let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let key = (sid.clone(), req_id.to_string());
                        if let Some(entry) = inflight.get_mut(&key) {
                            entry.status = evt
                                .params
                                .pointer("/response/status")
                                .and_then(Value::as_u64)
                                .map(|s| s as u16);
                            if let Some(obj) = evt
                                .params
                                .pointer("/response/headers")
                                .and_then(Value::as_object)
                            {
                                entry.headers = extract_headers_object(obj);
                            }
                            // 429 响应头已明确给出限流状态与 Retry-After，不等响应体完成即可立即派发，避免断流丢冷却
                            if entry.status == Some(429) {
                                if let Some(done) = inflight.remove(&key) {
                                    let exchange = CapturedExchange {
                                        session_id: sid,
                                        request_id: req_id.to_string(),
                                        url: done.url,
                                        method: done.method,
                                        post_data: done.post_data,
                                        status: done.status,
                                        headers: done.headers,
                                        body: None,
                                        loading_failed: None,
                                    };
                                    if retain_history {
                                        if let Ok(mut guard) = out_ref.lock() {
                                            guard.push(exchange.clone());
                                        }
                                        notify_ref.notify_waiters();
                                    }
                                    let _ = tx_ref.send(exchange);
                                }
                            }
                        }
                    }
                    "Network.loadingFinished" => {
                        let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let Some(entry) = inflight.remove(&(sid.clone(), req_id.to_string()))
                        else {
                            continue;
                        };
                        let c = client.clone();
                        let out = Arc::clone(&out_ref);
                        let n = Arc::clone(&notify_ref);
                        let tx = tx_ref.clone();
                        let req_id_owned = req_id.to_string();
                        tokio::spawn(async move {
                            let body = c
                                .send(
                                    "Network.getResponseBody",
                                    json!({ "requestId": req_id_owned }),
                                    Some(&sid),
                                    Duration::from_secs(5),
                                )
                                .await
                                .ok()
                                .and_then(decode_cdp_body);
                            let exchange = CapturedExchange {
                                session_id: sid,
                                request_id: req_id_owned,
                                url: entry.url,
                                method: entry.method,
                                post_data: entry.post_data,
                                status: entry.status,
                                headers: entry.headers,
                                body,
                                loading_failed: None,
                            };
                            if retain_history {
                                if let Ok(mut guard) = out.lock() {
                                    guard.push(exchange.clone());
                                }
                                n.notify_waiters();
                            }
                            let _ = tx.send(exchange);
                        });
                    }
                    "Network.loadingFailed" => {
                        let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        if let Some(entry) = inflight.remove(&(sid.clone(), req_id.to_string())) {
                            let err_text = evt
                                .params
                                .get("errorText")
                                .and_then(Value::as_str)
                                .unwrap_or("loadingFailed")
                                .to_string();
                            let exchange = CapturedExchange {
                                session_id: sid,
                                request_id: req_id.to_string(),
                                url: entry.url,
                                method: entry.method,
                                post_data: entry.post_data,
                                status: entry.status,
                                headers: entry.headers,
                                body: None,
                                loading_failed: Some(err_text),
                            };
                            if retain_history {
                                if let Ok(mut guard) = out_ref.lock() {
                                    guard.push(exchange.clone());
                                }
                                notify_ref.notify_waiters();
                            }
                            let _ = tx_ref.send(exchange);
                        }
                    }
                    _ => {}
                }
            }
        });

        Self {
            exchanges,
            notify,
            exchange_tx,
            abort: task.abort_handle(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CapturedExchange> {
        self.exchange_tx.subscribe()
    }

    pub fn len(&self) -> usize {
        self.exchanges.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn snapshot(&self) -> Vec<CapturedExchange> {
        self.exchanges.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub async fn wait_for<F>(
        &self,
        start_index: usize,
        timeout: Duration,
        cancel: &CancellationToken,
        predicate: F,
    ) -> Result<CapturedExchange, CdpError>
    where
        F: Fn(&CapturedExchange) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            if let Ok(guard) = self.exchanges.lock() {
                if let Some(found) = guard
                    .iter()
                    .skip(start_index)
                    .find(|e| predicate(e))
                    .cloned()
                {
                    return Ok(found);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CdpError::Timeout(
                    "等待匹配的 (sessionId, requestId) 网络回包超时".into(),
                ));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(CdpError::Cancelled),
                _ = tokio::time::timeout(remaining.min(Duration::from_millis(100)), self.notify.notified()) => {}
            }
        }
    }
}

impl Drop for NetworkCollector {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// 按需 `Fetch.enable` 响应阶段拦截逃生阀：
/// 仅拦截匹配 `url_pattern` 的 `Response` 阶段，读完响应体立即 `Fetch.continueResponse` 放行。
pub struct FetchResponseInterceptor {
    client: CdpClient,
    session_id: String,
    exchanges: Arc<Mutex<Vec<CapturedExchange>>>,
    notify: Arc<Notify>,
    tx: broadcast::Sender<CapturedExchange>,
    abort: AbortHandle,
}

impl FetchResponseInterceptor {
    pub async fn enable(
        client: CdpClient,
        session_id: impl Into<String>,
        url_pattern: impl Into<String>,
    ) -> Result<Self, CdpError> {
        let session_id = session_id.into();
        let url_pattern = url_pattern.into();
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let (tx, _) = broadcast::channel(64);
        let mut rx = client.subscribe();

        // 严格将 urlPattern 与 requestStage 放在 patterns 同一项，避免拦截全页请求。
        client
            .send(
                "Fetch.enable",
                json!({
                    "patterns": [{
                        "urlPattern": url_pattern,
                        "requestStage": "Response"
                    }]
                }),
                Some(&session_id),
                Duration::from_secs(5),
            )
            .await?;

        let bg_client = client.clone();
        let bg_sid = session_id.clone();
        let out_ref = Arc::clone(&exchanges);
        let notify_ref = Arc::clone(&notify);
        let tx_ref = tx.clone();
        let task = tokio::spawn(async move {
            loop {
                let evt = match rx.recv().await {
                    Ok(e) => e,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if evt.method != "Fetch.requestPaused"
                    || evt.session_id.as_deref() != Some(bg_sid.as_str())
                {
                    continue;
                }
                let Some(request_id) = evt.params.get("requestId").and_then(Value::as_str) else {
                    continue;
                };
                let url = evt
                    .params
                    .pointer("/request/url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let method = evt
                    .params
                    .pointer("/request/method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                let post_data = evt
                    .params
                    .pointer("/request/postData")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let status = evt
                    .params
                    .get("responseStatusCode")
                    .and_then(Value::as_u64)
                    .map(|s| s as u16);
                let headers = evt
                    .params
                    .get("responseHeaders")
                    .and_then(Value::as_array)
                    .map(|arr| extract_headers_array(arr))
                    .unwrap_or_default();
                let req_id_owned = request_id.to_string();
                let c = bg_client.clone();
                let sid = bg_sid.clone();
                let out = Arc::clone(&out_ref);
                let n = Arc::clone(&notify_ref);
                let tx_item = tx_ref.clone();
                tokio::spawn(async move {
                    let body = c
                        .send(
                            "Fetch.getResponseBody",
                            json!({ "requestId": req_id_owned }),
                            Some(&sid),
                            Duration::from_secs(5),
                        )
                        .await
                        .ok()
                        .and_then(decode_cdp_body);
                    // 读完立即放行，避免阻塞页面。
                    let _ = c
                        .send(
                            "Fetch.continueResponse",
                            json!({ "requestId": req_id_owned }),
                            Some(&sid),
                            Duration::from_secs(5),
                        )
                        .await;
                    let exchange = CapturedExchange {
                        session_id: sid,
                        request_id: req_id_owned,
                        url,
                        method,
                        post_data,
                        status,
                        headers,
                        body,
                        loading_failed: None,
                    };
                    if let Ok(mut guard) = out.lock() {
                        guard.push(exchange.clone());
                    }
                    let _ = tx_item.send(exchange);
                    n.notify_waiters();
                });
            }
        });

        Ok(Self {
            client,
            session_id,
            exchanges,
            notify,
            tx,
            abort: task.abort_handle(),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CapturedExchange> {
        self.tx.subscribe()
    }

    pub fn snapshot(&self) -> Vec<CapturedExchange> {
        self.exchanges.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub async fn disable(self) {
        self.abort.abort();
        let _ = self
            .client
            .send(
                "Fetch.disable",
                json!({}),
                Some(&self.session_id),
                Duration::from_secs(3),
            )
            .await;
    }

    pub async fn wait_for<F>(
        &self,
        start_index: usize,
        timeout: Duration,
        cancel: &CancellationToken,
        predicate: F,
    ) -> Result<CapturedExchange, CdpError>
    where
        F: Fn(&CapturedExchange) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            if let Ok(guard) = self.exchanges.lock() {
                if let Some(found) = guard
                    .iter()
                    .skip(start_index)
                    .find(|e| predicate(e))
                    .cloned()
                {
                    return Ok(found);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CdpError::Timeout("等待 Fetch 拦截响应超时".into()));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(CdpError::Cancelled),
                _ = tokio::time::timeout(remaining.min(Duration::from_millis(100)), self.notify.notified()) => {}
            }
        }
    }
}

impl Drop for FetchResponseInterceptor {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

fn extract_headers_object(obj: &serde_json::Map<String, Value>) -> HashMap<String, String> {
    let mut out = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            out.insert(k.to_ascii_lowercase(), s.to_string());
        }
    }
    out
}

pub(crate) fn extract_headers_array(arr: &[Value]) -> HashMap<String, String> {
    let mut out = HashMap::with_capacity(arr.len());
    for item in arr {
        if let (Some(name), Some(val)) = (
            item.get("name").and_then(Value::as_str),
            item.get("value").and_then(Value::as_str),
        ) {
            out.insert(name.to_ascii_lowercase(), val.to_string());
        }
    }
    out
}

pub(crate) fn decode_cdp_body(value: Value) -> Option<String> {
    let raw = value.get("body").and_then(Value::as_str)?;
    let encoded = value
        .get("base64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !encoded {
        return Some(raw.to_string());
    }
    base64::engine::general_purpose::STANDARD
        .decode(raw.as_bytes())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}
