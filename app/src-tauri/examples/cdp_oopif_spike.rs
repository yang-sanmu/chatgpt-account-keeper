//! P0 验证 A：自研薄 CDP 客户端本地双源 OOPIF 夹具。
//!
//! 在完全隔离的本地环境中用真实本机 Google Chrome 验证：
//! 1. Headless 身份探测 + 浏览器级 UA-CH 屏障：首请求头与页面内 `navigator.userAgentData`
//!    一致且主页面/OOPIF 均不含 `HeadlessChrome`；
//! 2. 双源 OOPIF（`http://127.0.0.1:<portA>` 嵌入 `http://localhost:<portB>` 子帧）：
//!    断言子帧拥有独立 CDP `sessionId`；在子帧内经原生 `Input.*` 填写标签/备注并提交 POST，
//!    按 `(sessionId, requestId)` 配对 `requestWillBeSent` + `responseReceived` + `loadingFinished`
//!    再调用 `Network.getResponseBody`；
//! 3. 硬验收线（零重发）：模拟服务端提交成功但丢回包，验证仅通过列表同步核对，
//!    暂未查到时保留 `pending_verify`，后续同步查到后收敛，全程零重发；
//! 4. 重登跨页跳转后响应 `CancellationToken` 可靠取消；
//! 5. `chat` 提交后回复延迟回显（含流式更新）时仍严格只提交一次。
//!
//! 运行方式：
//! ```powershell
//! cd app/src-tauri
//! cargo run --example cdp_oopif_spike
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// ============================================================================
// 1. 极薄 CDP 客户端（tokio-tungstenite + serde_json）
// ============================================================================

#[derive(Debug, Clone)]
struct CdpEvent {
    session_id: Option<String>,
    method: String,
    params: Value,
}

#[derive(Debug)]
enum CdpError {
    Protocol { code: i64, message: String },
    Transport(String),
    Timeout(String),
    Cancelled,
}

impl CdpError {
    fn is_missing_session(&self) -> bool {
        matches!(
            self,
            Self::Protocol { code: -32001, message } if message == "Session with given id not found."
        )
    }

    fn is_duplicate_locale(&self) -> bool {
        matches!(
            self,
            Self::Protocol { code: -32000, message } if message == "Another locale override is already in effect"
        )
    }
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol { code, message } => write!(f, "CDP error {code}: {message}"),
            Self::Transport(msg) => write!(f, "CDP transport error: {msg}"),
            Self::Timeout(method) => write!(f, "CDP timeout: {method}"),
            Self::Cancelled => write!(f, "CDP cancelled"),
        }
    }
}

type PendingEntry = (Option<String>, oneshot::Sender<Result<Value, CdpError>>);

struct OutboundCommand {
    id: u64,
    payload: String,
    session_id: Option<String>,
    tx: oneshot::Sender<Result<Value, CdpError>>,
}

#[derive(Clone)]
struct CdpClient {
    cmd_tx: mpsc::UnboundedSender<OutboundCommand>,
    events_tx: broadcast::Sender<CdpEvent>,
    next_id: Arc<AtomicU64>,
}

