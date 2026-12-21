//! iCloud 隐私邮箱生产级双源 OOPIF CDP 浏览器驱动（复用 P3a `cdp/` 层与 `icloud-hme.js`）。
//!
//! 关键不变量：
//! - 复用 `BrowserLauncher` + `IdentityBarrier(enable_network: true)` + `NetworkCollector`；
//! - 主页与 `/applications/hidemyemail/` 跨站 OOPIF 拥有独立 `sessionId`，按 `(sessionId, requestId)` 精确读包；
//! - 仅当 200 HME 响应出现 `Network.getResponseBody` 读空时按需激活 `FetchResponseInterceptor` 逃生阀；
//! - 创建前先触发 `before_submit(candidate)` 落盘 durable intent，丢回包绝不重发；
//! - 永久删除前双次核对详情页邮箱与确认弹窗文案，并触发 `before_delete()` 落盘。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::browser::icloud::model::{
    classify_icloud_failure_for_action, compute_account_key, compute_equivalent_account_keys,
    now_ms, parse_icloud_list, IcloudError, IcloudStoredConfig,
};
use crate::browser::launcher::{AutomationBrowserHandle, BrowserLauncher};
use crate::browser::page_scripts::{
    build_script_invocation, load_page_script, ICLOUD_HME_SCRIPT_NAME,
};
use crate::cdp::network::{decode_cdp_body, extract_headers_array};
use crate::cdp::{CapturedExchange, NetworkCollector, WaitUntil};
use crate::dto::IcloudEmailDto;
use crate::error::CoreError;

pub const ICLOUD_HOME_URL_CN: &str = "https://www.icloud.com.cn/icloudplus/";
pub const ICLOUD_HOME_URL_GLOBAL: &str = "https://www.icloud.com/icloudplus/";
pub const ICLOUD_HOME_URL: &str = ICLOUD_HOME_URL_CN;
pub const ICLOUD_PROFILE_ROOT: &str = "icloud-profiles";
pub const ICLOUD_PROFILE_REL: &str = "icloud-profiles/primary";
pub const ICLOUD_RESOURCE_PREFIX: &str = "icloud_";
pub const ICLOUD_RESOURCE_ID: &str = "icloud_primary";

/// 按站点标识返回对应的 iCloud+ 入口 URL（默认中国大陆 `icloud.com.cn/icloudplus/`）。
pub fn icloud_home_url_for_site(site: &str) -> &'static str {
    if site == "global" {
        ICLOUD_HOME_URL_GLOBAL
    } else {
        ICLOUD_HOME_URL_CN
    }
}

/// 从真实 iCloud 主机名识别站点区域（`cn` / `global`）；本机测试环回地址或未知域名返回 `None`。
pub fn detect_icloud_site_from_host(host: &str) -> Option<&'static str> {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower == "icloud.com.cn" || lower.ends_with(".icloud.com.cn") {
        Some("cn")
    } else if lower == "icloud.com" || lower.ends_with(".icloud.com") {
        Some("global")
    } else {
        None
    }
}

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 校验 iCloud 资源/账号 ID（必须以 `icloud_` 开头，且仅含 `[A-Za-z0-9_-]`，避免与 `acc_*` / `tmp_*` 冲突）。
pub fn validate_icloud_resource_id(resource_id: &str) -> Result<String, CoreError> {
    if resource_id.is_empty()
        || resource_id != resource_id.trim()
        || resource_id.len() > 128
        || !resource_id.starts_with(ICLOUD_RESOURCE_PREFIX)
        || resource_id.len() == ICLOUD_RESOURCE_PREFIX.len()
        || !resource_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(CoreError::validation(format!(
            "非法的 iCloud 账号/资源 ID：{resource_id}"
        )));
    }
    Ok(resource_id.to_string())
}

/// 校验并规范化 iCloud Profile 相对路径（严格限定为 `icloud-profiles/<child>` 两段，防越界与 Windows 保留名）。
pub fn validate_icloud_profile_rel(profile_rel: &str) -> Result<String, CoreError> {
    if profile_rel.is_empty()
        || profile_rel != profile_rel.trim()
        || profile_rel.starts_with(['/', '\\'])
        || profile_rel.ends_with(['/', '\\'])
        || profile_rel.contains([':', '\0'])
        || profile_rel.chars().any(char::is_control)
    {
        return Err(CoreError::validation(format!(
            "非法的 iCloud profile 相对路径：{profile_rel}"
        )));
    }

    let parts: Vec<&str> = profile_rel.split(['/', '\\']).collect();
    if parts.len() != 2 || parts[0] != ICLOUD_PROFILE_ROOT {
        return Err(CoreError::validation(format!(
            "iCloud profile 相对路径必须位于 {ICLOUD_PROFILE_ROOT}/ 下：{profile_rel}"
        )));
    }

    let child = parts[1];
    if child.is_empty()
        || child != child.trim()
        || child.len() > 128
        || child == "."
        || child == ".."
        || child.starts_with('.')
        || child.ends_with('.')
        || !child
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(CoreError::validation(format!(
            "非法的 iCloud profile 子目录名：{profile_rel}"
        )));
    }

    let stem = child.split('.').next().unwrap_or("");
    if WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return Err(CoreError::validation(format!(
            "iCloud profile 子目录名不能使用系统保留名称：{profile_rel}"
        )));
    }

    Ok(format!("{ICLOUD_PROFILE_ROOT}/{child}"))
}

/// 将已校验的 `icloud-profiles/<child>` 相对路径安全拼接至 `data_dir` 下。
pub fn resolve_icloud_profile_dir(
    data_dir: &std::path::Path,
    profile_rel: &str,
) -> Result<PathBuf, CoreError> {
    let normalized = validate_icloud_profile_rel(profile_rel)?;
    let mut dir = data_dir.to_path_buf();
    for seg in normalized.split('/') {
        dir.push(seg);
    }
    Ok(dir)
}

static REAL_HME_HOST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:p\d+-)?maildomainws\.icloud\.com(?:\.cn)?$").unwrap());
static HME_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/v\d+/hme/(list|generate|reserve|deactivate|delete)$").unwrap());
static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^\s@]+@[^\s@]+\.[^\s@]+$").unwrap());

#[derive(Debug, Clone)]
pub struct IcloudListSnapshot {
    pub account_key: String,
    /// 同一 Apple ID（同一 `dsid`）在对侧站点（`cn` <-> `global`）对应的等价指纹，用于跨站点平滑迁移校验。
    pub equivalent_account_keys: Vec<String>,
    pub emails: Vec<IcloudEmailDto>,
    pub sequence: u64,
    /// 从真实 iCloud HME API 主机名识别出的站点区域（`cn` / `global`），测试环回地址为 `None`。
    pub detected_site: Option<String>,
}

impl IcloudListSnapshot {
    /// 判断列表快照是否归属于已绑定的 Apple 账号（匹配主指纹，或匹配同一 `dsid` 在对侧站点的等价指纹）。
    pub fn matches_account_key(&self, bound_key: &str) -> bool {
        self.account_key == bound_key
            || self
                .equivalent_account_keys
                .iter()
                .any(|alt| alt == bound_key)
    }
}

#[derive(Debug, Clone)]
pub struct IcloudEndpointConfig {
    pub home_url: String,
    /// 测试夹具可选：允许匹配本机 `127.0.0.1` / `localhost` 的 `/v2/hme/...` 端点。
    pub allow_loopback_hme: bool,
    /// 测试夹具可选：覆盖 iCloud Profile 目录（不影响用户真实 Profile）。
    pub profile_dir_override: Option<PathBuf>,
}

impl Default for IcloudEndpointConfig {
    fn default() -> Self {
        Self {
            home_url: ICLOUD_HOME_URL.into(),
            allow_loopback_hme: false,
            profile_dir_override: None,
        }
    }
}

impl IcloudEndpointConfig {
    pub fn uses_default_icloud_home(&self) -> bool {
        self.home_url == ICLOUD_HOME_URL_CN || self.home_url == ICLOUD_HOME_URL_GLOBAL
    }

    pub fn resolve_home_url(&self, site: &str) -> String {
        if self.uses_default_icloud_home() {
            icloud_home_url_for_site(site).to_string()
        } else {
            self.home_url.clone()
        }
    }

    pub fn match_hme_action(&self, raw_url: &str) -> Option<(Url, String)> {
        let parsed = Url::parse(raw_url).ok()?;
        let host = parsed.host_str()?;
        let host_ok = if self.allow_loopback_hme && matches!(host, "127.0.0.1" | "localhost") {
            matches!(parsed.scheme(), "http" | "https")
        } else {
            parsed.scheme() == "https" && REAL_HME_HOST_RE.is_match(host)
        };
        if !host_ok {
            return None;
        }
        let cap = HME_PATH_RE.captures(parsed.path())?;
        let action = cap.get(1)?.as_str().to_string();
        Some((parsed, action))
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub struct IcloudBrowserHooks {
    pub on_list: Arc<dyn Fn(IcloudListSnapshot) -> Result<(), IcloudError> + Send + Sync>,
    pub on_closed: Arc<dyn Fn() + Send + Sync>,
}

/// 浏览器驱动抽象：生产环境使用 [`CdpIcloudBrowser`]，单元测试可注入无浏览器替身验证状态机。
pub trait IcloudBrowserDriver: Send + Sync {
    fn launch<'a>(
        &'a self,
        config: IcloudStoredConfig,
        headed: bool,
        operation_id: Option<String>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), IcloudError>>;

    fn open_login<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>>;

    fn sync<'a>(&'a self) -> BoxFuture<'a, Result<IcloudListSnapshot, IcloudError>>;

    fn create<'a>(
        &'a self,
        config: IcloudStoredConfig,
        before_submit: Box<dyn FnOnce(String) -> Result<(), IcloudError> + Send>,
    ) -> BoxFuture<'a, Result<String, IcloudError>>;

    fn delete<'a>(
        &'a self,
        row: IcloudEmailDto,
        before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send>,
    ) -> BoxFuture<'a, Result<(), IcloudError>>;

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>>;

    /// 返回最近一次 `POST /hme/reserve` 的脱敏诊断摘要（用于核对未在列表出现时定位服务端响应）。
    fn last_reserve_summary(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone)]
enum HmeTarget {
    Oopif(String),
    SameOrigin(String),
}

