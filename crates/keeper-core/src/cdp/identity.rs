//! Headless UA-CH 身份探测（含 5 分钟单飞缓存）与浏览器级 Target 自动附加屏障。
//!
//! 严格对齐 `docs/SINGLE_PROCESS_ARCHITECTURE.md` §4.1 与 `src/browser.js:138-289, 648-747`：
//! - 仅使用本机真实 Google Chrome 在本地回环探测原生 UA 与高熵 UA-CH（零外网流量）；
//! - 只移除 `HeadlessChrome` 产品名与重复品牌项，保持版本与平台一致；
//! - 浏览器级 `Target.setAutoAttach(flatten: true, waitForDebuggerOnStart: true)` 在首包与脚本执行前
//!   为 `page / iframe / worker / shared_worker / service_worker` 注入归一化 UA-CH，并仅对 `page / iframe`
//!   应用时区与语言覆盖（接受 `-32000 "Another locale override is already in effect"`）。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Mutex as AsyncMutex, Notify};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cdp::client::{
    CdpClient, WaitUntil, DEFAULT_CDP_COMMAND_TIMEOUT, DEFAULT_CDP_CONNECT_TIMEOUT,
};
use crate::cdp::endpoint::{wait_for_headless_devtools_endpoint, DEVTOOLS_ENDPOINT_TIMEOUT};
use crate::cdp::target::{AttachedTarget, TargetRegistry};
use crate::error::CoreError;
use crate::process::{launch as launch_process, LaunchRequest, StdioMode};

pub const HEADLESS_IDENTITY_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq)]
pub struct BrowserIdentity {
    pub user_agent: String,
    pub platform: String,
    pub metadata: Option<Value>,
}

pub fn normalize_headless_user_agent(user_agent: &str) -> String {
    user_agent.replace("HeadlessChrome/", "Chrome/")
}

pub fn normalize_headless_brand_list(value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return value.clone();
    };
    let has_chromium = items
        .iter()
        .any(|item| item.get("brand").and_then(Value::as_str) == Some("Chromium"));
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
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

pub fn normalize_headless_identity(raw: &Value) -> Result<BrowserIdentity, CoreError> {
    let raw_ua = raw
        .get("userAgent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CoreError::internal("无法读取浏览器 User-Agent"))?;
    let user_agent = normalize_headless_user_agent(raw_ua);
    let platform = raw
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("Win32")
        .to_string();
    let metadata = match raw.get("metadata") {
        Some(Value::Object(map)) => {
            let mut cloned = map.clone();
            if let Some(brands) = cloned.get("brands").cloned() {
                cloned.insert("brands".into(), normalize_headless_brand_list(&brands));
            }
            if let Some(fvl) = cloned.get("fullVersionList").cloned() {
                cloned.insert(
                    "fullVersionList".into(),
                    normalize_headless_brand_list(&fvl),
                );
            }
            Some(Value::Object(cloned))
        }
        _ => None,
    };
    Ok(BrowserIdentity {
        user_agent,
        platform,
        metadata,
    })
}

#[derive(Clone)]
struct CachedIdentity {
    identity: BrowserIdentity,
    expires_at: Instant,
}

/// 5 分钟 TTL 的 Headless 浏览器身份缓存（按可执行文件路径单飞探测）。
pub struct HeadlessIdentityCache {
    ttl: Duration,
    entries: Mutex<HashMap<PathBuf, CachedIdentity>>,
    probe_lock: AsyncMutex<()>,
    shutting_down: AtomicBool,
    shutdown_cancel: CancellationToken,
}

impl Default for HeadlessIdentityCache {
    fn default() -> Self {
        Self::new(HEADLESS_IDENTITY_CACHE_TTL)
    }
}

impl HeadlessIdentityCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
            probe_lock: AsyncMutex::new(()),
            shutting_down: AtomicBool::new(false),
            shutdown_cancel: CancellationToken::new(),
        }
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.shutdown_cancel.cancel();
    }

    /// 停机时拒绝新探测并等待在途单飞探测释放锁（确保探测 Chrome 退出且临时目录清理完毕）。
    pub async fn drain(&self) {
        self.begin_shutdown();
        let _guard = self.probe_lock.lock().await;
    }

    pub fn get_cached(&self, chrome_path: &Path) -> Option<BrowserIdentity> {
        let now = Instant::now();
        let guard = self.entries.lock().ok()?;
        guard
            .get(chrome_path)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| entry.identity.clone())
    }

    pub async fn get_or_probe(
        &self,
        chrome_path: &Path,
        cancel: &CancellationToken,
    ) -> Result<BrowserIdentity, CoreError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                crate::error::codes::AGENT_DRAINING,
                "应用正在退出，已取消浏览器身份探测",
                false,
            ));
        }
        if let Some(hit) = self.get_cached(chrome_path) {
            return Ok(hit);
        }
        let _guard = self.probe_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                crate::error::codes::AGENT_DRAINING,
                "应用正在退出，已取消浏览器身份探测",
                false,
            ));
        }
        if let Some(hit) = self.get_cached(chrome_path) {
            return Ok(hit);
        }
        let probe_cancel = self.shutdown_cancel.child_token();
        let caller_cancel = cancel.clone();
        let forward_cancel = probe_cancel.clone();
        let linker = tokio::spawn(async move {
            caller_cancel.cancelled().await;
            forward_cancel.cancel();
        });
        let probed = probe_headless_identity(chrome_path, &probe_cancel).await;
        linker.abort();
        let probed = probed?;
        if let Ok(mut map) = self.entries.lock() {
            map.insert(
                chrome_path.to_path_buf(),
                CachedIdentity {
                    identity: probed.clone(),
                    expires_at: Instant::now() + self.ttl,
                },
            );
        }
        Ok(probed)
    }

    pub fn clear(&self) {
        if let Ok(mut map) = self.entries.lock() {
            map.clear();
        }
    }
}