impl CdpClient {
    async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws_stream, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(ws_url),
        )
        .await
        .map_err(|_| "连接 Chrome CDP WebSocket 超时".to_string())?
        .map_err(|e| format!("连接 Chrome CDP WebSocket 失败: {e}"))?;

        let (mut ws_sink, mut ws_read) = ws_stream.split();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<OutboundCommand>();
        let (events_tx, _) = broadcast::channel::<CdpEvent>(4096);
        let events_tx_bg = events_tx.clone();

        tokio::spawn(async move {
            let mut pending: HashMap<u64, PendingEntry> = HashMap::new();

            loop {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => {
                        let Some(cmd) = maybe_cmd else { break; };
                        pending.insert(cmd.id, (cmd.session_id, cmd.tx));
                        if let Err(err) = ws_sink.send(Message::Text(cmd.payload.into())).await {
                            if let Some((_, tx)) = pending.remove(&cmd.id) {
                                let _ = tx.send(Err(CdpError::Transport(err.to_string())));
                            }
                            break;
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

            for (_, (_, tx)) in pending.drain() {
                let _ = tx.send(Err(CdpError::Transport("CDP WebSocket closed".to_string())));
            }
        });

        Ok(Self {
            cmd_tx,
            events_tx,
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    async fn send(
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

    async fn send_cancellable(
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
            .send(OutboundCommand {
                id,
                payload: body.to_string(),
                session_id: session_id.map(ToOwned::to_owned),
                tx,
            })
            .map_err(|_| CdpError::Transport("CDP channel closed".to_string()))?;

        tokio::select! {
            _ = cancel.cancelled() => Err(CdpError::Cancelled),
            res = tokio::time::timeout(timeout, rx) => {
                match res {
                    Ok(Ok(inner)) => inner,
                    Ok(Err(_)) => Err(CdpError::Transport("CDP response dropped".to_string())),
                    Err(_) => Err(CdpError::Timeout(method.to_string())),
                }
            }
        }
    }

    async fn evaluate(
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

    async fn click_at(&self, session_id: &str, x: f64, y: f64) -> Result<(), CdpError> {
        let timeout = Duration::from_secs(5);
        self.send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
            Some(session_id),
            timeout,
        )
        .await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            Some(session_id),
            timeout,
        )
        .await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            Some(session_id),
            timeout,
        )
        .await?;
        Ok(())
    }

    async fn insert_text(&self, session_id: &str, text: &str) -> Result<(), CdpError> {
        self.send(
            "Input.insertText",
            json!({ "text": text }),
            Some(session_id),
            Duration::from_secs(5),
        )
        .await?;
        Ok(())
    }
}

// ============================================================================
// 2. 本机真实 Chrome 发现、纳管启动与 DevToolsActivePort 发现
// ============================================================================

fn find_chrome_executable() -> Result<PathBuf, String> {
    if let Ok(explicit) = std::env::var("GPT_ACCOUNT_TEST_CHROME") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
    }

    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        for key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(key) {
                candidates.push(PathBuf::from(base).join(r"Google\Chrome\Application\chrome.exe"));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        candidates.push(PathBuf::from("/usr/bin/google-chrome-stable"));
        candidates.push(PathBuf::from("/usr/bin/google-chrome"));
    }

    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| "CHROME_NOT_FOUND: 未找到本机 Google Chrome".to_string())
}

struct ManagedChrome {
    user_data_dir: PathBuf,
    #[cfg(windows)]
    handle: Option<keeper_app_lib::agent::job_windows::JobLaunch>,
    #[cfg(not(windows))]
    child: Option<std::process::Child>,
}

impl ManagedChrome {
    async fn launch(chrome_path: &Path, extra_args: &[String]) -> Result<(Self, String), String> {
        let user_data_dir = std::env::temp_dir().join(format!("keeper-p0-cdp-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&user_data_dir)
            .map_err(|e| format!("创建临时 Profile 目录失败: {e}"))?;

        let not_before = SystemTime::now();
        let mut args = vec![
            "--headless=new".to_string(),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-blink-features=AutomationControlled".to_string(),
            "--no-proxy-server".to_string(),
            "--remote-debugging-address=127.0.0.1".to_string(),
            "--remote-debugging-port=0".to_string(),
            "--window-size=1280,900".to_string(),
            format!("--user-data-dir={}", user_data_dir.display()),
        ];
        args.extend(extra_args.iter().cloned());
        args.push("about:blank".to_string());

        #[cfg(windows)]
        let instance = {
            let handle = keeper_app_lib::agent::job_windows::launch(
                keeper_app_lib::agent::job_windows::LaunchRequest {
                    program: chrome_path,
                    arguments: args.into_iter().map(std::ffi::OsString::from).collect(),
                    working_directory: None,
                    environment: vec![],
                },
            )
            .map_err(|e| format!("Job 纳管启动 Chrome 失败: {e}"))?;
            Self {
                user_data_dir: user_data_dir.clone(),
                handle: Some(handle),
            }
        };

        #[cfg(not(windows))]
        let instance = {
            let child = std::process::Command::new(chrome_path)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("启动 Chrome 失败: {e}"))?;
            Self {
                user_data_dir: user_data_dir.clone(),
                child: Some(child),
            }
        };

        let ws_url = wait_for_devtools_endpoint(&user_data_dir, not_before).await?;
        Ok((instance, ws_url))
    }

    async fn close(mut self, client: &CdpClient) {
        let _ = client
            .send("Browser.close", json!({}), None, Duration::from_secs(3))
            .await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.reclaim();
    }

    fn reclaim(&mut self) {
        #[cfg(windows)]
        if let Some(handle) = self.handle.take() {
            handle.reclaim();
        }
        #[cfg(not(windows))]
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for _ in 0..10 {
            if !self.user_data_dir.exists() || std::fs::remove_dir_all(&self.user_data_dir).is_ok()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for ManagedChrome {
    fn drop(&mut self) {
        self.reclaim();
    }
}

async fn wait_for_devtools_endpoint(
    user_data_dir: &Path,
    not_before: SystemTime,
) -> Result<String, String> {
    let port_file = user_data_dir.join("DevToolsActivePort");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(meta) = tokio::fs::metadata(&port_file).await {
            let fresh = meta
                .modified()
                .map(|m| m + Duration::from_secs(2) >= not_before)
                .unwrap_or(true);
            if fresh {
                if let Ok(content) = tokio::fs::read_to_string(&port_file).await {
                    let mut lines = content.trim().lines();
                    if let (Some(port_str), Some(path)) = (lines.next(), lines.next()) {
                        if let Ok(port) = port_str.trim().parse::<u16>() {
                            if port > 0 && path.starts_with("/devtools/browser/") {
                                return Ok(format!("ws://127.0.0.1:{port}{}", path.trim()));
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("等待 Headless Chrome DevToolsActivePort 超时".to_string())
}

// ============================================================================
// 3. UA-CH 身份探测与浏览器级屏障（对齐 src/browser.js:138-289, 648-747）
// ============================================================================

#[derive(Debug, Clone)]
struct BrowserIdentity {
    user_agent: String,
    platform: String,
    metadata: Value,
}

fn normalize_brand_list(value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return value.clone();
    };
    let has_chromium = items
        .iter()
        .any(|item| item.get("brand").and_then(Value::as_str) == Some("Chromium"));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let brand = obj.get("brand").and_then(Value::as_str).unwrap_or("");
        if brand == "HeadlessChrome" && has_chromium {
            continue;
        }
        let normalized_brand = if brand == "HeadlessChrome" {
            "Chromium"
        } else {
            brand
        };
        let version = obj.get("version").and_then(Value::as_str).unwrap_or("");
        let key = format!("{normalized_brand}\0{version}");
        if seen.insert(key) {
            out.push(json!({ "brand": normalized_brand, "version": version }));
        }
    }
    Value::Array(out)
}

fn normalize_identity(raw: &Value) -> Result<BrowserIdentity, String> {
    let ua = raw
        .get("userAgent")
        .and_then(Value::as_str)
        .ok_or_else(|| "probe 未返回 userAgent".to_string())?
        .replace("HeadlessChrome/", "Chrome/");
    let platform = raw
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("Win32")
        .to_string();
    let mut metadata = raw
        .get("metadata")
        .cloned()
        .ok_or_else(|| "probe 未返回 userAgentData metadata".to_string())?;
    if let Some(obj) = metadata.as_object_mut() {
        if let Some(brands) = obj.get("brands").cloned() {
            obj.insert("brands".to_string(), normalize_brand_list(&brands));
        }
        if let Some(fvl) = obj.get("fullVersionList").cloned() {
            obj.insert("fullVersionList".to_string(), normalize_brand_list(&fvl));
        }
    }
    Ok(BrowserIdentity {
        user_agent: ua,
        platform,
        metadata,
    })
}

async fn probe_headless_identity(
    chrome_path: &Path,
    probe_url: &str,
) -> Result<BrowserIdentity, String> {
    let (chrome, ws_url) = ManagedChrome::launch(chrome_path, &[]).await?;
    let client = CdpClient::connect(&ws_url).await?;
    let cancel = CancellationToken::new();

    let targets = client
        .send("Target.getTargets", json!({}), None, Duration::from_secs(5))
        .await
        .map_err(|e| e.to_string())?;
    let page_target_id = targets["targetInfos"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|t| t["type"] == "page")
                .and_then(|t| t["targetId"].as_str())
        })
        .ok_or_else(|| "probe 未找到初始 page target".to_string())?
        .to_string();

    let attached = client
        .send(
            "Target.attachToTarget",
            json!({ "targetId": page_target_id, "flatten": true }),
            None,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    let session_id = attached["sessionId"]
        .as_str()
        .ok_or_else(|| "probe 缺少 sessionId".to_string())?
        .to_string();

    navigate_and_wait(&client, &session_id, probe_url, Duration::from_secs(10)).await?;

    let raw = client
        .evaluate(
            &session_id,
            r#"(async () => {
                const hints = ["architecture", "bitness", "model", "platformVersion", "fullVersionList", "wow64", "formFactors"];
                const uaData = navigator.userAgentData;
                const rawMeta = uaData ? await uaData.getHighEntropyValues(hints) : null;
                return {
                    userAgent: navigator.userAgent,
                    platform: navigator.platform,
                    metadata: rawMeta ? {
                        brands: rawMeta.brands,
                        fullVersionList: rawMeta.fullVersionList,
                        platform: rawMeta.platform,
                        platformVersion: rawMeta.platformVersion,
                        architecture: rawMeta.architecture,
                        model: rawMeta.model,
                        mobile: rawMeta.mobile,
                        bitness: rawMeta.bitness,
                        wow64: rawMeta.wow64,
                        formFactors: rawMeta.formFactors,
                    } : null
                };
            })()"#,
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| format!("probe evaluate 失败: {e}"))?;

    chrome.close(&client).await;
    normalize_identity(&raw)
}

#[derive(Debug, Clone)]
struct AttachedTarget {
    target_id: String,
    session_id: String,
    target_type: String,
    url: String,
    ready: bool,
}

#[derive(Clone)]
struct TargetRegistry {
    targets: Arc<Mutex<HashMap<String, AttachedTarget>>>,
    notify: Arc<Notify>,
}

impl TargetRegistry {
    fn new() -> Self {
        Self {
            targets: Arc::new(Mutex::new(HashMap::new())),
            notify: Arc::new(Notify::new()),
        }
    }

    fn insert_pending(&self, target: AttachedTarget) {
        self.targets
            .lock()
            .unwrap()
            .insert(target.session_id.clone(), target);
        self.notify.notify_waiters();
    }

    fn mark_ready(&self, session_id: &str) {
        if let Some(entry) = self.targets.lock().unwrap().get_mut(session_id) {
            entry.ready = true;
            self.notify.notify_waiters();
        }
    }

    fn update_url_by_target_id(&self, target_id: &str, url: &str) {
        let mut guard = self.targets.lock().unwrap();
        let mut updated = false;
        for entry in guard.values_mut() {
            if entry.target_id == target_id {
                entry.url = url.to_string();
                updated = true;
            }
        }
        if updated {
            self.notify.notify_waiters();
        }
    }

    fn remove(&self, session_id: &str) {
        self.targets.lock().unwrap().remove(session_id);
        self.notify.notify_waiters();
    }

    async fn wait_for_target(
        &self,
        target_type: &str,
        url_contains: &str,
        timeout: Duration,
    ) -> Result<AttachedTarget, String> {
        self.wait_for_target_excluding(target_type, url_contains, None, timeout)
            .await
    }

    async fn wait_for_target_excluding(
        &self,
        target_type: &str,
        url_contains: &str,
        exclude_session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<AttachedTarget, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(found) = self.targets.lock().unwrap().values().find(|t| {
                t.ready
                    && t.target_type == target_type
                    && t.url.contains(url_contains)
                    && exclude_session_id != Some(t.session_id.as_str())
            }) {
                return Ok(found.clone());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let snapshot: Vec<AttachedTarget> =
                    self.targets.lock().unwrap().values().cloned().collect();
                return Err(format!(
                    "等待 target(type={target_type}, url~={url_contains}) 超时；当前已附加: {snapshot:?}"
                ));
            }
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(100)),
                self.notify.notified(),
            )
            .await;
        }
    }
}

async fn install_identity_barrier(
    client: &CdpClient,
    identity: &BrowserIdentity,
    timezone_id: &str,
    locale: &str,
) -> Result<TargetRegistry, String> {
    let registry = TargetRegistry::new();
    let mut rx = client.subscribe();
    let auto_attach_params = json!({
        "autoAttach": true,
        "waitForDebuggerOnStart": true,
        "flatten": true,
        "filter": [
            { "type": "page" },
            { "type": "iframe" },
            { "type": "worker" },
            { "type": "shared_worker" },
            { "type": "service_worker" },
            { "exclude": true }
        ]
    });

    let override_params = json!({
        "userAgent": identity.user_agent,
        "platform": identity.platform,
        "userAgentMetadata": identity.metadata,
    });

    let bg_client = client.clone();
    let bg_registry = registry.clone();
    let bg_auto_attach = auto_attach_params.clone();
    let bg_tz = timezone_id.to_string();
    let bg_locale = locale.to_string();
    let barrier_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let bg_error = barrier_error.clone();
    let in_flight = Arc::new(AtomicU64::new(0));
    let bg_in_flight = in_flight.clone();
    let drained_notify = Arc::new(Notify::new());
    let bg_drained = drained_notify.clone();

    tokio::spawn(async move {
        loop {
            let evt = match rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            match evt.method.as_str() {
                "Target.attachedToTarget" => {
                    let Some(sid) = evt.params.get("sessionId").and_then(Value::as_str) else {
                        continue;
                    };
                    let target_id = evt
                        .params
                        .pointer("/targetInfo/targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let target_type = evt
                        .params
                        .pointer("/targetInfo/type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let url = evt
                        .params
                        .pointer("/targetInfo/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let waiting = evt
                        .params
                        .get("waitingForDebugger")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let sid = sid.to_string();
                    bg_registry.insert_pending(AttachedTarget {
                        target_id,
                        session_id: sid.clone(),
                        target_type: target_type.clone(),
                        url,
                        ready: false,
                    });
                    let c = bg_client.clone();
                    let reg = bg_registry.clone();
                    let aa = bg_auto_attach.clone();
                    let ov = override_params.clone();
                    let tz = bg_tz.clone();
                    let loc = bg_locale.clone();
                    let err_slot = bg_error.clone();
                    let counter = bg_in_flight.clone();
                    let done_notify = bg_drained.clone();
                    counter.fetch_add(1, Ordering::SeqCst);

                    tokio::spawn(async move {
                        let is_frame = target_type == "page" || target_type == "iframe";
                        let timeout = Duration::from_secs(10);

                        // 对齐 src/browser.js:660-688：按顺序发出初始化命令并一起等待应答，
                        // 避免个别 renderer 仅在恢复后才应答前面命令。
                        let f_nested = async {
                            if is_frame {
                                c.send("Target.setAutoAttach", aa, Some(&sid), timeout)
                                    .await
                            } else {
                                Ok(Value::Null)
                            }
                        };
                        let f_ua =
                            c.send("Emulation.setUserAgentOverride", ov, Some(&sid), timeout);
                        let f_tz = async {
                            if is_frame && !tz.is_empty() {
                                c.send(
                                    "Emulation.setTimezoneOverride",
                                    json!({ "timezoneId": tz }),
                                    Some(&sid),
                                    timeout,
                                )
                                .await
                            } else {
                                Ok(Value::Null)
                            }
                        };
                        let f_loc = async {
                            if is_frame && !loc.is_empty() {
                                match c
                                    .send(
                                        "Emulation.setLocaleOverride",
                                        json!({ "locale": loc }),
                                        Some(&sid),
                                        timeout,
                                    )
                                    .await
                                {
                                    Ok(v) => Ok(v),
                                    Err(e) if e.is_duplicate_locale() => Ok(Value::Null),
                                    Err(e) => Err(e),
                                }
                            } else {
                                Ok(Value::Null)
                            }
                        };
                        let f_resume = async {
                            if waiting {
                                c.send(
                                    "Runtime.runIfWaitingForDebugger",
                                    json!({}),
                                    Some(&sid),
                                    timeout,
                                )
                                .await
                            } else {
                                Ok(Value::Null)
                            }
                        };

                        let (r1, r2, r3, r4, r5) =
                            tokio::join!(f_nested, f_ua, f_tz, f_loc, f_resume);
                        for (label, res) in [
                            ("nested autoAttach", r1),
                            ("UA-CH override", r2),
                            ("timezone override", r3),
                            ("locale override", r4),
                            ("runIfWaitingForDebugger", r5),
                        ] {
                            if let Err(e) = res {
                                if !e.is_missing_session() {
                                    let mut guard = err_slot.lock().unwrap();
                                    if guard.is_none() {
                                        *guard =
                                            Some(format!("Target {target_type} {label} 失败: {e}"));
                                    }
                                }
                            }
                        }

                        reg.mark_ready(&sid);
                        if counter.fetch_sub(1, Ordering::SeqCst) == 1 {
                            done_notify.notify_waiters();
                        }
                    });
                }
                "Target.detachedFromTarget" => {
                    if let Some(sid) = evt.params.get("sessionId").and_then(Value::as_str) {
                        bg_registry.remove(sid);
                    }
                }
                "Target.targetInfoChanged" => {
                    // 注意：Target.targetInfoChanged 的外层 sessionId 是父会话，必须按 targetInfo.targetId 匹配子帧
                    if let (Some(tid), Some(url)) = (
                        evt.params
                            .pointer("/targetInfo/targetId")
                            .and_then(Value::as_str),
                        evt.params
                            .pointer("/targetInfo/url")
                            .and_then(Value::as_str),
                    ) {
                        bg_registry.update_url_by_target_id(tid, url);
                    }
                }
                _ => {}
            }
        }
    });

    client
        .send(
            "Target.setAutoAttach",
            auto_attach_params,
            None,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| format!("浏览器级 Target.setAutoAttach 失败: {e}"))?;
    // getTargets 屏障确保已有 Target 的 attachedToTarget 事件已入队
    client
        .send(
            "Target.getTargets",
            json!({}),
            None,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| format!("Target.getTargets 失败: {e}"))?;

    tokio::time::sleep(Duration::from_millis(50)).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        let _ = tokio::time::timeout(Duration::from_millis(100), drained_notify.notified()).await;
    }

    if let Some(err) = barrier_error.lock().unwrap().clone() {
        return Err(err);
    }
    Ok(registry)
}

async fn navigate_and_wait(
    client: &CdpClient,
    session_id: &str,
    url: &str,
    timeout: Duration,
) -> Result<(), String> {
    let mut rx = client.subscribe();
    client
        .send(
            "Page.enable",
            json!({}),
            Some(session_id),
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    client
        .send(
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
            Some(session_id),
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;

    let nav = client
        .send(
            "Page.navigate",
            json!({ "url": url }),
            Some(session_id),
            timeout,
        )
        .await
        .map_err(|e| format!("Page.navigate({url}) 失败: {e}"))?;
    if let Some(err_text) = nav.get("errorText").and_then(Value::as_str) {
        return Err(format!("Page.navigate({url}) 返回错误: {err_text}"));
    }
    let Some(loader_id) = nav.get("loaderId").and_then(Value::as_str) else {
        return Ok(());
    };
    let frame_id = nav.get("frameId").and_then(Value::as_str).unwrap_or("");

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(evt))
                if evt.session_id.as_deref() == Some(session_id)
                    && evt.method == "Page.lifecycleEvent"
                    && evt.params.get("loaderId").and_then(Value::as_str) == Some(loader_id)
                    && evt.params.get("frameId").and_then(Value::as_str) == Some(frame_id)
                    && evt.params.get("name").and_then(Value::as_str) == Some("load") =>
            {
                return Ok(());
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            _ => break,
        }
    }
    Err(format!("等待 {url} load 事件超时"))
}

// ============================================================================
// 4. 本地双源 HTTP 夹具服务器（127.0.0.1:<portA> + localhost:<portB>）
// ============================================================================

#[derive(Debug, Clone)]
struct RecordedRequest {
    origin_tag: String,
    path: String,
    headers: HashMap<String, String>,
}

#[derive(Default)]
struct FixtureState {
    requests: Vec<RecordedRequest>,
    hme_items: Vec<Value>,
    reserve_commits: HashMap<String, usize>,
    total_reserve_posts: usize,
    drop_next_reserve_response: bool,
    hide_candidate_in_next_list: Option<String>,
    chat_submissions: usize,
    relogin_step2_ready: Arc<Notify>,
    port_a: u16,
    port_b: u16,
}

async fn start_http_server(
    origin_tag: &'static str,
    state: Arc<Mutex<FixtureState>>,
) -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定本地测试端口失败: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let st = state.clone();
            tokio::spawn(async move {
                let _ = handle_http_connection(stream, origin_tag, st).await;
            });
        }
    });
    Ok(port)
}

async fn handle_http_connection(
    mut stream: TcpStream,
    origin_tag: &'static str,
    state: Arc<Mutex<FixtureState>>,
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).to_string();

    {
        let mut st = state.lock().unwrap();
        st.requests.push(RecordedRequest {
            origin_tag: origin_tag.to_string(),
            path: path.clone(),
            headers: headers.clone(),
        });
    }

    if method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes()).await;
        return Ok(());
    }

    let (port_a, port_b) = {
        let st = state.lock().unwrap();
        (st.port_a, st.port_b)
    };

    let (status, content_type, extra_headers, resp_body) = match (origin_tag, path.as_str()) {
        ("B", "/probe") => (
            "200 OK",
            "text/html; charset=utf-8",
            String::new(),
            "<!doctype html><title>identity probe</title>".to_string(),
        ),
        ("A", "/uach-main") => {
            let iframe_origin = format!("http://localhost:{port_b}");
            let extra = format!(
                "Accept-CH: Sec-CH-UA-Full-Version-List, Sec-CH-UA-Platform-Version, Sec-CH-UA-Arch, Sec-CH-UA-Bitness\r\n\
                 Permissions-Policy: ch-ua-full-version-list=(self \"{iframe_origin}\"), ch-ua-platform-version=(self \"{iframe_origin}\"), ch-ua-arch=(self \"{iframe_origin}\"), ch-ua-bitness=(self \"{iframe_origin}\")\r\n"
            );
            let html = format!(
                "<!doctype html><h1>uach-main</h1><iframe id=\"uach-frame\" src=\"{iframe_origin}/uach-iframe\"></iframe>"
            );
            ("200 OK", "text/html; charset=utf-8", extra, html)
        }
        ("B", "/uach-iframe") => (
            "200 OK",
            "text/html; charset=utf-8",
            "Accept-CH: Sec-CH-UA-Full-Version-List, Sec-CH-UA-Platform-Version, Sec-CH-UA-Arch, Sec-CH-UA-Bitness\r\n".to_string(),
            "<!doctype html><h2>uach-iframe</h2>".to_string(),
        ),
        ("B", "/uach-iframe-fetch") => (
            "200 OK",
            "application/json",
            "Access-Control-Allow-Origin: *\r\n".to_string(),
            r#"{"ok":true}"#.to_string(),
        ),
        ("A", "/icloud-parent") => {
            let html = format!(
                r#"<!doctype html><meta charset="utf-8"><h1>iCloud+ Parent (127.0.0.1)</h1>
                <iframe id="hme-frame" style="width:900px;height:640px;border:0"
                  src="http://localhost:{port_b}/applications/hidemyemail/index.html"></iframe>"#
            );
            ("200 OK", "text/html; charset=utf-8", String::new(), html)
        }
        ("B", "/applications/hidemyemail/index.html") => {
            let html = r#"<!doctype html><meta charset="utf-8"><main id="view"></main><script>
                let nextIndex = 1;
                async function loadList() {
                  const res = await fetch('/v2/hme/list?dsid=123');
                  return res.json();
                }
                function renderHome() {
                  view.innerHTML = '<h1>隐藏邮件地址</h1><button id="add" style="width:120px;height:36px">添加</button><button id="sync" style="width:120px;height:36px">同步</button>';
                  document.getElementById('add').onclick = () => renderCreate();
                  document.getElementById('sync').onclick = () => { void loadList(); };
                }
                function renderCreate() {
                  const candidate = `candidate-${nextIndex++}@example.com`;
                  view.innerHTML = `<div class="AddEmailPage">
                    <p class="GeneratedEmail-hme" id="generated">${candidate}</p>
                    <input id="label" placeholder="为电子邮件地址设置标签" style="display:block;width:280px;height:32px;margin:8px 0">
                    <textarea id="note" style="display:block;width:280px;height:60px;margin:8px 0"></textarea>
                    <button id="submit" disabled style="width:180px;height:36px">创建电子邮件地址</button>
                  </div>`;
                  const label = document.getElementById('label');
                  const note = document.getElementById('note');
                  const submit = document.getElementById('submit');
                  label.oninput = () => { submit.disabled = !label.value.trim(); };
                  submit.onclick = async () => {
                    submit.disabled = true;
                    try {
                      const res = await fetch('/v2/hme/reserve?dsid=123', {
                        method: 'POST',
                        headers: { 'content-type': 'application/json' },
                        body: JSON.stringify({ hme: candidate, label: label.value, note: note.value })
                      });
                      const json = await res.json();
                      view.dataset.lastResult = json.success ? 'ok' : 'fail';
                    } catch (e) {
                      view.dataset.lastResult = 'network-error';
                    }
                    renderHome();
                  };
                }
                window.__triggerListSync = loadList;
                loadList().then(() => renderHome());
            </script>"#
            .to_string();
            ("200 OK", "text/html; charset=utf-8", String::new(), html)
        }
        ("B", p) if p.starts_with("/v2/hme/list") => {
            let items = {
                let mut st = state.lock().unwrap();
                let hide = st.hide_candidate_in_next_list.take();
                st.hme_items
                    .iter()
                    .filter(|item| {
                        let email = item.get("hme").and_then(Value::as_str).unwrap_or("");
                        hide.as_deref() != Some(email)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let payload = json!({
                "success": true,
                "result": {
                    "forwardToEmails": ["owner@example.com"],
                    "hmeEmails": items,
                }
            });
            (
                "200 OK",
                "application/json",
                "Access-Control-Allow-Origin: *\r\n".to_string(),
                payload.to_string(),
            )
        }
        ("B", p) if p.starts_with("/v2/hme/reserve") => {
            let req_json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let hme = req_json["hme"].as_str().unwrap_or("").to_string();
            let label = req_json["label"].as_str().unwrap_or("").to_string();
            let note = req_json["note"].as_str().unwrap_or("").to_string();

            let drop_response = {
                let mut st = state.lock().unwrap();
                st.total_reserve_posts += 1;
                *st.reserve_commits.entry(hme.clone()).or_insert(0) += 1;
                let next_id = st.hme_items.len() + 1;
                st.hme_items.push(json!({
                    "anonymousId": format!("id-{next_id}"),
                    "hme": hme,
                    "label": label,
                    "note": note,
                    "isActive": true,
                }));
                let should_drop = st.drop_next_reserve_response;
                st.drop_next_reserve_response = false;
                should_drop
            };

            if drop_response {
                // 服务端已经落库提交成功，但直接中断连接模拟丢回包！
                let _ = stream.shutdown().await;
                return Ok(());
            }

            let payload = json!({ "success": true, "hme": hme });
            (
                "200 OK",
                "application/json",
                "Access-Control-Allow-Origin: *\r\n".to_string(),
                payload.to_string(),
            )
        }
        ("A", "/relogin-step1") => {
            let html = format!(
                r#"<!doctype html><meta charset="utf-8"><title>Step 1</title><h1>Step 1</h1>
                <script>setTimeout(() => {{ location.href = "http://localhost:{port_b}/relogin-step2"; }}, 50);</script>"#
            );
            ("200 OK", "text/html; charset=utf-8", String::new(), html)
        }
        ("B", "/relogin-step2") => {
            let html = r#"<!doctype html><meta charset="utf-8"><title>Step 2 Auth</title>
                <div id="otp-wait">Waiting for verification...</div>
                <script>
                  window.__step2Ready = true;
                  window.__hang = () => new Promise(() => {});
                  void fetch('/relogin-step2-ready');
                </script>"#
                .to_string();
            ("200 OK", "text/html; charset=utf-8", String::new(), html)
        }
        ("B", "/relogin-step2-ready") => {
            state.lock().unwrap().relogin_step2_ready.notify_one();
            (
                "200 OK",
                "application/json",
                String::new(),
                r#"{"ready":true}"#.to_string(),
            )
        }
        ("A", "/chat-fixture") => {
            let html = format!(
                r#"<!doctype html><meta charset="utf-8">
                <main id="turns">
                  <div data-message-author-role="assistant" data-message-id="old-1"><div class="markdown">Old answer</div></div>
                </main>
                <div id="prompt-textarea" contenteditable="true" style="width:400px;height:48px;border:1px solid #999"></div>
                <button data-testid="send-button" style="width:100px;height:36px">Send</button>
                <button data-testid="stop-button" style="display:none">Stop</button>
                <script>
                  window.submissions = [];
                  const input = document.getElementById('prompt-textarea');
                  const send = document.querySelector('[data-testid="send-button"]');
                  const stop = document.querySelector('[data-testid="stop-button"]');
                  const turns = document.getElementById('turns');
                  send.onclick = () => {{
                    const prompt = input.innerText.trim();
                    window.submissions.push(prompt);
                    input.innerText = '';
                    void fetch('http://127.0.0.1:{port_a}/chat-submit', {{
                      method: 'POST',
                      headers: {{ 'content-type': 'application/json' }},
                      body: JSON.stringify({{ prompt }})
                    }});
                    // 模拟提交后回复延迟回显（800ms 后才出现用户消息与流式回复，再过 400ms 完成）
                    setTimeout(() => {{
                      stop.style.display = '';
                      turns.insertAdjacentHTML('beforeend',
                        '<div data-message-author-role="user" data-message-id="u-new">' + prompt + '</div>' +
                        '<div data-message-author-role="assistant" data-message-id="a-new" data-is-streaming="true"><div class="markdown">Partial...</div></div>');
                    }}, 800);
                    setTimeout(() => {{
                      const reply = turns.querySelector('[data-message-id="a-new"]');
                      reply.setAttribute('data-is-streaming', 'false');
                      reply.querySelector('.markdown').innerText = 'Complete delayed reply';
                      stop.style.display = 'none';
                    }}, 1250);
                  }};
                </script>"#
            );
            ("200 OK", "text/html; charset=utf-8", String::new(), html)
        }
        ("A", "/chat-submit") => {
            state.lock().unwrap().chat_submissions += 1;
            (
                "200 OK",
                "application/json",
                String::new(),
                r#"{"accepted":true}"#.to_string(),
            )
        }
        _ => ("404 Not Found", "text/plain", String::new(), "not found".to_string()),
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    Ok(())
}

// ============================================================================
// 5. (sessionId, requestId) 响应追踪器（验证是否需要 Fetch.enable 逃生阀）
// ============================================================================

#[derive(Debug, Clone)]
struct CapturedExchange {
    session_id: String,
    request_id: String,
    url: String,
    method: String,
    post_data: Option<String>,
    status: Option<u16>,
    body: Option<String>,
    loading_failed: Option<String>,
}

struct PendingNetRequest {
    url: String,
    method: String,
    post_data: Option<String>,
    status: Option<u16>,
}

fn spawn_network_collector(
    client: CdpClient,
    exchanges: Arc<Mutex<Vec<CapturedExchange>>>,
    notify: Arc<Notify>,
) {
    let mut rx = client.subscribe();
    tokio::spawn(async move {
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
                    let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str) else {
                        continue;
                    };
                    let url = evt
                        .params
                        .pointer("/request/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !url.contains("/v2/hme/") {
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
                        },
                    );
                }
                "Network.responseReceived" => {
                    let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(entry) = inflight.get_mut(&(sid, req_id.to_string())) {
                        entry.status = evt
                            .params
                            .pointer("/response/status")
                            .and_then(Value::as_u64)
                            .map(|s| s as u16);
                    }
                }
                "Network.loadingFinished" => {
                    let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(entry) = inflight.remove(&(sid.clone(), req_id.to_string())) else {
                        continue;
                    };
                    let c = client.clone();
                    let out = exchanges.clone();
                    let n = notify.clone();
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
                            .and_then(|v| {
                                v.get("body").and_then(Value::as_str).map(ToOwned::to_owned)
                            });
                        out.lock().unwrap().push(CapturedExchange {
                            session_id: sid,
                            request_id: req_id_owned,
                            url: entry.url,
                            method: entry.method,
                            post_data: entry.post_data,
                            status: entry.status,
                            body,
                            loading_failed: None,
                        });
                        n.notify_waiters();
                    });
                }
                "Network.loadingFailed" => {
                    let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(entry) = inflight.remove(&(sid.clone(), req_id.to_string())) {
                        let err_text = evt
                            .params
                            .get("errorText")
                            .and_then(Value::as_str)
                            .unwrap_or("loadingFailed")
                            .to_string();
                        exchanges.lock().unwrap().push(CapturedExchange {
                            session_id: sid,
                            request_id: req_id.to_string(),
                            url: entry.url,
                            method: entry.method,
                            post_data: entry.post_data,
                            status: entry.status,
                            body: None,
                            loading_failed: Some(err_text),
                        });
                        notify.notify_waiters();
                    }
                }
                _ => {}
            }
        }
    });
}