impl HmeTarget {
    fn session_id(&self) -> &str {
        match self {
            Self::Oopif(sid) | Self::SameOrigin(sid) => sid.as_str(),
        }
    }

    fn decorate_args(&self, args: &Value) -> Value {
        match self {
            Self::Oopif(_) => args.clone(),
            Self::SameOrigin(_) => {
                let mut v = args.clone();
                if let Some(obj) = v.as_object_mut() {
                    obj.insert(
                        "frameUrlContains".into(),
                        json!("/applications/hidemyemail/"),
                    );
                }
                v
            }
        }
    }
}

struct BrowserRuntimeState {
    latest: Option<IcloudListSnapshot>,
    failure: Option<IcloudError>,
    submitted_candidate: Option<String>,
    reserved_candidate: Option<String>,
    last_reserve_summary: Option<String>,
    management_requested_at: Option<Instant>,
    missing_body_session: Option<String>,
    fetch_fallback_armed: bool,
    sync_since: u64,
    request_seqs: HashMap<(String, String), u64>,
}

struct ActiveCdpSession {
    handle: AutomationBrowserHandle,
    collector: NetworkCollector,
    cancel: CancellationToken,
    home_url: tokio::sync::Mutex<String>,
    header_seq_abort: AbortHandle,
    exchange_abort: AbortHandle,
    close_watch_abort: AbortHandle,
    fetch_paused_abort: tokio::sync::Mutex<Option<AbortHandle>>,
    fetch_enabled_sessions: tokio::sync::Mutex<HashSet<String>>,
}

/// 生产级双源 OOPIF iCloud CDP 浏览器控制器。
pub struct CdpIcloudBrowser {
    launcher: Arc<BrowserLauncher>,
    data_dir: PathBuf,
    resource_id: String,
    profile_rel: String,
    endpoints: IcloudEndpointConfig,
    hooks: IcloudBrowserHooks,
    sequence: Arc<AtomicU64>,
    closing: Arc<AtomicBool>,
    state: Arc<Mutex<BrowserRuntimeState>>,
    session: tokio::sync::Mutex<Option<ActiveCdpSession>>,
}

impl CdpIcloudBrowser {
    pub fn new(
        launcher: Arc<BrowserLauncher>,
        data_dir: PathBuf,
        endpoints: IcloudEndpointConfig,
        hooks: IcloudBrowserHooks,
    ) -> Self {
        Self::new_for_account(
            launcher,
            data_dir,
            ICLOUD_RESOURCE_ID.to_string(),
            ICLOUD_PROFILE_REL.to_string(),
            endpoints,
            hooks,
        )
    }