/// 用本机真实 Chrome 启动一次性无外网回环探测页，读取原生 UA 与高熵 UA-CH。
pub async fn probe_headless_identity(
    chrome_path: &Path,
    cancel: &CancellationToken,
) -> Result<BrowserIdentity, CoreError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| CoreError::internal(format!("启动本地身份探测端口失败：{e}")))?;
    let probe_port = listener
        .local_addr()
        .map_err(|e| CoreError::internal(format!("获取本地身份探测端口失败：{e}")))?
        .port();

    let server_task = tokio::spawn(async move {
        let html = "<!doctype html><title>identity probe</title>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let resp = response.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let user_data_dir =
        std::env::temp_dir().join(format!("keeper-identity-probe-{}", Uuid::new_v4()));

    struct ProbeCleanup {
        server: AbortHandle,
        dir: Option<std::path::PathBuf>,
    }
    impl Drop for ProbeCleanup {
        fn drop(&mut self) {
            self.server.abort();
            if let Some(dir) = self.dir.take() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    let mut cleanup = ProbeCleanup {
        server: server_task.abort_handle(),
        dir: Some(user_data_dir.clone()),
    };

    std::fs::create_dir_all(&user_data_dir)
        .map_err(|e| CoreError::internal(format!("创建身份探测临时目录失败：{e}")))?;

    let not_before = SystemTime::now();
    let args = vec![
        "--headless=new".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--no-proxy-server".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        format!("--user-data-dir={}", user_data_dir.display()),
        "about:blank".to_string(),
    ];

    let mut req = LaunchRequest::new(chrome_path);
    req.arguments = args.into_iter().map(OsString::from).collect();
    req.hide_window = true;
    req.stdio = StdioMode::Null;

    let mut proc = launch_process(req)?;
    let probe_result = async {
        let ws_url = wait_for_headless_devtools_endpoint(
            &user_data_dir,
            not_before,
            None,
            Some(&proc),
            DEVTOOLS_ENDPOINT_TIMEOUT,
            cancel,
        )
        .await?;
        let client = CdpClient::connect(&ws_url, DEFAULT_CDP_CONNECT_TIMEOUT).await?;

        let targets = client
            .send_cancellable(
                "Target.getTargets",
                json!({}),
                None,
                DEFAULT_CDP_COMMAND_TIMEOUT,
                cancel,
            )
            .await?;
        let page_target_id = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                    .and_then(|t| t.get("targetId").and_then(Value::as_str))
            })
            .ok_or_else(|| CoreError::internal("身份探测未找到初始页面 Target"))?
            .to_string();

        let attached = client
            .send_cancellable(
                "Target.attachToTarget",
                json!({ "targetId": page_target_id, "flatten": true }),
                None,
                DEFAULT_CDP_COMMAND_TIMEOUT,
                cancel,
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| CoreError::internal("身份探测缺少 sessionId"))?
            .to_string();

        let probe_url = format!("http://127.0.0.1:{probe_port}/probe");
        client
            .navigate_and_wait(
                &session_id,
                &probe_url,
                WaitUntil::DomContentLoaded,
                Duration::from_secs(10),
                cancel,
            )
            .await?;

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
                cancel,
            )
            .await?;

        let _ = client.browser_close(Duration::from_secs(3)).await;
        normalize_headless_identity(&raw)
    }
    .await;

    server_task.abort();
    // 移交临时目录给带重试的清理任务，确保进程彻底退出后再删除，同时避免 Drop 重复删除。
    let dir_to_clean = cleanup.dir.take().unwrap_or(user_data_dir);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = proc.terminate_and_wait(Duration::from_secs(3));
        for _ in 0..10 {
            if !dir_to_clean.exists() || std::fs::remove_dir_all(&dir_to_clean).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    })
    .await;

    probe_result
}