async fn wait_for_exchange<F>(
    exchanges: &Arc<Mutex<Vec<CapturedExchange>>>,
    notify: &Arc<Notify>,
    start_index: usize,
    timeout: Duration,
    predicate: F,
) -> Result<CapturedExchange, String>
where
    F: Fn(&CapturedExchange) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(found) = exchanges
            .lock()
            .unwrap()
            .iter()
            .skip(start_index)
            .find(|e| predicate(e))
            .cloned()
        {
            return Ok(found);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("等待匹配的 (sessionId, requestId) 网络回包超时".to_string());
        }
        let _ = tokio::time::timeout(remaining.min(Duration::from_millis(100)), notify.notified())
            .await;
    }
}

async fn element_center(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Result<(f64, f64), String> {
    let cancel = CancellationToken::new();
    let expr = format!(
        r#"(() => {{
            const el = document.querySelector({sel});
            if (!el) return null;
            const r = el.getBoundingClientRect();
            return r.width > 0 && r.height > 0 ? {{ x: r.left + r.width / 2, y: r.top + r.height / 2 }} : null;
        }})()"#,
        sel = serde_json::to_string(selector).unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(val) = client
            .evaluate(session_id, &expr, false, Duration::from_secs(3), &cancel)
            .await
        {
            if let (Some(x), Some(y)) = (
                val.get("x").and_then(Value::as_f64),
                val.get("y").and_then(Value::as_f64),
            ) {
                return Ok((x, y));
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(format!("等待可见元素 {selector} 超时"))
}

// ============================================================================
// 6. 四大验证场景主流程
// ============================================================================

fn parse_quoted_str(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    while chars.peek().is_some_and(|c| c.is_whitespace()) {
        chars.next();
    }
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            '"' => return Some(out),
            _ => out.push(c),
        }
    }
    None
}