    pub fn new_for_account(
        launcher: Arc<BrowserLauncher>,
        data_dir: PathBuf,
        resource_id: impl Into<String>,
        profile_rel: impl Into<String>,
        endpoints: IcloudEndpointConfig,
        hooks: IcloudBrowserHooks,
    ) -> Self {
        Self {
            launcher,
            data_dir,
            resource_id: resource_id.into(),
            profile_rel: profile_rel.into(),
            endpoints,
            hooks,
            sequence: Arc::new(AtomicU64::new(0)),
            closing: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(BrowserRuntimeState {
                latest: None,
                failure: None,
                submitted_candidate: None,
                reserved_candidate: None,
                last_reserve_summary: None,
                management_requested_at: None,
                missing_body_session: None,
                fetch_fallback_armed: false,
                sync_since: 0,
                request_seqs: HashMap::new(),
            })),
            session: tokio::sync::Mutex::new(None),
        }
    }

    pub fn resource_id(&self) -> &str {
        &self.resource_id
    }

    pub fn profile_rel(&self) -> &str {
        &self.profile_rel
    }

    async fn sync_home_url_with_redirect(&self, session: &ActiveCdpSession) {
        if !self.endpoints.uses_default_icloud_home() {
            return;
        }
        let live_href = session
            .handle
            .client
            .evaluate(
                &session.handle.primary_session_id,
                "window.location.href",
                false,
                Duration::from_secs(2),
                &session.cancel,
            )
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .or_else(|| {
                session
                    .handle
                    .barrier
                    .registry()
                    .list_all()
                    .into_iter()
                    .find(|t| t.session_id == session.handle.primary_session_id)
                    .map(|t| t.url)
            });
        let live_site = live_href.and_then(|href| {
            let parsed = Url::parse(&href).ok()?;
            if parsed.scheme() != "https" {
                return None;
            }
            parsed
                .host_str()
                .and_then(detect_icloud_site_from_host)
                .map(str::to_string)
        });
        let resolved_site = live_site.or_else(|| {
            self.state
                .lock()
                .ok()
                .and_then(|st| st.latest.as_ref().and_then(|l| l.detected_site.clone()))
        });
        if let Some(site) = resolved_site {
            let mut guard = session.home_url.lock().await;
            *guard = icloud_home_url_for_site(&site).to_string();
        }
    }

    async fn eval_hme(
        &self,
        handle: &AutomationBrowserHandle,
        session_id: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, IcloudError> {
        let script = load_page_script(&self.data_dir, ICLOUD_HME_SCRIPT_NAME);
        let expr = build_script_invocation(&script, args);
        handle
            .client
            .evaluate(session_id, &expr, false, Duration::from_secs(10), cancel)
            .await
            .map_err(|e| match e {
                crate::cdp::CdpError::Cancelled => {
                    IcloudError::new("cancelled", "iCloud 操作已停止")
                }
                crate::cdp::CdpError::Timeout(_) => {
                    IcloudError::new("timeout", "等待 iCloud 页面响应超时")
                }
                other => IcloudError::new("service", format!("iCloud 页面脚本执行失败：{other}")),
            })
    }

    fn check_aborted_or_failed(&self, session: &ActiveCdpSession) -> Result<(), IcloudError> {
        if self.closing.load(Ordering::SeqCst) || session.cancel.is_cancelled() {
            return Err(IcloudError::new("cancelled", "iCloud 操作已停止"));
        }
        if !session.handle.client.is_connected() {
            return Err(IcloudError::new(
                "uncertain",
                "iCloud 浏览器连接意外断开，将重新同步核对",
            ));
        }
        if let Ok(st) = self.state.lock() {
            if let Some(ref err) = st.failure {
                return Err(err.clone());
            }
        }
        Ok(())
    }

    async fn eval_hme_target(
        &self,
        handle: &AutomationBrowserHandle,
        target: &HmeTarget,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, IcloudError> {
        let decorated = target.decorate_args(args);
        self.eval_hme(handle, target.session_id(), &decorated, cancel)
            .await
    }

    fn find_hme_iframe_session(&self, handle: &AutomationBrowserHandle) -> Option<String> {
        handle
            .barrier
            .registry()
            .list_all()
            .into_iter()
            .find(|t| t.ready && t.url.contains("/applications/hidemyemail/"))
            .map(|t| t.session_id)
    }

    fn assign_request_seq(
        sequence: &AtomicU64,
        state: &Mutex<BrowserRuntimeState>,
        sid: &str,
        req_key: &str,
    ) -> u64 {
        if let Ok(mut st) = state.lock() {
            let key = (sid.to_string(), req_key.to_string());
            if let Some(&existing) = st.request_seqs.get(&key) {
                return existing;
            }
            if st.request_seqs.len() > 512 {
                let cutoff = sequence.load(Ordering::SeqCst).saturating_sub(256);
                st.request_seqs.retain(|_, v| *v > cutoff);
            }
            let next = sequence.fetch_add(1, Ordering::SeqCst) + 1;
            st.request_seqs.insert(key, next);
            return next;
        }
        sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 按需在身份屏障（放行新子帧执行前）与当前就绪会话上启用限定 HME 路径的 `Fetch.enable` 逃生阀，
    /// 并维护单一的 `Fetch.requestPaused` 处理协程（所有会话共享，读完包先处理状态再放行）。
    async fn arm_fetch_fallback(&self, session: &ActiveCdpSession, extra_sid: Option<&str>) {
        const HME_FETCH_PATTERN: &str = "*://*/v*/hme/*";

        // 1. 先武装 IdentityBarrier：刷新/新建跨源 OOPIF 在 Runtime.runIfWaitingForDebugger 前即启用 Fetch.enable
        session
            .handle
            .barrier
            .arm_fetch_response_pattern(Some(HME_FETCH_PATTERN.to_string()));

        // 2. 启动全局 Fetch.requestPaused 监听（一次即可覆盖全部已有与新建子会话）
        {
            let mut task_slot = session.fetch_paused_abort.lock().await;
            if task_slot.is_none() {
                let mut rx = session.handle.client.subscribe();
                let bg_client = session.handle.client.clone();
                let endpoints_bg = self.endpoints.clone();
                let seq_bg = Arc::clone(&self.sequence);
                let state_bg = Arc::clone(&self.state);
                let on_list_bg = Arc::clone(&self.hooks.on_list);
                let task = tokio::spawn(async move {
                    loop {
                        let evt = match rx.recv().await {
                            Ok(e) => e,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        };
                        if evt.method != "Fetch.requestPaused" {
                            continue;
                        }
                        let Some(sid) = evt.session_id else {
                            continue;
                        };
                        let Some(request_id) = evt
                            .params
                            .get("requestId")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                        else {
                            continue;
                        };
                        // 使用 networkId 与 Network.responseReceived 共享同一响应头序号（缺失时退回 requestId）
                        let seq_key = evt
                            .params
                            .get("networkId")
                            .and_then(Value::as_str)
                            .unwrap_or(&request_id)
                            .to_string();
                        let url = evt
                            .params
                            .pointer("/request/url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if endpoints_bg.match_hme_action(&url).is_some() {
                            Self::assign_request_seq(&seq_bg, &state_bg, &sid, &seq_key);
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

                        let c = bg_client.clone();
                        let ep = endpoints_bg.clone();
                        let seq = Arc::clone(&seq_bg);
                        let st = Arc::clone(&state_bg);
                        let on_list = Arc::clone(&on_list_bg);
                        tokio::spawn(async move {
                            let body = c
                                .send(
                                    "Fetch.getResponseBody",
                                    json!({ "requestId": request_id }),
                                    Some(&sid),
                                    Duration::from_secs(5),
                                )
                                .await
                                .ok()
                                .and_then(decode_cdp_body);
                            let exchange = CapturedExchange {
                                session_id: sid.clone(),
                                request_id: seq_key,
                                url,
                                method,
                                post_data,
                                status,
                                headers,
                                body,
                                loading_failed: None,
                            };
                            // 在 continueResponse 放行前先更新本地状态，避免 Network.loadingFinished 抢跑
                            Self::process_exchange(&exchange, &ep, &seq, &st, &on_list, true);
                            let _ = c
                                .send(
                                    "Fetch.continueResponse",
                                    json!({ "requestId": request_id }),
                                    Some(&sid),
                                    Duration::from_secs(5),
                                )
                                .await;
                        });
                    }
                });
                *task_slot = Some(task.abort_handle());
            }
        }

        // 3. 为当前已就绪会话补装 Fetch.enable
        let mut sids = Vec::new();
        if let Some(sid) = extra_sid {
            if !sid.is_empty() {
                sids.push(sid.to_string());
            }
        }
        if !sids.contains(&session.handle.primary_session_id) {
            sids.push(session.handle.primary_session_id.clone());
        }
        for t in session.handle.barrier.registry().list_all() {
            if t.ready
                && matches!(t.target_type.as_str(), "page" | "iframe")
                && !sids.contains(&t.session_id)
            {
                sids.push(t.session_id);
            }
        }
        let mut enabled = session.fetch_enabled_sessions.lock().await;
        for sid in sids {
            if enabled.contains(&sid) {
                continue;
            }
            if session
                .handle
                .client
                .send(
                    "Fetch.enable",
                    json!({
                        "patterns": [{
                            "urlPattern": HME_FETCH_PATTERN,
                            "requestStage": "Response"
                        }]
                    }),
                    Some(&sid),
                    Duration::from_secs(5),
                )
                .await
                .is_ok()
            {
                enabled.insert(sid);
            }
        }
    }

    async fn try_request_management(&self, session: &ActiveCdpSession) {
        if self.find_hme_iframe_session(&session.handle).is_some() {
            return;
        }
        if let Ok(st) = self.state.lock() {
            if let Some(last) = st.management_requested_at {
                if last.elapsed() < Duration::from_secs(5) {
                    return;
                }
            }
        }

        // 在主页面及所有已就绪子帧中查找唯一“隐藏邮件地址”入口按钮
        let mut targets = vec![session.handle.primary_session_id.clone()];
        for t in session.handle.barrier.registry().list_all() {
            if t.ready
                && matches!(t.target_type.as_str(), "page" | "iframe")
                && t.session_id != session.handle.primary_session_id
            {
                targets.push(t.session_id);
            }
        }

        let mut matched: Option<(String, f64, f64)> = None;
        let mut total_count = 0usize;
        for sid in targets {
            if let Ok(res) = self
                .eval_hme(
                    &session.handle,
                    &sid,
                    &json!({ "action": "findManagementEntry" }),
                    &session.cancel,
                )
                .await
            {
                let count = res.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
                total_count += count;
                if count == 1 && res.get("visible").and_then(Value::as_bool) == Some(true) {
                    if let (Some(x), Some(y)) = (
                        res.get("x").and_then(Value::as_f64),
                        res.get("y").and_then(Value::as_f64),
                    ) {
                        matched = Some((sid, x, y));
                    }
                }
            }
        }
        if total_count == 1 {
            if let Some((sid, x, y)) = matched {
                if self.find_hme_iframe_session(&session.handle).is_some() {
                    return;
                }
                if session
                    .handle
                    .client
                    .click_at(&sid, x, y, &session.cancel)
                    .await
                    .is_ok()
                {
                    if let Ok(mut st) = self.state.lock() {
                        st.management_requested_at = Some(Instant::now());
                    }
                }
            }
        }
    }

    async fn is_sign_in_visible(&self, session: &ActiveCdpSession) -> bool {
        let mut sids = vec![session.handle.primary_session_id.clone()];
        for t in session.handle.barrier.registry().list_all() {
            if t.ready
                && matches!(t.target_type.as_str(), "page" | "iframe")
                && !sids.contains(&t.session_id)
            {
                sids.push(t.session_id);
            }
        }
        for sid in sids {
            if let Ok(res) = self
                .eval_hme(
                    &session.handle,
                    &sid,
                    &json!({ "action": "isSignInVisible" }),
                    &session.cancel,
                )
                .await
            {
                if res.get("visible").and_then(Value::as_bool) == Some(true) {
                    return true;
                }
            }
        }
        false
    }

    async fn open_management(&self, session: &ActiveCdpSession) -> Result<HmeTarget, IcloudError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            self.check_aborted_or_failed(session)?;
            if self
                .state
                .lock()
                .ok()
                .is_some_and(|st| st.fetch_fallback_armed)
            {
                self.arm_fetch_fallback(session, None).await;
            }
            if let Some(iframe_sid) = self.find_hme_iframe_session(&session.handle) {
                let target = HmeTarget::Oopif(iframe_sid);
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &target,
                        &json!({ "action": "findAddButton" }),
                        &session.cancel,
                    )
                    .await
                {
                    if res.get("count").and_then(Value::as_u64) == Some(1)
                        && res.get("visible").and_then(Value::as_bool) == Some(true)
                    {
                        return Ok(target);
                    }
                }
            } else {
                let same_origin = HmeTarget::SameOrigin(session.handle.primary_session_id.clone());
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &same_origin,
                        &json!({ "action": "findAddButton" }),
                        &session.cancel,
                    )
                    .await
                {
                    if res.get("count").and_then(Value::as_u64) == Some(1)
                        && res.get("visible").and_then(Value::as_bool) == Some(true)
                    {
                        return Ok(same_origin);
                    }
                }
            }
            self.try_request_management(session).await;
            sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
        }
        Err(IcloudError::new(
            "timeout",
            "未能打开隐藏邮件地址管理窗口，请打开 iCloud 检查页面",
        ))
    }

    async fn assert_detail_email(
        &self,
        session: &ActiveCdpSession,
        target: &HmeTarget,
        expected_email: &str,
    ) -> Result<(), IcloudError> {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            self.check_aborted_or_failed(session)?;
            if let Ok(res) = self
                .eval_hme_target(
                    &session.handle,
                    target,
                    &json!({ "action": "readDetailEmail" }),
                    &session.cancel,
                )
                .await
            {
                if res.get("count").and_then(Value::as_u64) == Some(1)
                    && res.get("visible").and_then(Value::as_bool) == Some(true)
                {
                    let actual = res
                        .get("email")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if !actual.eq_ignore_ascii_case(expected_email) {
                        return Err(IcloudError::new(
                            "format",
                            "邮箱详情与待删除地址不一致，未提交操作",
                        ));
                    }
                    return Ok(());
                }
            }
            sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
        }
        Err(IcloudError::new(
            "timeout",
            "未找到待删除邮箱的详情，未提交操作",
        ))
    }

    async fn confirm_email_action(
        &self,
        session: &ActiveCdpSession,
        target: &HmeTarget,
        row: &IcloudEmailDto,
        detail_action: &str,
        before_submit: Option<Box<dyn FnOnce() -> Result<(), IcloudError> + Send>>,
    ) -> Result<(), IcloudError> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let (bx, by) = loop {
            self.check_aborted_or_failed(session)?;
            if let Ok(res) = self
                .eval_hme_target(
                    &session.handle,
                    target,
                    &json!({ "action": "findConfirmDialog", "detailAction": detail_action }),
                    &session.cancel,
                )
                .await
            {
                if res.get("alertCount").and_then(Value::as_u64) == Some(1)
                    && res.get("alertVisible").and_then(Value::as_bool) == Some(true)
                    && res.get("promptCount").and_then(Value::as_u64) == Some(1)
                    && res.get("buttonFound").and_then(Value::as_bool) == Some(true)
                {
                    if let (Some(x), Some(y)) = (
                        res.pointer("/button/x").and_then(Value::as_f64),
                        res.pointer("/button/y").and_then(Value::as_f64),
                    ) {
                        break (x, y);
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(IcloudError::new(
                    "timeout",
                    "未找到邮箱操作确认窗口，未提交操作",
                ));
            }
            sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
        };

        // 确认前再次核对详情页邮箱
        self.assert_detail_email(session, target, &row.email)
            .await?;

        if let Some(cb) = before_submit {
            cb()?;
        }

        // 在点击确认前订阅流式回包，只保留本次需要匹配的 deactivate/delete 响应，不累积历史列表正文
        let mut ex_rx = session.collector.subscribe();
        session
            .handle
            .client
            .click_at(target.session_id(), bx, by, &session.cancel)
            .await
            .map_err(|_| IcloudError::new("service", "点击确认按钮失败"))?;

        let expected_action = detail_action.to_string();
        let expected_id = row.id.clone();
        let wait_deadline = Instant::now() + Duration::from_secs(30);
        let exchange = loop {
            if session.cancel.is_cancelled() {
                return Err(IcloudError::new("cancelled", "iCloud 操作已停止"));
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(IcloudError::new(
                    "timeout",
                    "未收到明确的操作结果，请同步列表核对",
                ));
            }
            let next = tokio::select! {
                _ = session.cancel.cancelled() => {
                    return Err(IcloudError::new("cancelled", "iCloud 操作已停止"));
                }
                _ = session.handle.client.wait_closed() => {
                    return Err(IcloudError::new("uncertain", "操作期间浏览器已关闭，请同步列表核对"));
                }
                recv = tokio::time::timeout(remaining, ex_rx.recv()) => recv,
            };
            match next {
                Ok(Ok(ex)) => {
                    if ex.method != "POST" {
                        continue;
                    }
                    let Some((_, act)) = self.endpoints.match_hme_action(&ex.url) else {
                        continue;
                    };
                    if act != expected_action {
                        continue;
                    }
                    let id_matches = ex
                        .post_data
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| {
                            v.get("anonymousId")
                                .and_then(Value::as_str)
                                .map(|id| id == expected_id)
                        })
                        .unwrap_or(false);
                    if id_matches {
                        break ex;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return Err(IcloudError::new(
                        "uncertain",
                        "未收到明确的操作结果，请同步列表核对",
                    ));
                }
                Err(_) => {
                    return Err(IcloudError::new(
                        "timeout",
                        "未收到明确的操作结果，请同步列表核对",
                    ));
                }
            }
        };

        if exchange.loading_failed.is_some() {
            return Err(IcloudError::new(
                "uncertain",
                "操作请求连接中断，请同步列表核对",
            ));
        }
        let body = exchange
            .body
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        if let Some(err) = classify_icloud_failure_for_action(
            Some(detail_action),
            exchange.status,
            body.as_ref(),
            exchange.headers.get("retry-after").map(String::as_str),
            now_ms(),
        ) {
            // 仅当 POST /hme/delete 收到非 5xx 的明确服务端拒绝（且未断连）时，标记 delete_rejected，避免多余 uncertain 状态
            let is_explicit_delete_reject = detail_action == "delete"
                && exchange.status.is_some_and(|s| s < 500)
                && exchange.loading_failed.is_none();
            return Err(if is_explicit_delete_reject {
                err.delete_rejected()
            } else {
                err
            });
        }
        if body
            .as_ref()
            .and_then(|v| v.get("success").and_then(Value::as_bool))
            != Some(true)
        {
            return Err(IcloudError::new(
                "uncertain",
                "未收到明确的操作结果，请同步列表核对",
            ));
        }
        Ok(())
    }

    fn process_exchange(
        exchange: &CapturedExchange,
        endpoints: &IcloudEndpointConfig,
        sequence: &AtomicU64,
        state: &Mutex<BrowserRuntimeState>,
        on_list: &Arc<dyn Fn(IcloudListSnapshot) -> Result<(), IcloudError> + Send + Sync>,
        from_fetch: bool,
    ) {
        let Some((url, action)) = endpoints.match_hme_action(&exchange.url) else {
            return;
        };
        let retry_after = exchange.headers.get("retry-after").map(String::as_str);
        let parsed_body = exchange
            .body
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());

        if action == "list" {
            // 明确鉴权/限流状态码优先识别，不因响应顺序而丢失
            if exchange
                .status
                .is_some_and(|s| matches!(s, 401 | 403 | 421 | 429 | 450))
            {
                if let Some(err) = classify_icloud_failure_for_action(
                    Some(action.as_str()),
                    exchange.status,
                    parsed_body.as_ref(),
                    retry_after,
                    now_ms(),
                ) {
                    if let Ok(mut st) = state.lock() {
                        if st.failure.is_none() {
                            st.failure = Some(err);
                        }
                    }
                }
                return;
            }

            // 按响应头阶段确定的序号过滤：早于本次同步边界或落后于已接受最新快照的晚到响应一律丢弃
            let seq = Self::assign_request_seq(
                sequence,
                state,
                &exchange.session_id,
                &exchange.request_id,
            );
            let is_stale = state.lock().ok().is_some_and(|st| {
                seq <= st.sync_since
                    || st
                        .latest
                        .as_ref()
                        .is_some_and(|l| seq < l.sequence || (!from_fetch && seq == l.sequence))
            });
            if is_stale {
                return;
            }

            if let Some(err) = classify_icloud_failure_for_action(
                Some(action.as_str()),
                exchange.status,
                parsed_body.as_ref(),
                retry_after,
                now_ms(),
            ) {
                if let Ok(mut st) = state.lock() {
                    if st.failure.is_none() {
                        st.failure = Some(err);
                    }
                }
                return;
            }
            if exchange.loading_failed.is_some() {
                if let Ok(mut st) = state.lock() {
                    if st.failure.is_none() {
                        st.failure = Some(IcloudError::new("service", "iCloud 列表请求中断"));
                    }
                }
                return;
            }
            // 区分“200 漏读响应体”与“已读到非法 JSON”：
            // NetworkCollector 首次漏读交由 sync() 启用 Fetch 逃生阀重读；若已由 Fetch 接管仍读空则直接报缺失。
            if exchange.status == Some(200) && exchange.body.is_none() {
                if let Ok(mut st) = state.lock() {
                    if from_fetch {
                        if st.failure.is_none() {
                            st.failure = Some(IcloudError::new("format", "iCloud 列表响应体缺失"));
                        }
                    } else if !st.fetch_fallback_armed {
                        st.missing_body_session = Some(exchange.session_id.clone());
                        st.fetch_fallback_armed = true;
                    }
                }
                return;
            }
            let Some(ref body) = parsed_body else {
                if let Ok(mut st) = state.lock() {
                    if st.failure.is_none() {
                        st.failure = Some(IcloudError::new("format", "iCloud 列表响应格式无效"));
                    }
                }
                return;
            };
            // 对齐旧版 src/icloud/browser.js:99：dsid 必须为非空纯 ASCII 数字串，拒绝 "undefined" 等非法标识
            let dsid = url
                .query_pairs()
                .find(|(k, _)| k == "dsid")
                .map(|(_, v)| v.into_owned())
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
            let Some(dsid) = dsid else {
                if let Ok(mut st) = state.lock() {
                    if st.failure.is_none() {
                        st.failure = Some(IcloudError::new(
                            "format",
                            "无法确认 iCloud 账号标识，已停止同步",
                        ));
                    }
                }
                return;
            };
            match parse_icloud_list(body) {
                Ok(emails) => {
                    let host = url.host_str().unwrap_or("");
                    let account_key = compute_account_key(host, &dsid);
                    let detected_site = detect_icloud_site_from_host(host).map(str::to_string);
                    let equivalent_account_keys = if detected_site.is_some() {
                        compute_equivalent_account_keys(host, &dsid)
                    } else {
                        Vec::new()
                    };
                    let snap = IcloudListSnapshot {
                        account_key,
                        equivalent_account_keys,
                        emails,
                        sequence: seq,
                        detected_site,
                    };
                    // 调用 on_list 前再次确认未落后于并发新快照
                    let still_fresh = state.lock().ok().is_some_and(|st| {
                        seq > st.sync_since && st.latest.as_ref().is_none_or(|l| seq > l.sequence)
                    });
                    if !still_fresh {
                        return;
                    }
                    if let Err(err) = on_list(snap.clone()) {
                        if let Ok(mut st) = state.lock() {
                            st.failure = Some(err);
                        }
                        return;
                    }
                    if let Ok(mut st) = state.lock() {
                        if seq > st.sync_since
                            && st.latest.as_ref().is_none_or(|l| seq > l.sequence)
                        {
                            st.failure = None;
                            st.latest = Some(snap);
                        }
                    }
                }
                Err(err) => {
                    if let Ok(mut st) = state.lock() {
                        if st.failure.is_none() {
                            st.failure = Some(err);
                        }
                    }
                }
            }
            return;
        }

        if action == "generate" {
            // 候选地址生成阶段（提交前，pendingCreate 为空）：将 429/限额/鉴权/服务错误交由现有分类与冷却逻辑，
            // 绝不设 creation_rejected（仅匹配本次提交候选的 reserve 拒绝可设 creation_rejected）。
            if let Some(err) = classify_icloud_failure_for_action(
                Some(action.as_str()),
                exchange.status,
                parsed_body.as_ref(),
                retry_after,
                now_ms(),
            ) {
                if let Ok(mut st) = state.lock() {
                    if exchange
                        .status
                        .is_some_and(|s| matches!(s, 401 | 403 | 421 | 429 | 450))
                        || st.failure.is_none()
                    {
                        st.failure = Some(err);
                    }
                }
            }
            return;
        }

        if action == "reserve" && exchange.method == "POST" {
            let submitted_now = state
                .lock()
                .ok()
                .and_then(|st| st.submitted_candidate.clone());
            let matches_candidate =
                reserve_matches_candidate(exchange.post_data.as_deref(), submitted_now.as_deref());

            // 收到 HTTP 429 响应头时即按 Retry-After 记冷却，即使响应体中途断流也不得丢失；
            // 仅当 reserve 明确归属本次提交候选地址时，才可将本次创建标为 creation_rejected。
            if exchange.status == Some(429) {
                if let Some(err) = classify_icloud_failure_for_action(
                    Some(action.as_str()),
                    exchange.status,
                    parsed_body.as_ref(),
                    retry_after,
                    now_ms(),
                ) {
                    let final_err = if matches_candidate {
                        err.rejected()
                    } else {
                        err
                    };
                    if let Ok(mut st) = state.lock() {
                        st.failure = Some(final_err);
                    }
                    return;
                }
            }

            // 连接中断 / 丢回包：绝不设 creation_rejected，保留 durable intent 走只查列表核对！
            if exchange.loading_failed.is_some() {
                if let Ok(mut st) = state.lock() {
                    if st.failure.is_none() {
                        st.failure = Some(IcloudError::new(
                            "uncertain",
                            "提交后连接中断，将同步列表核对结果（不会重复提交）",
                        ));
                    }
                }
                return;
            }
            if exchange.status == Some(200) && exchange.body.is_none() {
                if let Ok(mut st) = state.lock() {
                    if !from_fetch && !st.fetch_fallback_armed {
                        st.missing_body_session = Some(exchange.session_id.clone());
                        st.fetch_fallback_armed = true;
                    }
                }
                return;
            }

            if let Some(err) = classify_icloud_failure_for_action(
                Some(action.as_str()),
                exchange.status,
                parsed_body.as_ref(),
                retry_after,
                now_ms(),
            ) {
                // 仅非 5xx 且明确归属本次提交候选地址的业务拒绝，才可标记 creation_rejected 清除意图
                let is_explicit_reject =
                    exchange.status.is_some_and(|s| s < 500) && matches_candidate;
                let final_err = if is_explicit_reject {
                    err.rejected()
                } else {
                    err
                };
                if let Ok(mut st) = state.lock() {
                    st.failure = Some(final_err);
                }
                return;
            }
            if !matches_candidate {
                return;
            }
            let expected = submitted_now.as_deref().unwrap_or("");
            let summary =
                summarize_reserve_response(exchange.status, parsed_body.as_ref(), expected);
            if let Ok(mut st) = state.lock() {
                st.last_reserve_summary = Some(summary);
            }
            if parsed_body
                .as_ref()
                .and_then(|v| v.get("success").and_then(Value::as_bool))
                == Some(true)
            {
                if let Ok(mut st) = state.lock() {
                    st.failure = None;
                    st.reserved_candidate = st.submitted_candidate.clone();
                }
            } else if let Ok(mut st) = state.lock() {
                if st.failure.is_none() {
                    st.failure = Some(IcloudError::new(
                        "uncertain",
                        "未收到明确的创建响应，请同步列表核对",
                    ));
                }
            }
        }
    }
}