#[derive(Debug, Clone, Default)]
pub struct IdentityBarrierConfig {
    pub identity: Option<BrowserIdentity>,
    pub timezone_id: Option<String>,
    pub locale: Option<String>,
    pub strip_webdriver: bool,
    pub enable_network: bool,
}

/// 浏览器级身份与环境屏障句柄；Drop 时自动停止事件监听任务。
pub struct IdentityBarrier {
    registry: TargetRegistry,
    fetch_response_pattern: Arc<Mutex<Option<String>>>,
    abort: AbortHandle,
}

impl IdentityBarrier {
    pub fn registry(&self) -> &TargetRegistry {
        &self.registry
    }

    /// 按需为后续新附着的 page/iframe 在放行执行（`Runtime.runIfWaitingForDebugger`）前启用限定 URL 的响应级 `Fetch.enable`。
    pub fn arm_fetch_response_pattern(&self, pattern: Option<String>) {
        if let Ok(mut guard) = self.fetch_response_pattern.lock() {
            *guard = pattern;
        }
    }

    pub async fn install(
        client: &CdpClient,
        config: IdentityBarrierConfig,
        cancel: &CancellationToken,
    ) -> Result<Self, CoreError> {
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

        let override_params = config.identity.as_ref().map(|identity| {
            let mut obj = json!({
                "userAgent": identity.user_agent,
                "platform": identity.platform,
            });
            if let Some(ref meta) = identity.metadata {
                obj["userAgentMetadata"] = meta.clone();
            }
            obj
        });

        let bg_client = client.clone();
        let bg_registry = registry.clone();
        let bg_auto_attach = auto_attach_params.clone();
        let bg_override = override_params;
        let bg_tz = config.timezone_id.filter(|s| !s.trim().is_empty());
        let bg_locale = config.locale.filter(|s| !s.trim().is_empty());
        let bg_strip_webdriver = config.strip_webdriver;
        let bg_enable_network = config.enable_network;
        let fetch_response_pattern: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let bg_fetch_pattern = Arc::clone(&fetch_response_pattern);

        let barrier_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let bg_error = Arc::clone(&barrier_error);
        let in_flight = Arc::new(AtomicU64::new(0));
        let bg_in_flight = Arc::clone(&in_flight);
        let drained_notify = Arc::new(Notify::new());
        let bg_drained = Arc::clone(&drained_notify);

        let task = tokio::spawn(async move {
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
                        // P0 验证结论：必须先以 ready=false 入表再并发初始化，避免 targetInfoChanged 竞态丢失。
                        bg_registry.insert_pending(AttachedTarget {
                            target_id,
                            session_id: sid.clone(),
                            target_type: target_type.clone(),
                            url,
                            ready: false,
                            error: None,
                        });

                        let c = bg_client.clone();
                        let reg = bg_registry.clone();
                        let aa = bg_auto_attach.clone();
                        let ov = bg_override.clone();
                        let tz = bg_tz.clone();
                        let loc = bg_locale.clone();
                        let err_slot = Arc::clone(&bg_error);
                        let counter = Arc::clone(&bg_in_flight);
                        let done_notify = Arc::clone(&bg_drained);
                        let fetch_pat = bg_fetch_pattern.lock().ok().and_then(|g| g.clone());
                        counter.fetch_add(1, Ordering::SeqCst);

                        tokio::spawn(async move {
                            let is_frame = target_type == "page" || target_type == "iframe";
                            let timeout = DEFAULT_CDP_COMMAND_TIMEOUT;

                            let f_nested = async {
                                if is_frame {
                                    c.send("Target.setAutoAttach", aa, Some(&sid), timeout)
                                        .await
                                } else {
                                    Ok(Value::Null)
                                }
                            };
                            let f_ua = async {
                                if let Some(params) = ov {
                                    c.send(
                                        "Emulation.setUserAgentOverride",
                                        params,
                                        Some(&sid),
                                        timeout,
                                    )
                                    .await
                                } else {
                                    Ok(Value::Null)
                                }
                            };
                            let f_tz = async {
                                if is_frame {
                                    if let Some(timezone_id) = tz {
                                        return c
                                            .send(
                                                "Emulation.setTimezoneOverride",
                                                json!({ "timezoneId": timezone_id }),
                                                Some(&sid),
                                                timeout,
                                            )
                                            .await;
                                    }
                                }
                                Ok(Value::Null)
                            };
                            let f_loc = async {
                                if is_frame {
                                    if let Some(locale) = loc {
                                        return match c
                                            .send(
                                                "Emulation.setLocaleOverride",
                                                json!({ "locale": locale }),
                                                Some(&sid),
                                                timeout,
                                            )
                                            .await
                                        {
                                            Ok(v) => Ok(v),
                                            Err(e) if e.is_duplicate_locale() => Ok(Value::Null),
                                            Err(e) => Err(e),
                                        };
                                    }
                                }
                                Ok(Value::Null)
                            };
                            let f_webdriver = async {
                                if is_frame && bg_strip_webdriver {
                                    c.send(
                                        "Page.addScriptToEvaluateOnNewDocument",
                                        json!({
                                            "source": "Object.defineProperty(navigator, 'webdriver', { get: () => undefined });"
                                        }),
                                        Some(&sid),
                                        timeout,
                                    )
                                    .await
                                } else {
                                    Ok(Value::Null)
                                }
                            };
                            let f_network = async {
                                if is_frame && bg_enable_network {
                                    c.send("Network.enable", json!({}), Some(&sid), timeout)
                                        .await
                                } else {
                                    Ok(Value::Null)
                                }
                            };
                            let f_fetch = async {
                                if is_frame {
                                    if let Some(pattern) = fetch_pat {
                                        return c
                                            .send(
                                                "Fetch.enable",
                                                json!({
                                                    "patterns": [{
                                                        "urlPattern": pattern,
                                                        "requestStage": "Response"
                                                    }]
                                                }),
                                                Some(&sid),
                                                timeout,
                                            )
                                            .await;
                                    }
                                }
                                Ok(Value::Null)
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

                            let (r1, r2, r3, r4, r5, r6, r7) = tokio::join!(
                                f_nested,
                                f_ua,
                                f_tz,
                                f_loc,
                                f_webdriver,
                                f_network,
                                f_fetch
                            );
                            let mut init_err: Option<String> = None;
                            for (label, res) in [
                                ("子层身份屏障安装", r1),
                                ("UA-CH 初始化", r2),
                                ("时区初始化", r3),
                                ("语言初始化", r4),
                                ("webdriver 清理脚本", r5),
                                ("网络监听初始化", r6),
                                ("按需响应拦截初始化", r7),
                            ] {
                                if let Err(e) = res {
                                    if !e.is_missing_session() && init_err.is_none() {
                                        init_err =
                                            Some(format!("Target {target_type} {label}失败：{e}"));
                                    }
                                }
                            }

                            if init_err.is_none() {
                                if let Err(e) = f_resume.await {
                                    if !e.is_missing_session() {
                                        init_err =
                                            Some(format!("Target {target_type} 恢复运行失败：{e}"));
                                    }
                                }
                            }

                            if let Some(msg) = init_err {
                                if let Ok(mut guard) = err_slot.lock() {
                                    if guard.is_none() {
                                        *guard = Some(msg.clone());
                                    }
                                }
                                reg.mark_failed(&sid, msg);
                            } else {
                                reg.mark_ready(&sid);
                            }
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
                        // P0 验证结论：外层 sessionId 是父页面会话，必须按 targetInfo.targetId 更新子帧。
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
        let abort = task.abort_handle();

        let install_res = async {
            client
                .send_cancellable(
                    "Target.setAutoAttach",
                    auto_attach_params,
                    None,
                    DEFAULT_CDP_COMMAND_TIMEOUT,
                    cancel,
                )
                .await?;
            // getTargets 屏障：确保已有 Target 的 attachedToTarget 事件均已入队。
            client
                .send_cancellable(
                    "Target.getTargets",
                    json!({}),
                    None,
                    DEFAULT_CDP_COMMAND_TIMEOUT,
                    cancel,
                )
                .await?;

            tokio::time::sleep(Duration::from_millis(50)).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            while in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                if cancel.is_cancelled() {
                    return Err(CoreError::new(
                        crate::error::codes::CANCELLED,
                        "操作已取消",
                        false,
                    ));
                }
                let _ = tokio::time::timeout(Duration::from_millis(100), drained_notify.notified())
                    .await;
            }
            if in_flight.load(Ordering::SeqCst) > 0 {
                return Err(CoreError::new(
                    crate::error::codes::TIMEOUT,
                    "等待浏览器目标身份初始化超时",
                    true,
                ));
            }
            if let Ok(guard) = barrier_error.lock() {
                if let Some(ref err) = *guard {
                    return Err(CoreError::internal(err.clone()));
                }
            }
            Ok(())
        }
        .await;

        if let Err(err) = install_res {
            abort.abort();
            return Err(err);
        }

        Ok(Self {
            registry,
            fetch_response_pattern,
            abort,
        })
    }
}

impl Drop for IdentityBarrier {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_headless_ua_and_brands_without_duplicates() {
        let raw = json!({
            "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/149.0.0.0 Safari/537.36",
            "platform": "Win32",
            "metadata": {
                "brands": [
                    { "brand": "HeadlessChrome", "version": "149" },
                    { "brand": "Chromium", "version": "149" },
                    { "brand": "Google Chrome", "version": "149" }
                ],
                "fullVersionList": [
                    { "brand": "HeadlessChrome", "version": "149.0.0.0" },
                    { "brand": "Google Chrome", "version": "149.0.0.0" }
                ]
            }
        });
        let id = normalize_headless_identity(&raw).unwrap();
        assert!(!id.user_agent.contains("HeadlessChrome"));
        assert!(id.user_agent.contains("Chrome/149.0.0.0"));
        let brands = id.metadata.as_ref().unwrap()["brands"].as_array().unwrap();
        assert_eq!(brands.len(), 2);
        assert!(brands.iter().all(|b| b["brand"] != "HeadlessChrome"));

        let fvl = id.metadata.as_ref().unwrap()["fullVersionList"]
            .as_array()
            .unwrap();
        assert_eq!(fvl.len(), 2);
        assert_eq!(fvl[0]["brand"], "Chromium");
    }
}