fn parse_brand_list_header(header: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = header.chars().peekable();
    while chars.peek().is_some() {
        let Some(brand) = parse_quoted_str(&mut chars) else {
            break;
        };
        while chars.peek().is_some_and(|&c| c != '=' && c != ',') {
            chars.next();
        }
        if chars.peek() == Some(&'=') {
            chars.next();
            if let Some(version) = parse_quoted_str(&mut chars) {
                out.push((brand, version));
            }
        }
        while chars.peek().is_some_and(|&c| c != ',') {
            chars.next();
        }
        if chars.peek() == Some(&',') {
            chars.next();
        }
    }
    out
}

fn js_brand_list(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let brand = item.get("brand").and_then(Value::as_str)?;
            let version = item.get("version").and_then(Value::as_str)?;
            Some((brand.to_string(), version.to_string()))
        })
        .collect()
}

fn parse_hme_list(exchange: &CapturedExchange, label: &str) -> Result<Vec<String>, String> {
    if exchange.status != Some(200) {
        return Err(format!(
            "{label} 列表响应状态非 200: status={:?}",
            exchange.status
        ));
    }
    let body = exchange
        .body
        .as_deref()
        .ok_or_else(|| format!("{label} 未读到列表响应体"))?;
    let json: Value =
        serde_json::from_str(body).map_err(|e| format!("{label} 列表 JSON 解析失败: {e}"))?;
    if json.get("success") != Some(&Value::Bool(true)) {
        return Err(format!("{label} 列表响应 success != true: {json}"));
    }
    let items = json
        .pointer("/result/hmeEmails")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} 列表响应缺少 result.hmeEmails 数组"))?;
    Ok(items
        .iter()
        .filter_map(|item| {
            item.get("hme")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect())
}

async fn verify_uach(
    client: &CdpClient,
    registry: &TargetRegistry,
    main_session: &str,
    state: &Arc<Mutex<FixtureState>>,
    port_a: u16,
    port_b: u16,
) -> Result<(), String> {
    let cancel = CancellationToken::new();
    let main_url = format!("http://127.0.0.1:{port_a}/uach-main");

    let read_js_identity = r#"(async () => {
        const hints = ["architecture", "bitness", "platformVersion", "fullVersionList"];
        const uaData = navigator.userAgentData;
        return {
            userAgent: navigator.userAgent,
            brands: uaData ? uaData.brands : null,
            mobile: uaData ? uaData.mobile : null,
            platform: uaData ? uaData.platform : null,
            metadata: uaData ? await uaData.getHighEntropyValues(hints) : null
        };
    })()"#;

    // 1. 首轮导航：分别读取主页面和 OOPIF 首轮 JS 身份，并与各自首包低熵 UA-CH 请求头逐项比对
    navigate_and_wait(client, main_session, &main_url, Duration::from_secs(15)).await?;
    let first_oopif = registry
        .wait_for_target("iframe", "/uach-iframe", Duration::from_secs(10))
        .await?;
    assert_ne!(
        first_oopif.session_id, main_session,
        "UA-CH 验证：首轮跨站子帧必须拥有独立 sessionId"
    );

    let first_main_id = client
        .evaluate(
            main_session,
            read_js_identity,
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| format!("读取首轮主页面 UA-CH 失败: {e}"))?;
    let first_oopif_id = client
        .evaluate(
            &first_oopif.session_id,
            read_js_identity,
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| format!("读取首轮 OOPIF UA-CH 失败: {e}"))?;

    let first_requests = state.lock().unwrap().requests.clone();
    for (origin, path, js_id) in [
        ("A", "/uach-main", &first_main_id),
        ("B", "/uach-iframe", &first_oopif_id),
    ] {
        let first = first_requests
            .iter()
            .find(|r| r.origin_tag == origin && r.path == path)
            .ok_or_else(|| format!("未记录到 {origin} {path} 首请求"))?;
        let ua = first
            .headers
            .get("user-agent")
            .map(String::as_str)
            .unwrap_or("");
        let expected_ua = js_id["userAgent"].as_str().unwrap_or("");
        assert!(!ua.is_empty(), "{path} 首请求缺少 User-Agent 头");
        assert_eq!(
            ua, expected_ua,
            "{path} 首请求 User-Agent 与页面 navigator.userAgent 不一致"
        );
        assert!(
            !ua.to_ascii_lowercase().contains("headlesschrome"),
            "{path} 首请求 User-Agent 含 HeadlessChrome: {ua}"
        );

        let brands_header = first
            .headers
            .get("sec-ch-ua")
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            !brands_header
                .to_ascii_lowercase()
                .contains("headlesschrome"),
            "{path} 首请求 Sec-CH-UA 含 HeadlessChrome: {brands_header}"
        );
        let parsed_brands = parse_brand_list_header(brands_header);
        let js_brands = js_brand_list(&js_id["brands"]);
        assert!(
            !parsed_brands.is_empty(),
            "{path} 首请求 Sec-CH-UA 解析为空"
        );
        assert_eq!(
            parsed_brands, js_brands,
            "{path} 首请求 Sec-CH-UA 品牌/版本与对应页面 navigator.userAgentData.brands 不一致"
        );

        let platform_header = first
            .headers
            .get("sec-ch-ua-platform")
            .map(String::as_str)
            .unwrap_or("")
            .trim_matches('"');
        let js_platform = js_id["platform"].as_str().unwrap_or("");
        assert!(
            !js_platform.is_empty() && platform_header == js_platform,
            "{path} 首请求 Sec-CH-UA-Platform={platform_header} 与页面 platform={js_platform} 不一致"
        );

        let mobile_header = first
            .headers
            .get("sec-ch-ua-mobile")
            .map(String::as_str)
            .unwrap_or("");
        let expected_mobile = if js_id["mobile"].as_bool() == Some(true) {
            "?1"
        } else {
            "?0"
        };
        assert_eq!(
            mobile_header, expected_mobile,
            "{path} 首请求 Sec-CH-UA-Mobile 与页面 mobile 不一致"
        );
    }

    // 2. 二次加载完成 Accept-CH 协商，验证协商后的高熵请求头与页面一致
    navigate_and_wait(client, main_session, &main_url, Duration::from_secs(15)).await?;
    let oopif = registry
        .wait_for_target_excluding(
            "iframe",
            "/uach-iframe",
            Some(&first_oopif.session_id),
            Duration::from_secs(10),
        )
        .await?;
    assert_ne!(
        oopif.session_id, main_session,
        "UA-CH 验证：跨站子帧必须拥有独立 sessionId"
    );

    let main_id = client
        .evaluate(
            main_session,
            read_js_identity,
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| format!("读取主页面 UA-CH 失败: {e}"))?;
    let oopif_id = client
        .evaluate(
            &oopif.session_id,
            read_js_identity,
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| format!("读取 OOPIF UA-CH 失败: {e}"))?;

    let _ = client
        .evaluate(
            &oopif.session_id,
            "fetch('/uach-iframe-fetch').then(r => r.json())",
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| format!("OOPIF fetch 失败: {e}"))?;

    for (name, id) in [
        ("first_main", &first_main_id),
        ("first_oopif", &first_oopif_id),
        ("main", &main_id),
        ("oopif", &oopif_id),
    ] {
        let ua = id["userAgent"].as_str().unwrap_or("");
        assert!(
            !ua.to_ascii_lowercase().contains("headlesschrome"),
            "{name} navigator.userAgent 含 HeadlessChrome: {ua}"
        );
        assert!(
            !id["metadata"].is_null(),
            "{name} navigator.userAgentData 为空"
        );
        let meta_str = id["metadata"].to_string();
        assert!(
            !meta_str.to_ascii_lowercase().contains("headlesschrome"),
            "{name} navigator.userAgentData 含 HeadlessChrome: {meta_str}"
        );
    }
    assert_eq!(
        main_id["metadata"], oopif_id["metadata"],
        "主页面与跨站 OOPIF 的 navigator.userAgentData 必须完全一致"
    );

    let requests = state.lock().unwrap().requests.clone();
    let iframe_fetch = requests
        .iter()
        .find(|r| r.origin_tag == "B" && r.path == "/uach-iframe-fetch")
        .ok_or_else(|| "未记录到 /uach-iframe-fetch 请求".to_string())?;

    let fvl_header = iframe_fetch
        .headers
        .get("sec-ch-ua-full-version-list")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        !fvl_header.to_ascii_lowercase().contains("headlesschrome"),
        "/uach-iframe-fetch 请求头 sec-ch-ua-full-version-list 含 HeadlessChrome: {fvl_header}"
    );
    let parsed_fvl = parse_brand_list_header(fvl_header);
    let js_fvl = js_brand_list(&oopif_id["metadata"]["fullVersionList"]);
    assert!(
        !parsed_fvl.is_empty(),
        "/uach-iframe-fetch sec-ch-ua-full-version-list 解析为空"
    );
    assert_eq!(
        parsed_fvl, js_fvl,
        "/uach-iframe-fetch sec-ch-ua-full-version-list 与 navigator.userAgentData.fullVersionList 不一致"
    );

    for (header, meta_key) in [
        ("sec-ch-ua-platform-version", "platformVersion"),
        ("sec-ch-ua-arch", "architecture"),
        ("sec-ch-ua-bitness", "bitness"),
    ] {
        let val = iframe_fetch
            .headers
            .get(header)
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            !val.is_empty(),
            "/uach-iframe-fetch 缺少高熵请求头 {header}"
        );
        assert!(
            !val.to_ascii_lowercase().contains("headlesschrome"),
            "/uach-iframe-fetch 请求头 {header} 含 HeadlessChrome: {val}"
        );
        let js_val = oopif_id["metadata"][meta_key].as_str().unwrap_or("");
        assert!(
            !js_val.is_empty() && val.trim_matches('"') == js_val,
            "请求头 {header}={val} 与 navigator.userAgentData.{meta_key}={js_val} 不一致"
        );
    }
    let _ = port_b;
    println!("[PASS] 验证 A-1：Headless 首请求头（含品牌/版本/平台/移动标志）与页面/OOPIF UA-CH 完全一致且不含 HeadlessChrome");
    Ok(())
}