impl IcloudBrowserDriver for CdpIcloudBrowser {
    fn launch<'a>(
        &'a self,
        config: IcloudStoredConfig,
        headed: bool,
        operation_id: Option<String>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), IcloudError>> {
        Box::pin(async move {
            let spec = self
                .launcher
                .prepare_icloud_spec(
                    &self.resource_id,
                    (
                        &self.profile_rel,
                        self.endpoints.profile_dir_override.clone(),
                    ),
                    &config.network_mode,
                    !headed,
                    operation_id,
                    &cancel,
                )
                .await
                .map_err(|e| IcloudError::new("service", e.message))?;

            let handle = self
                .launcher
                .launch_automation(spec, &cancel)
                .await
                .map_err(|e| IcloudError::new("service", e.message))?;

            // 在收到响应头（Network.responseReceived）时即确定请求顺序，避免晚到旧响应体覆盖新快照
            let mut header_rx = handle.client.subscribe();
            let endpoints_hdr = self.endpoints.clone();
            let seq_hdr = Arc::clone(&self.sequence);
            let state_hdr = Arc::clone(&self.state);
            let header_seq_task = tokio::spawn(async move {
                loop {
                    match header_rx.recv().await {
                        Ok(evt) if evt.method == "Network.responseReceived" => {
                            let Some(sid) = evt.session_id.as_deref() else {
                                continue;
                            };
                            let Some(req_id) = evt.params.get("requestId").and_then(Value::as_str)
                            else {
                                continue;
                            };
                            let url = evt
                                .params
                                .pointer("/response/url")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if endpoints_hdr.match_hme_action(url).is_some() {
                                Self::assign_request_seq(&seq_hdr, &state_hdr, sid, req_id);
                            }
                        }
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            let endpoints_for_filter = self.endpoints.clone();
            let collector = NetworkCollector::start_streaming(handle.client.clone(), move |url| {
                endpoints_for_filter.match_hme_action(url).is_some()
            });

            let mut ex_rx = collector.subscribe();
            let endpoints_bg = self.endpoints.clone();
            let seq_bg = Arc::clone(&self.sequence);
            let state_bg = Arc::clone(&self.state);
            let on_list_bg = Arc::clone(&self.hooks.on_list);
            let exchange_task = tokio::spawn(async move {
                loop {
                    match ex_rx.recv().await {
                        Ok(exchange) => {
                            Self::process_exchange(
                                &exchange,
                                &endpoints_bg,
                                &seq_bg,
                                &state_bg,
                                &on_list_bg,
                                false,
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            let client_watch = handle.client.clone();
            let closing_watch = Arc::clone(&self.closing);
            let on_closed_bg = Arc::clone(&self.hooks.on_closed);
            let close_watch_task = tokio::spawn(async move {
                client_watch.wait_closed().await;
                if !closing_watch.load(Ordering::SeqCst) {
                    (on_closed_bg)();
                }
            });

            let resolved_home_url = self.endpoints.resolve_home_url(&config.site);
            let mut slot = self.session.lock().await;
            *slot = Some(ActiveCdpSession {
                handle,
                collector,
                cancel,
                home_url: tokio::sync::Mutex::new(resolved_home_url),
                header_seq_abort: header_seq_task.abort_handle(),
                exchange_abort: exchange_task.abort_handle(),
                close_watch_abort: close_watch_task.abort_handle(),
                fetch_paused_abort: tokio::sync::Mutex::new(None),
                fetch_enabled_sessions: tokio::sync::Mutex::new(HashSet::new()),
            });
            Ok(())
        })
    }

    fn open_login<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
        Box::pin(async move {
            let guard = self.session.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| IcloudError::new("service", "iCloud 浏览器未启动"))?;
            if let Ok(mut st) = self.state.lock() {
                st.management_requested_at = None;
            }
            // 若手动登录过程中被 Apple 重定向至 icloud.com 或 icloud.com.cn，沿用实际落点域名避免丢会话 Cookie
            self.sync_home_url_with_redirect(session).await;
            let target_url = session.home_url.lock().await.clone();
            if let Err(err) = session
                .handle
                .client
                .navigate_and_wait(
                    &session.handle.primary_session_id,
                    &target_url,
                    WaitUntil::DomContentLoaded,
                    Duration::from_secs(45),
                    &session.cancel,
                )
                .await
            {
                self.check_aborted_or_failed(session)?;
                return Err(match err {
                    crate::cdp::CdpError::Timeout(_) => {
                        IcloudError::new("timeout", "打开 iCloud 页面超时，请检查网络后重试")
                    }
                    _ => IcloudError::new("service", "打开 iCloud 页面失败，请检查网络后重试"),
                });
            }
            Ok(())
        })
    }

    fn sync<'a>(&'a self) -> BoxFuture<'a, Result<IcloudListSnapshot, IcloudError>> {
        Box::pin(async move {
            let was_armed = {
                if let Ok(mut st) = self.state.lock() {
                    st.failure = None;
                    st.submitted_candidate = None;
                    st.reserved_candidate = None;
                    st.missing_body_session = None;
                    st.fetch_fallback_armed
                } else {
                    false
                }
            };
            {
                let guard = self.session.lock().await;
                if let Some(session) = guard.as_ref() {
                    if was_armed {
                        self.arm_fetch_fallback(session, None).await;
                    }
                }
            }
            let mut since = self.sequence.load(Ordering::SeqCst);
            if let Ok(mut st) = self.state.lock() {
                st.sync_since = since;
            }
            self.open_login().await?;

            let guard = self.session.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| IcloudError::new("service", "iCloud 浏览器未启动"))?;

            let deadline = Instant::now() + Duration::from_secs(45);
            let mut sign_in_visible_since: Option<Instant> = None;
            let mut retried_with_fetch = false;

            while Instant::now() < deadline {
                self.check_aborted_or_failed(session)?;
                if let Ok(st) = self.state.lock() {
                    if let Some(ref snap) = st.latest {
                        if snap.sequence > since {
                            return Ok(snap.clone());
                        }
                    }
                }
                let missing_sid = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|mut st| st.missing_body_session.take());
                if let Some(bad_sid) = missing_sid {
                    self.arm_fetch_fallback(session, Some(&bad_sid)).await;
                    if !retried_with_fetch {
                        retried_with_fetch = true;
                        since = self.sequence.load(Ordering::SeqCst);
                        if let Ok(mut st) = self.state.lock() {
                            st.sync_since = since;
                            st.management_requested_at = None;
                        }
                        self.sync_home_url_with_redirect(session).await;
                        let retry_url = session.home_url.lock().await.clone();
                        if let Err(err) = session
                            .handle
                            .client
                            .navigate_and_wait(
                                &session.handle.primary_session_id,
                                &retry_url,
                                WaitUntil::DomContentLoaded,
                                Duration::from_secs(30),
                                &session.cancel,
                            )
                            .await
                        {
                            self.check_aborted_or_failed(session)?;
                            return Err(match err {
                                crate::cdp::CdpError::Timeout(_) => IcloudError::new(
                                    "timeout",
                                    "打开 iCloud 页面超时，请检查网络后重试",
                                ),
                                _ => IcloudError::new(
                                    "service",
                                    "打开 iCloud 页面失败，请检查网络后重试",
                                ),
                            });
                        }
                        continue;
                    }
                    return Err(IcloudError::new("format", "iCloud 列表响应体缺失"));
                }
                if self.is_sign_in_visible(session).await {
                    let started = sign_in_visible_since.get_or_insert_with(Instant::now);
                    if started.elapsed() >= Duration::from_secs(12) {
                        return Err(IcloudError::new(
                            "auth",
                            "请打开 iCloud 浏览器手动登录，选择保持登录后同步列表",
                        ));
                    }
                } else {
                    sign_in_visible_since = None;
                }
                self.try_request_management(session).await;
                sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
            }

            Err(IcloudError::new(
                "timeout",
                "等待 iCloud 列表同步超时，请检查网络和登录状态",
            ))
        })
    }

    fn create<'a>(
        &'a self,
        config: IcloudStoredConfig,
        before_submit: Box<dyn FnOnce(String) -> Result<(), IcloudError> + Send>,
    ) -> BoxFuture<'a, Result<String, IcloudError>> {
        Box::pin(async move {
            if let Ok(mut st) = self.state.lock() {
                st.failure = None;
                st.missing_body_session = None;
                st.last_reserve_summary = None;
            }
            let guard = self.session.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| IcloudError::new("service", "iCloud 浏览器未启动"))?;

            let target = self.open_management(session).await?;
            let sid = target.session_id();

            // 点击“添加”按钮
            let add_deadline = Instant::now() + Duration::from_secs(30);
            let (ax, ay) = loop {
                self.check_aborted_or_failed(session)?;
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &target,
                        &json!({ "action": "findAddButton" }),
                        &session.cancel,
                    )
                    .await
                {
                    if res.get("count").and_then(Value::as_u64) == Some(1)
                        && res.get("visible").and_then(Value::as_bool) == Some(true)
                    {
                        if let (Some(x), Some(y)) = (
                            res.get("x").and_then(Value::as_f64),
                            res.get("y").and_then(Value::as_f64),
                        ) {
                            break (x, y);
                        }
                    }
                }
                if Instant::now() >= add_deadline {
                    return Err(IcloudError::new(
                        "timeout",
                        "未找到新增邮箱按钮，请打开 iCloud 检查页面",
                    ));
                }
                sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
            };
            session
                .handle
                .client
                .click_at(sid, ax, ay, &session.cancel)
                .await
                .map_err(|_| IcloudError::new("service", "点击新增邮箱按钮失败"))?;

            // 等待创建表单就绪
            let form_deadline = Instant::now() + Duration::from_secs(30);
            loop {
                self.check_aborted_or_failed(session)?;
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &target,
                        &json!({ "action": "findCreateButton" }),
                        &session.cancel,
                    )
                    .await
                {
                    if res.get("visible").and_then(Value::as_bool) == Some(true) {
                        break;
                    }
                }
                if Instant::now() >= form_deadline {
                    return Err(IcloudError::new(
                        "timeout",
                        "新增邮箱表单未就绪，请打开 iCloud 检查页面",
                    ));
                }
                sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
            }

            // 等待候选邮箱生成
            let cand_deadline = Instant::now() + Duration::from_secs(30);
            let candidate = loop {
                self.check_aborted_or_failed(session)?;
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &target,
                        &json!({ "action": "readCandidate" }),
                        &session.cancel,
                    )
                    .await
                {
                    let count = res.get("count").and_then(Value::as_u64).unwrap_or(0);
                    if count > 1 {
                        return Err(IcloudError::new(
                            "format",
                            "出现多个候选邮箱控件，未提交创建",
                        ));
                    }
                    if count == 1 && res.get("visible").and_then(Value::as_bool) == Some(true) {
                        let email = res
                            .get("email")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if EMAIL_RE.is_match(&email) {
                            let duplicate = self
                                .state
                                .lock()
                                .ok()
                                .and_then(|st| {
                                    st.latest.as_ref().map(|l| {
                                        l.emails
                                            .iter()
                                            .any(|r| r.email.eq_ignore_ascii_case(&email))
                                    })
                                })
                                .unwrap_or(false);
                            if duplicate {
                                return Err(IcloudError::new(
                                    "format",
                                    "候选邮箱已在列表中，未重复提交",
                                ));
                            }
                            break email;
                        }
                    }
                }
                if Instant::now() >= cand_deadline {
                    return Err(IcloudError::new(
                        "timeout",
                        "等待候选邮箱生成超时，未提交创建",
                    ));
                }
                sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
            };

            // 按字段依次执行“滚动到当前字段 -> 读取坐标 -> 点击填写”，避免可滚动表单二次居中导致前一个字段坐标失效
            let label_field = self
                .eval_hme_target(
                    &session.handle,
                    &target,
                    &json!({ "action": "findFormFields", "field": "label" }),
                    &session.cancel,
                )
                .await?;
            let (Some(lx), Some(ly)) = (
                label_field.pointer("/label/x").and_then(Value::as_f64),
                label_field.pointer("/label/y").and_then(Value::as_f64),
            ) else {
                return Err(IcloudError::new(
                    "format",
                    "无法填写固定标签，未提交创建，请检查 iCloud 表单",
                ));
            };

            session
                .handle
                .client
                .click_at(sid, lx, ly, &session.cancel)
                .await
                .map_err(|_| IcloudError::new("format", "无法填写固定标签，未提交创建"))?;
            let _ = session
                .handle
                .client
                .select_all_and_delete(sid, &session.cancel)
                .await;
            session
                .handle
                .client
                .insert_text(sid, &config.label, &session.cancel)
                .await
                .map_err(|_| IcloudError::new("format", "无法填写固定标签，未提交创建"))?;

            let note_field = self
                .eval_hme_target(
                    &session.handle,
                    &target,
                    &json!({ "action": "findFormFields", "field": "note" }),
                    &session.cancel,
                )
                .await?;
            let (Some(nx), Some(ny)) = (
                note_field.pointer("/note/x").and_then(Value::as_f64),
                note_field.pointer("/note/y").and_then(Value::as_f64),
            ) else {
                return Err(IcloudError::new(
                    "format",
                    "无法填写固定备注，未提交创建，请检查 iCloud 表单",
                ));
            };

            session
                .handle
                .client
                .click_at(sid, nx, ny, &session.cancel)
                .await
                .map_err(|_| IcloudError::new("format", "无法填写固定备注，未提交创建"))?;
            let _ = session
                .handle
                .client
                .select_all_and_delete(sid, &session.cancel)
                .await;
            if !config.note.is_empty() {
                session
                    .handle
                    .client
                    .insert_text(sid, &config.note, &session.cancel)
                    .await
                    .map_err(|_| IcloudError::new("format", "无法填写固定备注，未提交创建"))?;
            }

            let values = self
                .eval_hme_target(
                    &session.handle,
                    &target,
                    &json!({ "action": "readFormValues" }),
                    &session.cancel,
                )
                .await?;
            let actual_label = values
                .get("labelValue")
                .and_then(Value::as_str)
                .unwrap_or("");
            let actual_note = values
                .get("noteValue")
                .and_then(Value::as_str)
                .unwrap_or("");
            if actual_label != config.label || actual_note != config.note {
                return Err(IcloudError::new(
                    "format",
                    "页面未完整保留固定标签或备注，未提交创建，请检查长度限制",
                ));
            }

            // 等待创建按钮可用
            let btn_deadline = Instant::now() + Duration::from_secs(5);
            let (sx, sy) = loop {
                self.check_aborted_or_failed(session)?;
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &target,
                        &json!({ "action": "findCreateButton" }),
                        &session.cancel,
                    )
                    .await
                {
                    if res.get("visible").and_then(Value::as_bool) == Some(true)
                        && res.get("enabled").and_then(Value::as_bool) == Some(true)
                    {
                        if let (Some(x), Some(y)) = (
                            res.get("x").and_then(Value::as_f64),
                            res.get("y").and_then(Value::as_f64),
                        ) {
                            break (x, y);
                        }
                    }
                }
                if Instant::now() >= btn_deadline {
                    return Err(IcloudError::new(
                        "timeout",
                        "创建按钮不可用，请检查标签配置",
                    ));
                }
                sleep_or_cancel(Duration::from_millis(150), &session.cancel).await?;
            };

            // 硬验收线：提交前先落盘 durable intent，落盘失败则回滚并终止提交
            if let Ok(mut st) = self.state.lock() {
                st.reserved_candidate = None;
                st.submitted_candidate = Some(candidate.clone());
            }
            if let Err(err) = before_submit(candidate.clone()) {
                if let Ok(mut st) = self.state.lock() {
                    st.submitted_candidate = None;
                }
                return Err(err);
            }

            session
                .handle
                .client
                .click_at(sid, sx, sy, &session.cancel)
                .await
                .map_err(|_| {
                    IcloudError::new("uncertain", "提交点击异常，请同步列表核对创建结果")
                })?;

            // 等待 reserve 响应确认或列表已出现候选地址
            let wait_deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < wait_deadline {
                self.check_aborted_or_failed(session)?;
                if let Ok(st) = self.state.lock() {
                    if st.reserved_candidate.as_deref() == Some(candidate.as_str()) {
                        return Ok(candidate);
                    }
                    if st.latest.as_ref().is_some_and(|l| {
                        l.emails
                            .iter()
                            .any(|r| r.email.eq_ignore_ascii_case(&candidate))
                    }) {
                        return Ok(candidate);
                    }
                }
                let missing_sid = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|mut st| st.missing_body_session.take());
                if let Some(bad_sid) = missing_sid {
                    self.arm_fetch_fallback(session, Some(&bad_sid)).await;
                    return Err(IcloudError::new(
                        "uncertain",
                        "未读取到创建响应体，将同步列表核对结果（不会重复提交）",
                    ));
                }
                sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
            }

            Err(IcloudError::new(
                "timeout",
                "未收到创建完成响应，请同步列表核对结果",
            ))
        })
    }

    fn delete<'a>(
        &'a self,
        row: IcloudEmailDto,
        before_delete: Box<dyn FnOnce() -> Result<(), IcloudError> + Send>,
    ) -> BoxFuture<'a, Result<(), IcloudError>> {
        Box::pin(async move {
            if let Ok(mut st) = self.state.lock() {
                st.failure = None;
            }
            let current_state = self.state.lock().ok().and_then(|st| {
                st.latest.as_ref().and_then(|l| {
                    l.emails
                        .iter()
                        .find(|item| item.id == row.id && item.email == row.email)
                        .map(|item| item.remote_state.clone())
                })
            });
            let Some(remote_state) =
                current_state.filter(|s| matches!(s.as_str(), "active" | "inactive"))
            else {
                return Err(IcloudError::new(
                    "format",
                    "待删除邮箱不在最新云端列表中，未提交操作",
                ));
            };

            let guard = self.session.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| IcloudError::new("service", "iCloud 浏览器未启动"))?;

            let target = self.open_management(session).await?;
            let sid = target.session_id();

            // 第一步：若为 active，先停用
            if remote_state == "active" {
                let (rx, ry) = wait_for_unique_email_row(
                    self,
                    session,
                    &target,
                    &row.email,
                    false,
                    "未找到唯一的待停用邮箱，未提交操作",
                )
                .await?;
                session
                    .handle
                    .client
                    .click_at(sid, rx, ry, &session.cancel)
                    .await
                    .map_err(|_| IcloudError::new("service", "点击待停用邮箱失败"))?;

                self.assert_detail_email(session, &target, &row.email)
                    .await?;

                let (dx, dy) = wait_for_detail_action(
                    self,
                    session,
                    &target,
                    "deactivate",
                    "未找到停用电子邮件地址按钮",
                )
                .await?;
                session
                    .handle
                    .client
                    .click_at(sid, dx, dy, &session.cancel)
                    .await
                    .map_err(|_| IcloudError::new("service", "点击停用按钮失败"))?;

                self.confirm_email_action(session, &target, &row, "deactivate", None)
                    .await?;
            }

            // 第二步：从停用列表定位 -> 核对详情 -> 永久删除
            let (ix, iy) = wait_for_unique_email_row(
                self,
                session,
                &target,
                &row.email,
                true,
                "停用列表中未找到此邮箱，已停止删除，请同步核对",
            )
            .await?;
            session
                .handle
                .client
                .click_at(sid, ix, iy, &session.cancel)
                .await
                .map_err(|_| IcloudError::new("service", "点击停用列表邮箱失败"))?;

            self.assert_detail_email(session, &target, &row.email)
                .await?;

            let (del_x, del_y) =
                wait_for_detail_action(self, session, &target, "delete", "未找到删除地址按钮")
                    .await?;
            session
                .handle
                .client
                .click_at(sid, del_x, del_y, &session.cancel)
                .await
                .map_err(|_| IcloudError::new("service", "点击删除按钮失败"))?;

            self.confirm_email_action(session, &target, &row, "delete", Some(before_delete))
                .await?;

            // 等待确认弹窗消失
            let alert_deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < alert_deadline {
                self.check_aborted_or_failed(session)?;
                if let Ok(res) = self
                    .eval_hme_target(
                        &session.handle,
                        &target,
                        &json!({ "action": "isAlertVisible" }),
                        &session.cancel,
                    )
                    .await
                {
                    if res.get("visible").and_then(Value::as_bool) == Some(false) {
                        if let Ok(mut st) = self.state.lock() {
                            if let Some(ref mut latest) = st.latest {
                                latest.emails.retain(|item| item.id != row.id);
                            }
                        }
                        return Ok(());
                    }
                }
                sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
            }
            Err(IcloudError::new(
                "timeout",
                "删除已提交，等待页面更新超时，请同步核对",
            ))
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), IcloudError>> {
        Box::pin(async move {
            self.closing.store(true, Ordering::SeqCst);
            let active = self.session.lock().await.take();
            if let Some(sess) = active {
                sess.cancel.cancel();
                sess.handle.barrier.arm_fetch_response_pattern(None);
                sess.header_seq_abort.abort();
                sess.exchange_abort.abort();
                sess.close_watch_abort.abort();
                if let Some(abort) = sess.fetch_paused_abort.into_inner() {
                    abort.abort();
                }
                for sid in sess.fetch_enabled_sessions.into_inner() {
                    let _ = sess
                        .handle
                        .client
                        .send(
                            "Fetch.disable",
                            json!({}),
                            Some(&sid),
                            Duration::from_secs(2),
                        )
                        .await;
                }
                drop(sess.collector);
                let run_id = sess.handle.run_id.clone();
                sess.handle.close("icloud-close").await;
                if let Some(run) = self.launcher.runs().get(&run_id) {
                    if run.state != "closed" {
                        return Err(IcloudError::new(
                            "close",
                            "iCloud 浏览器尚未完全关闭，请重试关闭",
                        ));
                    }
                }
            }
            Ok(())
        })
    }

    fn last_reserve_summary(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|st| st.last_reserve_summary.clone())
    }
}

/// 提取 `POST /hme/reserve` 的脱敏诊断摘要（仅用于日志/历史记录定位服务端响应，不改变协议判定边界）。
fn summarize_reserve_response(
    status: Option<u16>,
    body: Option<&Value>,
    expected_email: &str,
) -> String {
    let status_part = status
        .map(|s| s.to_string())
        .unwrap_or_else(|| "none".into());
    let Some(val) = body else {
        return format!("status={status_part} body=invalid_json");
    };
    let success_part = match val.get("success").and_then(Value::as_bool) {
        Some(true) => "true",
        Some(false) => "false",
        None => "missing",
    };
    let result_part = match val.get("result") {
        None => "result=absent".to_string(),
        Some(Value::Null) => "result=null".to_string(),
        Some(Value::Object(res_obj)) => {
            if let Some(Value::Object(hme_obj)) = res_obj.get("hme") {
                let id_ok = hme_obj
                    .get("anonymousId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let hme_state = match hme_obj.get("hme").and_then(Value::as_str).map(str::trim) {
                    Some(actual) if !actual.is_empty() => {
                        if actual.eq_ignore_ascii_case(expected_email.trim()) {
                            "match"
                        } else {
                            "mismatch"
                        }
                    }
                    _ => "missing",
                };
                format!(
                    "resultHme={hme_state} id={}",
                    if id_ok { "ok" } else { "missing" }
                )
            } else {
                let mut keys: Vec<&str> = res_obj.keys().map(String::as_str).collect();
                keys.sort_unstable();
                format!("resultKeys={}", keys.join(","))
            }
        }
        Some(_) => "result=other".to_string(),
    };
    format!("status={status_part} success={success_part} {result_part}")
}