async fn verify_oopif_icloud_and_zero_resubmit(
    client: &CdpClient,
    registry: &TargetRegistry,
    main_session: &str,
    exchanges: &Arc<Mutex<Vec<CapturedExchange>>>,
    exchanges_notify: &Arc<Notify>,
    state: &Arc<Mutex<FixtureState>>,
    port_a: u16,
) -> Result<bool, String> {
    let cancel = CancellationToken::new();
    let parent_url = format!("http://127.0.0.1:{port_a}/icloud-parent");
    navigate_and_wait(client, main_session, &parent_url, Duration::from_secs(15)).await?;

    let child = registry
        .wait_for_target(
            "iframe",
            "/applications/hidemyemail/",
            Duration::from_secs(10),
        )
        .await?;
    assert_eq!(child.target_type, "iframe");
    assert_ne!(
        child.session_id, main_session,
        "双源子帧（localhost 嵌于 127.0.0.1）必须拥有独立 CDP sessionId"
    );
    let child_sid = child.session_id.clone();

    client
        .send(
            "Network.enable",
            json!({}),
            Some(&child_sid),
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| format!("子帧 Network.enable 失败: {e}"))?;

    // --- 2a: 正常填写标签/备注并提交 POST，按 (sessionId, requestId) 读取响应体 ---
    let (add_x, add_y) = element_center(client, &child_sid, "#add").await?;
    client
        .click_at(&child_sid, add_x, add_y)
        .await
        .map_err(|e| format!("点击 Add 失败: {e}"))?;

    let candidate_1 = client
        .evaluate(
            &child_sid,
            "document.querySelector('#generated')?.innerText?.trim()",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(candidate_1, "candidate-1@example.com");

    let (lx, ly) = element_center(client, &child_sid, "#label").await?;
    client
        .click_at(&child_sid, lx, ly)
        .await
        .map_err(|e| e.to_string())?;
    client
        .insert_text(&child_sid, "固定标签")
        .await
        .map_err(|e| e.to_string())?;

    let (nx, ny) = element_center(client, &child_sid, "#note").await?;
    client
        .click_at(&child_sid, nx, ny)
        .await
        .map_err(|e| e.to_string())?;
    client
        .insert_text(&child_sid, "固定云端备注")
        .await
        .map_err(|e| e.to_string())?;

    let start_idx = exchanges.lock().unwrap().len();
    let (sx, sy) = element_center(client, &child_sid, "#submit").await?;
    client
        .click_at(&child_sid, sx, sy)
        .await
        .map_err(|e| e.to_string())?;

    let reserve_1 = wait_for_exchange(
        exchanges,
        exchanges_notify,
        start_idx,
        Duration::from_secs(10),
        |e| e.session_id == child_sid && e.method == "POST" && e.url.contains("/v2/hme/reserve"),
    )
    .await?;

    assert_eq!(reserve_1.session_id, child_sid);
    assert_eq!(reserve_1.status, Some(200));
    let posted_json: Value = serde_json::from_str(
        reserve_1
            .post_data
            .as_deref()
            .ok_or("reserve_1 缺少 requestWillBeSent.postData")?,
    )
    .map_err(|e| format!("解析 postData 失败: {e}"))?;
    assert_eq!(
        posted_json,
        json!({
            "hme": "candidate-1@example.com",
            "label": "固定标签",
            "note": "固定云端备注",
        })
    );
    let resp_body = reserve_1
        .body
        .as_deref()
        .ok_or("Network.getResponseBody 未读到 reserve_1 响应体")?;
    let resp_json: Value = serde_json::from_str(resp_body).map_err(|e| e.to_string())?;
    assert_eq!(resp_json["success"], true);
    assert_eq!(resp_json["hme"], "candidate-1@example.com");
    assert_eq!(
        state
            .lock()
            .unwrap()
            .reserve_commits
            .get("candidate-1@example.com")
            .copied(),
        Some(1)
    );
    println!(
        "[PASS] 验证 A-2a：双源 OOPIF 独立 sessionId={}；子帧内填写提交并按 (sessionId, requestId={}) 读回响应体",
        child_sid, reserve_1.request_id
    );

    // --- 2b: 硬验收线 — 提交成功但丢回包 -> 仅列表同步核对 -> 暂未查到保留 pending_verify -> 零重发 ---
    let reserve_total_before = {
        let mut st = state.lock().unwrap();
        st.drop_next_reserve_response = true;
        st.hide_candidate_in_next_list = Some("candidate-2@example.com".to_string());
        st.total_reserve_posts
    };

    let (add_x, add_y) = element_center(client, &child_sid, "#add").await?;
    client
        .click_at(&child_sid, add_x, add_y)
        .await
        .map_err(|e| e.to_string())?;

    let candidate_2 = client
        .evaluate(
            &child_sid,
            "document.querySelector('#generated')?.innerText?.trim()",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(candidate_2, "candidate-2@example.com");

    let (lx, ly) = element_center(client, &child_sid, "#label").await?;
    client
        .click_at(&child_sid, lx, ly)
        .await
        .map_err(|e| e.to_string())?;
    client
        .insert_text(&child_sid, "G")
        .await
        .map_err(|e| e.to_string())?;

    // 提交前落盘 durable intent
    let mut pending_verify: Option<String> = Some(candidate_2.clone());
    let start_idx = exchanges.lock().unwrap().len();
    let (sx, sy) = element_center(client, &child_sid, "#submit").await?;
    client
        .click_at(&child_sid, sx, sy)
        .await
        .map_err(|e| e.to_string())?;

    let dropped_reserve = wait_for_exchange(
        exchanges,
        exchanges_notify,
        start_idx,
        Duration::from_secs(10),
        |e| e.session_id == child_sid && e.method == "POST" && e.url.contains("/v2/hme/reserve"),
    )
    .await?;
    assert!(
        dropped_reserve.loading_failed.is_some() || dropped_reserve.body.is_none(),
        "应观测到 reserve 回包丢失/中断"
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.total_reserve_posts,
            reserve_total_before + 1,
            "丢包提交后服务端 reserve POST 总数应仅增加 1"
        );
        assert_eq!(
            st.reserve_commits.get("candidate-2@example.com").copied(),
            Some(1),
            "服务端应已提交 candidate-2 1 次"
        );
    }

    // 第一次列表核对：须读到 HTTP 200 且 success=true 的有效列表，其中暂缺 candidate-2 -> 保留 pending_verify，零重发
    let sync1_idx = exchanges.lock().unwrap().len();
    let _ = client
        .evaluate(
            &child_sid,
            "window.__triggerListSync()",
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
    let sync1 = wait_for_exchange(
        exchanges,
        exchanges_notify,
        sync1_idx,
        Duration::from_secs(10),
        |e| e.session_id == child_sid && e.url.contains("/v2/hme/list"),
    )
    .await?;
    let sync1_emails = parse_hme_list(&sync1, "sync1")?;
    assert!(
        !sync1_emails.contains(&candidate_2),
        "sync1 有效列表中应暂缺 candidate-2"
    );
    if sync1_emails.contains(&candidate_2) {
        pending_verify = None;
    }
    assert_eq!(
        pending_verify.as_deref(),
        Some("candidate-2@example.com"),
        "列表暂未查到时必须保留 pending_verify 状态"
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.total_reserve_posts,
            reserve_total_before + 1,
            "暂未查到时绝不允许对任何候选地址重发 reserve POST"
        );
        assert_eq!(
            st.reserve_commits.get("candidate-2@example.com").copied(),
            Some(1),
            "暂未查到时绝不允许重发 candidate-2 POST"
        );
    }

    // 第二次列表核对：须读到 HTTP 200 且 success=true 的有效列表，查到 candidate-2 -> 收敛并清除 pending_verify，仍零重发
    let sync2_idx = exchanges.lock().unwrap().len();
    let _ = client
        .evaluate(
            &child_sid,
            "window.__triggerListSync()",
            true,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
    let sync2 = wait_for_exchange(
        exchanges,
        exchanges_notify,
        sync2_idx,
        Duration::from_secs(10),
        |e| e.session_id == child_sid && e.url.contains("/v2/hme/list"),
    )
    .await?;
    let sync2_emails = parse_hme_list(&sync2, "sync2")?;
    assert!(
        sync2_emails.contains(&candidate_2),
        "sync2 有效列表中应包含 candidate-2"
    );
    if sync2_emails.contains(&candidate_2) {
        pending_verify = None;
    }
    assert_eq!(
        pending_verify, None,
        "列表核对查到后应收敛并清除 pending_verify"
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.total_reserve_posts,
            reserve_total_before + 1,
            "全程严格零重发（reserve POST 总数增量必须始终为 1）"
        );
        assert_eq!(
            st.reserve_commits.get("candidate-2@example.com").copied(),
            Some(1),
            "全程严格零重发（candidate-2 commit 计数必须始终为 1）"
        );
    }
    println!("[PASS] 验证 A-2b：丢回包仅列表核对、暂未查到保留 pending_verify、最终收敛且零重发");

    // 标准 Network.getResponseBody 全程可靠读回，无需触发 Fetch.enable 逃生阀
    Ok(false)
}

async fn verify_relogin_cross_page_cancel(
    client: &CdpClient,
    main_session: &str,
    state: &Arc<Mutex<FixtureState>>,
    port_a: u16,
) -> Result<(), String> {
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let step2_ready = state.lock().unwrap().relogin_step2_ready.clone();
    let step1_url = format!("http://127.0.0.1:{port_a}/relogin-step1");
    let (step2_waiting_tx, step2_waiting_rx) = oneshot::channel::<()>();
    let cancelled_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let bg_cancelled_at = cancelled_at.clone();
    let observed_step2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_observed_step2 = observed_step2.clone();

    let c = client.clone();
    let sid = main_session.to_string();

    tokio::spawn(async move {
        // 确定性等待：既确认第二页脚本已运行（/relogin-step2-ready），也确认重登循环已在第二页进入等待态，
        // 留出短暂窗口让 window.__hang() CDP 请求进入在途状态后再触发取消。
        let _ = tokio::time::timeout(Duration::from_secs(5), step2_ready.notified()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), step2_waiting_rx).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        *bg_cancelled_at.lock().unwrap() = Some(Instant::now());
        cancel_trigger.cancel();
    });

    let relogin_result: Result<(), CdpError> = async {
        c.send_cancellable(
            "Page.navigate",
            json!({ "url": step1_url }),
            Some(&sid),
            Duration::from_secs(10),
            &cancel,
        )
        .await?;

        // 轮询跨过 127.0.0.1 -> localhost 跨源导航，直至第二页文档提交并就绪
        let commit_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            if Instant::now() >= commit_deadline {
                return Err(CdpError::Timeout("等待跨源重登第二页提交超时".to_string()));
            }
            match c
                .evaluate(
                    &sid,
                    "({ href: location.href, title: document.title, ready: Boolean(window.__step2Ready) })",
                    false,
                    Duration::from_secs(2),
                    &cancel,
                )
                .await
            {
                Ok(snap) => {
                    let href = snap["href"].as_str().unwrap_or("");
                    let title = snap["title"].as_str().unwrap_or("");
                    let ready = snap["ready"].as_bool().unwrap_or(false);
                    if href.contains("/relogin-step2") && title == "Step 2 Auth" && ready {
                        task_observed_step2.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                Err(CdpError::Cancelled) => return Err(CdpError::Cancelled),
                Err(_) => {
                    // 跨页跳转瞬间 Execution context was destroyed 属于正常过渡
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(CdpError::Cancelled),
                _ = tokio::time::sleep(Duration::from_millis(40)) => {}
            }
        }

        // 已在跨源第二页文档上进入阻塞等待（如等待验证码/页面状态变化），此时验证取消可立即打断
        let _ = step2_waiting_tx.send(());
        let _ = c
            .evaluate(
                &sid,
                "window.__hang()",
                true,
                Duration::from_secs(15),
                &cancel,
            )
            .await?;
        Ok(())
    }
    .await;

    let cancel_latency = cancelled_at
        .lock()
        .unwrap()
        .ok_or("未记录到取消触发时间点")?
        .elapsed();
    let step2_script_ready = state
        .lock()
        .unwrap()
        .requests
        .iter()
        .any(|r| r.origin_tag == "B" && r.path == "/relogin-step2-ready");
    assert!(
        step2_script_ready,
        "应已确认跨源第二页脚本执行并上报 /relogin-step2-ready"
    );
    assert!(
        observed_step2.load(Ordering::SeqCst),
        "重登状态机应在跨页跳转后实际读到已提交的第二页文档再取消"
    );
    assert!(
        matches!(relogin_result, Err(CdpError::Cancelled)),
        "跨页跳转提交后取消应返回 Cancelled，实际: {relogin_result:?}"
    );
    assert!(
        cancel_latency < Duration::from_secs(1),
        "触发取消后响应过慢（应 <1s）：{cancel_latency:?}"
    );
    println!("[PASS] 验证 A-3：重登跨页跳转提交后可靠取消（取消响应耗时 {cancel_latency:?}）");
    Ok(())
}

async fn verify_chat_delayed_echo_single_submit(
    client: &CdpClient,
    main_session: &str,
    state: &Arc<Mutex<FixtureState>>,
    port_a: u16,
) -> Result<(), String> {
    let cancel = CancellationToken::new();
    let chat_url = format!("http://127.0.0.1:{port_a}/chat-fixture");
    navigate_and_wait(client, main_session, &chat_url, Duration::from_secs(15)).await?;

    let read_state_js = r#"(() => {
        const users = [...document.querySelectorAll('[data-message-author-role="user"]')].map(el => ({
            id: el.getAttribute('data-message-id'),
            text: (el.innerText || '').trim()
        }));
        const replies = [...document.querySelectorAll('[data-message-author-role="assistant"]')].map(el => ({
            id: el.getAttribute('data-message-id'),
            text: (el.querySelector('.markdown')?.innerText || '').trim(),
            streaming: el.getAttribute('data-is-streaming') === 'true'
        }));
        const stop = document.querySelector('[data-testid="stop-button"]');
        const stopVisible = !!stop && getComputedStyle(stop).display !== 'none';
        return {
            users,
            replies,
            generating: stopVisible || replies.some(r => r.streaming),
            windowSubmissions: window.submissions.length
        };
    })()"#;

    let before = client
        .evaluate(
            main_session,
            read_state_js,
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
    let old_reply_ids: HashSet<String> = before["replies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["id"].as_str().map(ToOwned::to_owned))
        .collect();

    let (cx, cy) = element_center(client, main_session, "#prompt-textarea").await?;
    client
        .click_at(main_session, cx, cy)
        .await
        .map_err(|e| e.to_string())?;
    client
        .insert_text(main_session, "delayed-echo-prompt")
        .await
        .map_err(|e| e.to_string())?;

    // 校验输入一致后仅提交一次
    let typed = client
        .evaluate(
            main_session,
            "document.querySelector('#prompt-textarea').innerText.trim()",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(typed.as_str(), Some("delayed-echo-prompt"));

    let (bx, by) = element_center(client, main_session, "[data-testid='send-button']").await?;
    client
        .click_at(main_session, bx, by)
        .await
        .map_err(|e| e.to_string())?;

    // 轮询等待延迟回显与回复稳定（期间绝不重复提交）
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_text = String::new();
    let mut idle_since: Option<Instant> = None;
    let mut saw_generating = false;
    let final_reply = loop {
        if Instant::now() >= deadline {
            return Err("等待 chat 延迟回显超时".to_string());
        }
        let snap = client
            .evaluate(
                main_session,
                read_state_js,
                false,
                Duration::from_secs(5),
                &cancel,
            )
            .await
            .map_err(|e| e.to_string())?;
        let generating = snap["generating"].as_bool().unwrap_or(false);
        saw_generating |= generating;
        let fresh = snap["replies"]
            .as_array()
            .and_then(|arr| arr.last())
            .filter(|r| {
                r["id"]
                    .as_str()
                    .map(|id| !old_reply_ids.contains(id))
                    .unwrap_or(false)
            });

        if let Some(reply) = fresh {
            let text = reply["text"].as_str().unwrap_or("").to_string();
            if !text.is_empty() && !generating {
                match idle_since {
                    Some(since) if text == last_text => {
                        if since.elapsed() >= Duration::from_millis(300) {
                            break text;
                        }
                    }
                    _ => {
                        last_text = text;
                        idle_since = Some(Instant::now());
                    }
                }
            } else {
                last_text = text;
                idle_since = None;
            }
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    };

    let after = client
        .evaluate(
            main_session,
            read_state_js,
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .map_err(|e| e.to_string())?;

    assert!(saw_generating, "应观测到延迟后的生成状态");
    assert_eq!(final_reply, "Complete delayed reply");
    assert_eq!(
        after["windowSubmissions"].as_u64(),
        Some(1),
        "页面提交次数必须严格为 1"
    );
    assert_eq!(
        state.lock().unwrap().chat_submissions,
        1,
        "服务端收到 chat POST 次数必须严格为 1"
    );
    println!("[PASS] 验证 A-4：chat 延迟回显后收敛完整回复且严格只提交 1 次");
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("[FAIL] P0 验证 A 失败: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let chrome_path = find_chrome_executable()?;
    println!("使用本机 Chrome: {}", chrome_path.display());

    let state = Arc::new(Mutex::new(FixtureState {
        hme_items: vec![json!({
            "anonymousId": "existing-id",
            "hme": "existing@example.com",
            "label": "G",
            "note": "",
            "isActive": true,
        })],
        ..Default::default()
    }));

    let port_a = start_http_server("A", state.clone()).await?;
    let port_b = start_http_server("B", state.clone()).await?;
    {
        let mut st = state.lock().unwrap();
        st.port_a = port_a;
        st.port_b = port_b;
    }
    println!(
        "双源夹具就绪: Origin A = http://127.0.0.1:{port_a}, Origin B = http://localhost:{port_b}"
    );

    // 1. 探测真实 Headless Chrome 原生身份并归一化
    let probe_url = format!("http://localhost:{port_b}/probe");
    let identity = probe_headless_identity(&chrome_path, &probe_url).await?;
    assert!(
        !identity
            .user_agent
            .to_ascii_lowercase()
            .contains("headlesschrome"),
        "归一化后 UA 不应含 HeadlessChrome"
    );
    println!("探测并归一化身份成功: UA={}", identity.user_agent);

    // 2. 携带归一化 --user-agent 启动主验证浏览器并安装浏览器级身份屏障
    let (chrome, ws_url) = ManagedChrome::launch(
        &chrome_path,
        &[format!("--user-agent={}", identity.user_agent)],
    )
    .await?;
    let client = CdpClient::connect(&ws_url).await?;
    let registry = install_identity_barrier(&client, &identity, "Asia/Shanghai", "zh-CN").await?;

    let main_target = registry
        .wait_for_target("page", "", Duration::from_secs(10))
        .await?;
    let main_session = main_target.session_id.clone();

    let exchanges = Arc::new(Mutex::new(Vec::new()));
    let exchanges_notify = Arc::new(Notify::new());
    spawn_network_collector(client.clone(), exchanges.clone(), exchanges_notify.clone());

    // 3. 依次跑通四项验证
    verify_uach(&client, &registry, &main_session, &state, port_a, port_b).await?;
    let fetch_escape_triggered = verify_oopif_icloud_and_zero_resubmit(
        &client,
        &registry,
        &main_session,
        &exchanges,
        &exchanges_notify,
        &state,
        port_a,
    )
    .await?;
    verify_relogin_cross_page_cancel(&client, &main_session, &state, port_a).await?;
    verify_chat_delayed_echo_single_submit(&client, &main_session, &state, port_a).await?;

    chrome.close(&client).await;

    println!("\n=== P0 验证 A 汇总 ===");
    println!("全部断言通过 ✓");
    println!("Fetch.enable 逃生阀触发: {fetch_escape_triggered}");
    Ok(())
}