fn reserve_matches_candidate(post_data: Option<&str>, candidate: Option<&str>) -> bool {
    let (Some(raw), Some(expected)) = (post_data, candidate) else {
        return false;
    };
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.get("hme").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|hme| hme.trim().eq_ignore_ascii_case(expected.trim()))
}

async fn wait_for_unique_email_row(
    browser: &CdpIcloudBrowser,
    session: &ActiveCdpSession,
    target: &HmeTarget,
    email: &str,
    inactive_only: bool,
    timeout_msg: &str,
) -> Result<(f64, f64), IcloudError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        browser.check_aborted_or_failed(session)?;
        if let Ok(res) = browser
            .eval_hme_target(
                &session.handle,
                target,
                &json!({
                    "action": "findEmailRow",
                    "email": email,
                    "inactiveOnly": inactive_only,
                }),
                &session.cancel,
            )
            .await
        {
            if res.get("count").and_then(Value::as_u64) == Some(1) {
                if let (Some(x), Some(y)) = (
                    res.get("x").and_then(Value::as_f64),
                    res.get("y").and_then(Value::as_f64),
                ) {
                    return Ok((x, y));
                }
            }
        }
        sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
    }
    Err(IcloudError::new("timeout", timeout_msg))
}

async fn wait_for_detail_action(
    browser: &CdpIcloudBrowser,
    session: &ActiveCdpSession,
    target: &HmeTarget,
    detail_action: &str,
    timeout_msg: &str,
) -> Result<(f64, f64), IcloudError> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        browser.check_aborted_or_failed(session)?;
        if let Ok(res) = browser
            .eval_hme_target(
                &session.handle,
                target,
                &json!({ "action": "findDetailAction", "detailAction": detail_action }),
                &session.cancel,
            )
            .await
        {
            if res.get("visible").and_then(Value::as_bool) == Some(true)
                && res.get("enabled").and_then(Value::as_bool) == Some(true)
            {
                if let (Some(x), Some(y)) = (
                    res.get("x").and_then(Value::as_f64),
                    res.get("y").and_then(Value::as_f64),
                ) {
                    return Ok((x, y));
                }
            }
        }
        sleep_or_cancel(Duration::from_millis(200), &session.cancel).await?;
    }
    Err(IcloudError::new("timeout", timeout_msg))
}

async fn sleep_or_cancel(
    duration: Duration,
    cancel: &CancellationToken,
) -> Result<(), IcloudError> {
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = cancel.cancelled() => Err(IcloudError::new("cancelled", "iCloud 操作已停止")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_state(submitted: Option<&str>) -> Mutex<BrowserRuntimeState> {
        Mutex::new(BrowserRuntimeState {
            latest: None,
            failure: None,
            submitted_candidate: submitted.map(ToString::to_string),
            reserved_candidate: None,
            last_reserve_summary: None,
            management_requested_at: None,
            missing_body_session: None,
            fetch_fallback_armed: false,
            sync_since: 0,
            request_seqs: HashMap::new(),
        })
    }

    #[test]
    fn default_icloud_home_url_uses_cn_domain() {
        assert_eq!(ICLOUD_HOME_URL, "https://www.icloud.com.cn/icloudplus/");
        assert_eq!(ICLOUD_HOME_URL_CN, "https://www.icloud.com.cn/icloudplus/");
        assert_eq!(ICLOUD_HOME_URL_GLOBAL, "https://www.icloud.com/icloudplus/");
        let def = IcloudEndpointConfig::default();
        assert_eq!(def.home_url, "https://www.icloud.com.cn/icloudplus/");
        assert_eq!(
            def.resolve_home_url("cn"),
            "https://www.icloud.com.cn/icloudplus/"
        );
        assert_eq!(
            def.resolve_home_url("global"),
            "https://www.icloud.com/icloudplus/"
        );
        assert_eq!(
            def.resolve_home_url("unknown"),
            "https://www.icloud.com.cn/icloudplus/"
        );

        // 测试环回覆盖不得被 site 切换破坏
        let loopback = IcloudEndpointConfig {
            home_url: "http://127.0.0.1:18080/icloudplus/".into(),
            allow_loopback_hme: true,
            profile_dir_override: None,
        };
        assert_eq!(
            loopback.resolve_home_url("global"),
            "http://127.0.0.1:18080/icloudplus/"
        );

        assert_eq!(
            detect_icloud_site_from_host("www.icloud.com.cn"),
            Some("cn")
        );
        assert_eq!(
            detect_icloud_site_from_host("www.icloud.com.cn."),
            Some("cn")
        );
        assert_eq!(
            detect_icloud_site_from_host("p203-maildomainws.icloud.com.cn"),
            Some("cn")
        );
        assert_eq!(
            detect_icloud_site_from_host("www.icloud.com"),
            Some("global")
        );
        assert_eq!(
            detect_icloud_site_from_host("www.icloud.com."),
            Some("global")
        );
        assert_eq!(
            detect_icloud_site_from_host("p203-maildomainws.icloud.com"),
            Some("global")
        );
        assert_eq!(detect_icloud_site_from_host("127.0.0.1"), None);
        assert_eq!(detect_icloud_site_from_host("evil-icloud.com"), None);
    }

    #[test]
    fn process_exchange_detects_global_and_cn_sites_from_hme_host() {
        let endpoints = IcloudEndpointConfig::default();
        let seq = AtomicU64::new(0);
        let captured = Arc::new(Mutex::new(Vec::<IcloudListSnapshot>::new()));
        let cap_cb = Arc::clone(&captured);
        let on_list: Arc<dyn Fn(IcloudListSnapshot) -> Result<(), IcloudError> + Send + Sync> =
            Arc::new(move |snap| {
                cap_cb.lock().unwrap().push(snap);
                Ok(())
            });
        let st = empty_state(None);
        let list_body = json!({
            "success": true,
            "result": {
                "hmeEmails": [{
                    "anonymousId": "id-1",
                    "hme": "u@icloud.com",
                    "label": "G",
                    "note": "",
                    "isActive": true,
                    "createTimestamp": 1_760_000_000_000i64
                }]
            }
        })
        .to_string();

        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-1".into(),
                request_id: "r-global".into(),
                url: "https://p203-maildomainws.icloud.com/v2/hme/list?dsid=1001".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(200),
                headers: HashMap::new(),
                body: Some(list_body.clone()),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st,
            &on_list,
            false,
        );
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-1".into(),
                request_id: "r-cn".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=1001".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(200),
                headers: HashMap::new(),
                body: Some(list_body),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st,
            &on_list,
            false,
        );
        let snaps = captured.lock().unwrap();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].detected_site.as_deref(), Some("global"));
        assert_eq!(snaps[1].detected_site.as_deref(), Some("cn"));
        // 同一 dsid 在国际版与中国大陆版之间应互相匹配等价指纹，同时拒绝其他 dsid
        assert_ne!(snaps[0].account_key, snaps[1].account_key);
        assert!(snaps[1].matches_account_key(&snaps[0].account_key));
        assert!(snaps[0].matches_account_key(&snaps[1].account_key));
        assert!(!snaps[1]
            .matches_account_key(&compute_account_key("p203-maildomainws.icloud.com", "9999")));
    }

    #[test]
    fn reserve_502_and_mismatched_post_never_clear_intent_and_missing_list_body_arms_fetch() {
        let endpoints = IcloudEndpointConfig::default();
        let seq = AtomicU64::new(0);
        let on_list: Arc<dyn Fn(IcloudListSnapshot) -> Result<(), IcloudError> + Send + Sync> =
            Arc::new(|_| Ok(()));

        // 1) HTTP 502 on matching reserve POST 绝不能标 creation_rejected
        let st = empty_state(Some("cand@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-oopif".into(),
                request_id: "r-1".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/reserve?dsid=123".into(),
                method: "POST".into(),
                post_data: Some(r#"{"hme":"cand@icloud.com","label":"G","note":""}"#.into()),
                status: Some(502),
                headers: HashMap::new(),
                body: Some(r#"{"success":false}"#.into()),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st,
            &on_list,
            false,
        );
        let err = st.lock().unwrap().failure.clone().unwrap();
        assert!(!err.creation_rejected, "5xx 响应绝不能清除 durable intent");

        // 2) HTTP 429 但 postData.hme 不匹配本次候选 -> 不得标 creation_rejected
        let st_mismatch = empty_state(Some("cand@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-oopif".into(),
                request_id: "r-2".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/reserve?dsid=123".into(),
                method: "POST".into(),
                post_data: Some(r#"{"hme":"other@icloud.com"}"#.into()),
                status: Some(429),
                headers: HashMap::new(),
                body: Some(r#"{"success":false}"#.into()),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st_mismatch,
            &on_list,
            false,
        );
        assert!(
            !st_mismatch
                .lock()
                .unwrap()
                .failure
                .clone()
                .unwrap()
                .creation_rejected
        );

        // 3) HTTP 200 success:true 但 postData.hme 不匹配 -> 不得归属给当前候选
        let st_mismatch_ok = empty_state(Some("cand@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-oopif".into(),
                request_id: "r-3".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/reserve?dsid=123".into(),
                method: "POST".into(),
                post_data: Some(r#"{"hme":"other@icloud.com"}"#.into()),
                status: Some(200),
                headers: HashMap::new(),
                body: Some(r#"{"success":true}"#.into()),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st_mismatch_ok,
            &on_list,
            false,
        );
        assert!(st_mismatch_ok.lock().unwrap().reserved_candidate.is_none());

        // 4) 明确匹配本次候选的 HTTP 200 -41015 才可标记 creation_rejected
        let st_41015 = empty_state(Some("cand@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-oopif".into(),
                request_id: "r-4".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/reserve?dsid=123".into(),
                method: "POST".into(),
                post_data: Some(r#"{"hme":"CAND@icloud.com"}"#.into()),
                status: Some(200),
                headers: HashMap::new(),
                body: Some(r#"{"success":false,"error":{"errorCode":"-41015"}}"#.into()),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st_41015,
            &on_list,
            false,
        );
        assert!(
            st_41015
                .lock()
                .unwrap()
                .failure
                .clone()
                .unwrap()
                .creation_rejected
        );

        // 5) 200 /hme/list 漏读响应体（body: None）不设 format 错误，而是记录发出会话并武装 Fetch 逃生阀
        let st_list = empty_state(None);
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-settings".into(),
                request_id: "r-5".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=123".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(200),
                headers: HashMap::new(),
                body: None,
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st_list,
            &on_list,
            false,
        );
        let g = st_list.lock().unwrap();
        assert!(g.failure.is_none());
        assert_eq!(g.missing_body_session.as_deref(), Some("s-settings"));
        assert!(g.fetch_fallback_armed);
        drop(g);

        // 6) HTTP 429 + Retry-After 在响应体断流（loading_failed）时仍须记录冷却；匹配 reserve 标 rejected，list 不标 rejected
        let mut h429 = HashMap::new();
        h429.insert("retry-after".into(), "7200".into());
        let st_429_abort = empty_state(Some("cand@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-oopif".into(),
                request_id: "r-6".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/reserve?dsid=123".into(),
                method: "POST".into(),
                post_data: Some(r#"{"hme":"cand@icloud.com"}"#.into()),
                status: Some(429),
                headers: h429.clone(),
                body: None,
                loading_failed: Some("net::ERR_INCOMPLETE_CHUNKED_ENCODING".into()),
            },
            &endpoints,
            &seq,
            &st_429_abort,
            &on_list,
            false,
        );
        let err_429 = st_429_abort.lock().unwrap().failure.clone().unwrap();
        assert_eq!(err_429.kind, "rate_limit");
        assert!(err_429.creation_rejected);
        assert!(err_429.retry_at.unwrap() >= now_ms() + 7_000_000);

        let st_list_429 = empty_state(Some("cand@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-oopif".into(),
                request_id: "r-7".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=123".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(429),
                headers: h429,
                body: None,
                loading_failed: Some("net::ERR_INCOMPLETE_CHUNKED_ENCODING".into()),
            },
            &endpoints,
            &seq,
            &st_list_429,
            &on_list,
            false,
        );
        let err_list_429 = st_list_429.lock().unwrap().failure.clone().unwrap();
        assert_eq!(err_list_429.kind, "rate_limit");
        assert!(!err_list_429.creation_rejected);
        assert!(err_list_429.retry_at.unwrap() >= now_ms() + 7_000_000);
    }

    #[test]
    fn list_response_header_order_drops_late_old_body_and_rejects_non_numeric_dsid() {
        let endpoints = IcloudEndpointConfig::default();
        let seq = AtomicU64::new(0);
        let st = empty_state(None);
        let accepted_labels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let labels_cb = Arc::clone(&accepted_labels);
        let on_list: Arc<dyn Fn(IcloudListSnapshot) -> Result<(), IcloudError> + Send + Sync> =
            Arc::new(move |snap| {
                labels_cb.lock().unwrap().push(snap.emails[0].label.clone());
                Ok(())
            });

        // 1) 非数字 dsid=undefined 必须按 format 拒收，绝不调用 on_list 绑定错误指纹
        let bad_dsid_body = json!({
            "success": true,
            "result": {
                "hmeEmails": [{
                    "anonymousId": "id-1",
                    "hme": "a@icloud.com",
                    "label": "BAD",
                    "note": "",
                    "isActive": true,
                    "createTimestamp": 1792600000000.0
                }]
            }
        })
        .to_string();
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-1".into(),
                request_id: "req-bad-dsid".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=undefined".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(200),
                headers: HashMap::new(),
                body: Some(bad_dsid_body),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st,
            &on_list,
            false,
        );
        assert!(accepted_labels.lock().unwrap().is_empty());
        assert_eq!(
            st.lock().unwrap().failure.as_ref().map(|e| e.kind.as_str()),
            Some("format")
        );
        st.lock().unwrap().failure = None;

        // 2) req-old 先收到响应头（seq 较小），req-new 后收到响应头（seq 较大）但先完成响应体；
        //    晚到的 req-old 响应体必须被丢弃，不能覆盖 req-new 的新快照
        let old_seq = CdpIcloudBrowser::assign_request_seq(&seq, &st, "s-1", "req-old");
        let new_seq = CdpIcloudBrowser::assign_request_seq(&seq, &st, "s-1", "req-new");
        assert!(old_seq < new_seq);

        let make_list_body = |label: &str| {
            json!({
                "success": true,
                "result": {
                    "hmeEmails": [{
                        "anonymousId": "id-1",
                        "hme": "a@icloud.com",
                        "label": label,
                        "note": "",
                        "isActive": true,
                        "createTimestamp": 1792600000000.0
                    }]
                }
            })
            .to_string()
        };

        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-1".into(),
                request_id: "req-new".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=98765".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(200),
                headers: HashMap::new(),
                body: Some(make_list_body("NEW")),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st,
            &on_list,
            false,
        );
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-1".into(),
                request_id: "req-old".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/list?dsid=98765".into(),
                method: "GET".into(),
                post_data: None,
                status: Some(200),
                headers: HashMap::new(),
                body: Some(make_list_body("OLD")),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st,
            &on_list,
            false,
        );

        assert_eq!(*accepted_labels.lock().unwrap(), vec!["NEW".to_string()]);
        assert_eq!(
            st.lock().unwrap().latest.as_ref().unwrap().emails[0].label,
            "NEW"
        );
    }

    #[test]
    fn reserve_response_records_sanitized_summary_without_changing_acceptance() {
        let endpoints = IcloudEndpointConfig::default();
        let seq = AtomicU64::new(0);
        let on_list: Arc<dyn Fn(IcloudListSnapshot) -> Result<(), IcloudError> + Send + Sync> =
            Arc::new(|_| Ok(()));

        let st_ok = empty_state(Some("ok@icloud.com"));
        CdpIcloudBrowser::process_exchange(
            &CapturedExchange {
                session_id: "s-1".into(),
                request_id: "r-ok".into(),
                url: "https://p203-maildomainws.icloud.com.cn/v2/hme/reserve?dsid=123".into(),
                method: "POST".into(),
                post_data: Some(r#"{"hme":"ok@icloud.com","label":"G","note":""}"#.into()),
                status: Some(200),
                headers: HashMap::new(),
                body: Some(
                    json!({
                        "success": true,
                        "result": {
                            "hme": {
                                "anonymousId": "anon-1",
                                "hme": "ok@icloud.com",
                                "isActive": true
                            }
                        }
                    })
                    .to_string(),
                ),
                loading_failed: None,
            },
            &endpoints,
            &seq,
            &st_ok,
            &on_list,
            false,
        );
        let g = st_ok.lock().unwrap();
        assert_eq!(g.reserved_candidate.as_deref(), Some("ok@icloud.com"));
        assert!(g.failure.is_none());
        let summary = g.last_reserve_summary.as_deref().unwrap_or("");
        assert!(summary.contains("resultHme=match"));
        assert!(summary.contains("id=ok"));

        assert_eq!(
            summarize_reserve_response(
                Some(200),
                Some(&json!({ "success": true, "result": null })),
                "a@icloud.com"
            ),
            "status=200 success=true result=null"
        );
    }
}
