//! ChatGPT 全自动重登状态机（对齐 `src/autoRelogin.js`）：
//! 邮箱 → 密码/一次性验证码切换 → IMAP 接码（复用 `SharedInboxRegistry`）/ TOTP 2FA → 会话核验。
//!
//! 关键安全与可靠性约束：
//! - 绝不绕过或对抗人机验证 / Cloudflare Turnstile / CAPTCHA，命中后立即中止并提示人工介入；
//! - 凭证校验前置在清理会话之前，缺少凭据绝不破坏现有 Cookie；
//! - 全链路（含跨页/跨域跳转与 IMAP 接码）响应 `CancellationToken`，取消后立即中止。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

use crate::browser::health::{
    check_session_on_automation, merge_status_observation, HealthCheckResult, HealthProbeOptions,
    SESSION_OK, SESSION_OUT, SESSION_REAUTH, SESSION_UNKNOWN,
};
use crate::browser::inspection::{
    should_backfill_plan, status_dto_from_account_view, InspectAccountContext,
};
use crate::browser::launcher::AccountLaunchRequest;
use crate::browser::page_scripts::{
    build_script_invocation, load_page_script, read_chatgpt_url, CHATGPT_RELOGIN_SCRIPT_NAME,
};
use crate::browser::promo::probe_promo_and_plan_on_automation;
use crate::browser::session_policy::clear_session_on_automation;
use crate::cdp::{CdpClient, CdpError, WaitUntil};
use crate::dto::{AccountCheckFailureDto, AccountCheckResultDto};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::mail::{
    generate_totp_now, normalize_email_address, totp_seconds_remaining, ImapConfig,
    PromoCheckOutcome, SharedInboxRegistry, WaitOtpRequest,
};
use crate::runtime::queue::{QueueExecutionContext, QueueStage};
use crate::storage::repository::AccountCredentials;

const CHATGPT_LOGIN_URL: &str = "https://chatgpt.com/auth/login";
const DEFAULT_RELOGIN_TIMEOUT: Duration = Duration::from_secs(300);

static RE_401_DETAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b401\b|token.*invalid|invalid.*token|session.*expired|unauthorized|重新登录")
        .unwrap()
});
static RE_401_OK_DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b401\b|重新登录").unwrap());
static RE_CHALLENGE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)challenges\.cloudflare\.com|/cdn-cgi/challenge|arkoselabs|funcaptcha|captcha")
        .unwrap()
});
static RE_CHALLENGE_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)verify you are human|just a moment|checking your browser|enable javascript and cookies to continue|cloudflare|确认您是真人|请完成安全验证|人机验证")
        .unwrap()
});
static RE_BLOCKED_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)account has been (?:suspended|deactivated|deleted|banned)|your account is (?:disabled|suspended|deactivated)|you do not have an account because it has been deleted|账号已被(?:封禁|停用|禁用|删除)")
        .unwrap()
});
static RE_SIGNUP_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)create your account|tell us about you|birthday|date of birth|创建(?:您的)?账号|填写个人信息|出生日期")
        .unwrap()
});
static RE_NETWORK_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)ERR_CONNECTION|ERR_PROXY|ERR_TIMED_OUT|ERR_NAME_NOT_RESOLVED|ERR_TUNNEL_CONNECTION_FAILED|ERR_SSL|this site can't be reached|无法访问此网站")
        .unwrap()
});
static RE_MFA_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)authenticator app|authentication app|two-factor|2-step|mfa|totp|身份验证器|两步验证|双重验证")
        .unwrap()
});
static RE_OTP_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)check your (?:email|inbox)|enter the code|verification code|one-time code|we sent (?:a|an) (?:code|email)|验证码|一次性代码|查看(?:您的)?邮箱")
        .unwrap()
});
static RE_WORKSPACE_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)select a workspace|choose a workspace|personal account|选择工作区").unwrap()
});
static RE_PASSWORD_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)incorrect email or password|invalid_auth_step|wrong email or password|密码.*错误",
    )
    .unwrap()
});
static RE_MFA_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:invalid|incorrect|wrong|expired).*(?:code|token|otp|passcode)|(?:code|token|otp|passcode)[^\n]{0,30}(?:invalid|incorrect|wrong|expired)|please try again|验证码.*(?:错误|无效|过期)|动态口令.*(?:错误|无效)",
    )
    .unwrap()
});

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReloginPageSignals {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub has_auth_input: bool,
    #[serde(default)]
    pub has_challenge_ui: bool,
    #[serde(default)]
    pub has_connecting_state: bool,
}

#[derive(Debug, Clone)]
pub struct AutoReloginOutcome {
    pub ok: bool,
    pub health: Option<HealthCheckResult>,
    pub detail: Option<String>,
    pub cancelled: bool,
    pub session_cleared: bool,
    pub storage_error: Option<CoreError>,
}

#[derive(Debug, Clone)]
pub struct AutoReloginConfig {
    pub home_url: String,
    pub login_url: String,
    pub timeout: Duration,
    pub force: bool,
    pub skip_initial_check: bool,
}

impl Default for AutoReloginConfig {
    fn default() -> Self {
        Self {
            home_url: "https://chatgpt.com/".into(),
            login_url: CHATGPT_LOGIN_URL.into(),
            timeout: DEFAULT_RELOGIN_TIMEOUT,
            force: false,
            skip_initial_check: false,
        }
    }
}

/// 判断巡检结果是否属于会话失效 / 401，需要自动重新登录（对齐 `src/autoRelogin.js:123-141`）。
pub fn should_attempt_auto_relogin(
    state: Option<&str>,
    last_check_state: Option<&str>,
    detail: Option<&str>,
    last_check_detail: Option<&str>,
    token_status: Option<&str>,
) -> bool {
    let effective = last_check_state.or(state);
    if matches!(effective, Some(SESSION_OUT | SESSION_REAUTH)) {
        return true;
    }
    let text = last_check_detail.or(detail).unwrap_or("");
    if effective == Some(SESSION_UNKNOWN) {
        return RE_401_DETAIL.is_match(text);
    }
    if effective == Some(SESSION_OK)
        && token_status == Some("unavailable")
        && RE_401_OK_DETAIL.is_match(text)
    {
        return true;
    }
    false
}

pub fn classify_human_challenge(signals: &ReloginPageSignals) -> Option<String> {
    if signals.has_challenge_ui
        || RE_CHALLENGE_URL.is_match(&signals.url)
        || RE_CHALLENGE_TEXT.is_match(&signals.title)
        || (!signals.has_auth_input && RE_CHALLENGE_TEXT.is_match(&signals.text))
    {
        return Some("触发人机验证/Cloudflare 挑战，请改用有头登录手动完成验证".into());
    }
    None
}

pub fn classify_blocked_account(signals: &ReloginPageSignals) -> Option<String> {
    if RE_BLOCKED_TEXT.is_match(&signals.text) {
        return Some("账号疑似被停用或封禁，已停止自动重登".into());
    }
    None
}

pub fn classify_signup_flow(signals: &ReloginPageSignals) -> Option<String> {
    if signals.url.contains("/auth/signup")
        || signals.url.contains("/create-account")
        || RE_SIGNUP_TEXT.is_match(&signals.text)
    {
        return Some("页面跳转至新账号注册流程（邮箱可能未注册），已中止自动重登".into());
    }
    None
}

pub fn classify_network_error(signals: &ReloginPageSignals) -> Option<String> {
    if signals.url.starts_with("chrome-error://")
        || RE_NETWORK_TEXT.is_match(&signals.title)
        || RE_NETWORK_TEXT.is_match(&signals.text)
    {
        return Some("代理或网络错误导致登录页加载失败，请检查代理节点".into());
    }
    None
}

async fn eval_relogin_script(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value, CdpError> {
    let script = load_page_script(data_dir, CHATGPT_RELOGIN_SCRIPT_NAME);
    let expr = build_script_invocation(&script, args);
    client
        .evaluate(session_id, &expr, false, Duration::from_secs(10), cancel)
        .await
}

async fn read_signals(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    cancel: &CancellationToken,
) -> Result<ReloginPageSignals, CdpError> {
    let val = eval_relogin_script(
        client,
        session_id,
        data_dir,
        &json!({ "action": "signals" }),
        cancel,
    )
    .await?;
    Ok(serde_json::from_value(val).unwrap_or_default())
}

async fn find_control(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    kind: &str,
    require_enabled: bool,
    cancel: &CancellationToken,
) -> Result<Value, CdpError> {
    eval_relogin_script(
        client,
        session_id,
        data_dir,
        &json!({
            "action": "findControl",
            "kind": kind,
            "requireEnabled": require_enabled,
        }),
        cancel,
    )
    .await
}

fn control_point(val: &Value) -> Option<(f64, f64)> {
    if val.get("found").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some((
        val.get("x").and_then(Value::as_f64)?,
        val.get("y").and_then(Value::as_f64)?,
    ))
}

async fn sleep_cancel_or_closed(
    duration: Duration,
    client: &CdpClient,
    cancel: &CancellationToken,
) -> Result<(), bool> {
    if cancel.is_cancelled() {
        return Err(true);
    }
    if !client.is_connected() {
        return Err(false);
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = cancel.cancelled() => Err(true),
        _ = client.wait_closed() => Err(false),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// 在已打开的自动化浏览器会话上执行自动重登状态机（可被 `accounts.inspect(autoRelogin: true)` 与 `accounts.relogin` 共用）。
#[allow(clippy::too_many_arguments)]
pub async fn auto_relogin_on_session(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    email: Option<&str>,
    credentials: &AccountCredentials,
    imap_config: Option<&ImapConfig>,
    inbox_registry: &SharedInboxRegistry,
    config: &AutoReloginConfig,
    cancel: &CancellationToken,
) -> AutoReloginOutcome {
    auto_relogin_on_session_with_hook(
        client,
        session_id,
        data_dir,
        email,
        credentials,
        imap_config,
        inbox_registry,
        config,
        None,
        cancel,
    )
    .await
}

/// 带“旧会话确认已清理”回调的自动重登状态机（供数据库侧立刻清除旧缓存 Token）。
#[allow(clippy::too_many_arguments)]
pub async fn auto_relogin_on_session_with_hook(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    email: Option<&str>,
    credentials: &AccountCredentials,
    imap_config: Option<&ImapConfig>,
    inbox_registry: &SharedInboxRegistry,
    config: &AutoReloginConfig,
    on_session_cleared: Option<&(dyn Fn() -> Result<(), CoreError> + Send + Sync)>,
    cancel: &CancellationToken,
) -> AutoReloginOutcome {
    if cancel.is_cancelled() {
        return cancelled_outcome(false);
    }

    // 1. 非强制模式下先检是否已在线
    if !config.force && !config.skip_initial_check {
        let pre = check_session_on_automation(
            client,
            session_id,
            data_dir,
            &HealthProbeOptions {
                capture_access_token: true,
                ..HealthProbeOptions::default()
            },
            cancel,
        )
        .await;
        if pre.state == SESSION_OK {
            return AutoReloginOutcome {
                ok: true,
                health: Some(pre),
                detail: None,
                cancelled: false,
                session_cleared: false,
                storage_error: None,
            };
        }
        // 非强制预检若首页已遇到人机验证，尚未确认原会话失效，直接返回人工处理，绝不清除原 Cookie 与本地令牌
        if let Ok(signals) = read_signals(client, session_id, data_dir, cancel).await {
            if let Some(msg) = classify_human_challenge(&signals) {
                return fail_outcome(msg, false);
            }
        }
    }

    // 2. 清理会话前先校验凭据完整性（缺失时绝不破坏现有 Cookie 与已缓存 Token）
    let normalized_email = email.map(normalize_email_address).unwrap_or_default();
    if normalized_email.is_empty() {
        return fail_outcome("账号未填写登录邮箱，无法自动重登", false);
    }
    let has_password = credentials
        .password
        .as_deref()
        .is_some_and(|p| !p.is_empty());
    let has_imap = imap_config.is_some_and(|cfg| {
        !cfg.host.trim().is_empty() && !cfg.user.trim().is_empty() && !cfg.password.is_empty()
    });
    if !has_password && !has_imap {
        return fail_outcome(
            "账号未配置登录密码且未配置共享接码邮箱，无法自动重登",
            false,
        );
    }

    // 3. 清理旧会话并严格核验结果：仅 Ok(true) 才允许继续并立即清除本地旧 Token（传播清除失败）
    match clear_session_on_automation(client, session_id, Some(&config.home_url), cancel).await {
        Ok(true) => {
            if let Some(cb) = on_session_cleared {
                if let Err(err) = cb() {
                    return AutoReloginOutcome {
                        ok: false,
                        health: None,
                        detail: Some(err.message.clone()),
                        cancelled: false,
                        session_cleared: true,
                        storage_error: Some(err),
                    };
                }
            }
        }
        Ok(false) => {
            return fail_outcome("未能完整清理旧登录态，已终止自动重登", false);
        }
        Err(err) => {
            return AutoReloginOutcome {
                ok: false,
                health: None,
                detail: Some(err.message),
                cancelled: cancel.is_cancelled(),
                session_cleared: false,
                storage_error: None,
            };
        }
    }
    let session_cleared = true;

    if let Err(err) = client
        .navigate_and_wait(
            session_id,
            &config.login_url,
            WaitUntil::DomContentLoaded,
            Duration::from_secs(45),
            cancel,
        )
        .await
    {
        return AutoReloginOutcome {
            ok: false,
            health: None,
            detail: Some(format!("打开登录页失败：{err}")),
            cancelled: matches!(err, CdpError::Cancelled) || cancel.is_cancelled(),
            session_cleared,
            storage_error: None,
        };
    }

    let deadline = Instant::now() + config.timeout;
    let mut email_attempts: u32 = 0;
    let mut password_tried = false;
    let mut password_submitted_at: Option<Instant> = None;
    let mut otp_attempts: u32 = 0;
    let mut otp_submitted_at: Option<Instant> = None;
    let mut mfa_attempts: u32 = 0;
    let mut mfa_submitted_at: Option<Instant> = None;
    let mut network_retried = false;
    let mut blank_since: Option<Instant> = None;
    let mut blank_reloaded = false;
    let mut email_stalled_since: Option<Instant> = None;
    let mut otp_after_ms = now_ms() - 15_000;
    let mut used_otp_codes: HashSet<String> = HashSet::new();
    let mut resent_once = false;

    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return cancelled_outcome(session_cleared);
        }
        if !client.is_connected() {
            return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
        }

        // 读取页面信号：浏览器断连或主会话已移除时立即收口释锁，仅对跨页导航瞬时错误退避重试
        let signals = match read_signals(client, session_id, data_dir, cancel).await {
            Ok(s) => s,
            Err(CdpError::Cancelled) => {
                return cancelled_outcome(session_cleared);
            }
            Err(err) => {
                if !client.is_connected() || err.is_missing_session() {
                    return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                }
                match sleep_cancel_or_closed(Duration::from_millis(400), client, cancel).await {
                    Ok(()) => continue,
                    Err(true) => return cancelled_outcome(session_cleared),
                    Err(false) => {
                        return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                    }
                }
            }
        };

        // 清理 Cookie 横幅
        if let Ok(cookie_btn) =
            find_control(client, session_id, data_dir, "cookieBanner", true, cancel).await
        {
            if let Some((x, y)) = control_point(&cookie_btn) {
                let _ = client.click_at(session_id, x, y, cancel).await;
            }
        }

        // 网络错误：最多刷新重试一次
        if let Some(net_err) = classify_network_error(&signals) {
            if !network_retried {
                network_retried = true;
                let _ = client
                    .reload_and_wait(
                        session_id,
                        WaitUntil::DomContentLoaded,
                        Duration::from_secs(30),
                        cancel,
                    )
                    .await;
                continue;
            }
            return fail_outcome(net_err, session_cleared);
        }

        // 硬阻断：人机验证 / 封禁 / 注册流（绝不绕过人机验证）
        if let Some(msg) = classify_human_challenge(&signals)
            .or_else(|| classify_blocked_account(&signals))
            .or_else(|| classify_signup_flow(&signals))
        {
            return fail_outcome(msg, session_cleared);
        }

        // 连接中状态：等待推进
        if signals.has_connecting_state {
            match sleep_cancel_or_closed(Duration::from_millis(600), client, cancel).await {
                Ok(()) => continue,
                Err(true) => return cancelled_outcome(session_cleared),
                Err(false) => {
                    return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                }
            }
        }

        // 若已经跳回主站且无登录输入框，核验会话是否已认证
        let is_on_home = signals.url.starts_with(&config.home_url)
            && !signals.url.contains("/auth/login")
            && !signals.has_auth_input;
        if is_on_home {
            email_stalled_since = None;
            password_submitted_at = None;
            otp_submitted_at = None;
            mfa_submitted_at = None;
            let probe = check_session_on_automation(
                client,
                session_id,
                data_dir,
                &HealthProbeOptions {
                    capture_access_token: true,
                    attempts: 2,
                    ..HealthProbeOptions::default()
                },
                cancel,
            )
            .await;
            if probe.state == SESSION_OK {
                return AutoReloginOutcome {
                    ok: true,
                    health: Some(probe),
                    detail: None,
                    cancelled: false,
                    session_cleared,
                    storage_error: None,
                };
            }
            // 在首页未登录，点登录按钮进入认证流
            if let Ok(login_btn) = find_control(
                client,
                session_id,
                data_dir,
                "landingLoginButton",
                true,
                cancel,
            )
            .await
            {
                if let Some((x, y)) = control_point(&login_btn) {
                    let _ = client.click_at(session_id, x, y, cancel).await;
                    let _ =
                        sleep_cancel_or_closed(Duration::from_millis(800), client, cancel).await;
                    continue;
                }
            }
        }

        // 工作区选择页
        if RE_WORKSPACE_TEXT.is_match(&signals.text) {
            email_stalled_since = None;
            password_submitted_at = None;
            otp_submitted_at = None;
            mfa_submitted_at = None;
            if let Ok(ws_btn) = find_control(
                client,
                session_id,
                data_dir,
                "workspaceButton",
                true,
                cancel,
            )
            .await
            {
                if let Some((x, y)) = control_point(&ws_btn) {
                    let _ = client.click_at(session_id, x, y, cancel).await;
                    let _ =
                        sleep_cancel_or_closed(Duration::from_millis(1_000), client, cancel).await;
                    continue;
                }
            }
        }

        // 密码步骤
        if let Ok(pw_ctrl) =
            find_control(client, session_id, data_dir, "passwordInput", true, cancel).await
        {
            if let Some((px, py)) = control_point(&pw_ctrl) {
                blank_since = None;
                email_stalled_since = None;
                otp_submitted_at = None;
                mfa_submitted_at = None;
                let has_password_error = RE_PASSWORD_ERROR.is_match(&signals.text);
                if let Some(submitted_at) = password_submitted_at {
                    // 密码已提交且无明确拒绝提示、未超 15 秒等待期：仅可取消等待跳转，不重提也不提前切 OTP 或判败
                    if !has_password_error && submitted_at.elapsed() < Duration::from_secs(15) {
                        match sleep_cancel_or_closed(Duration::from_millis(500), client, cancel)
                            .await
                        {
                            Ok(()) => continue,
                            Err(true) => return cancelled_outcome(session_cleared),
                            Err(false) => {
                                return fail_outcome(
                                    "浏览器窗口已关闭，自动重登已终止",
                                    session_cleared,
                                );
                            }
                        }
                    }
                    password_submitted_at = None;
                }
                if let Some(password) = credentials.password.as_deref().filter(|p| !p.is_empty()) {
                    if !password_tried && !has_password_error {
                        password_tried = true;
                        let _ = client.click_at(session_id, px, py, cancel).await;
                        let _ = client.select_all_and_delete(session_id, cancel).await;
                        let _ = client.insert_text(session_id, password, cancel).await;
                        otp_after_ms = now_ms() - 5_000;
                        password_submitted_at = Some(Instant::now());
                        if let Err(err) =
                            click_continue_or_enter(client, session_id, data_dir, cancel).await
                        {
                            if matches!(err, CdpError::Cancelled) || cancel.is_cancelled() {
                                return cancelled_outcome(session_cleared);
                            }
                            if !client.is_connected() || err.is_missing_session() {
                                return fail_outcome(
                                    "浏览器窗口已关闭，自动重登已终止",
                                    session_cleared,
                                );
                            }
                        }
                        match sleep_cancel_or_closed(Duration::from_millis(1_200), client, cancel)
                            .await
                        {
                            Ok(()) => continue,
                            Err(true) => return cancelled_outcome(session_cleared),
                            Err(false) => {
                                return fail_outcome(
                                    "浏览器窗口已关闭，自动重登已终止",
                                    session_cleared,
                                );
                            }
                        }
                    }
                }
                // 密码未配置或尝试失败 -> 尝试切换到一次性邮箱验证码
                if has_imap {
                    if let Ok(otc_btn) = find_control(
                        client,
                        session_id,
                        data_dir,
                        "oneTimeCodeButton",
                        true,
                        cancel,
                    )
                    .await
                    {
                        if let Some((ox, oy)) = control_point(&otc_btn) {
                            otp_after_ms = now_ms() - 5_000;
                            let _ = client.click_at(session_id, ox, oy, cancel).await;
                            let _ = sleep_cancel_or_closed(
                                Duration::from_millis(1_000),
                                client,
                                cancel,
                            )
                            .await;
                            continue;
                        }
                    }
                }
                return fail_outcome(
                    "密码登录未通过且无法切换至一次性邮箱验证码",
                    session_cleared,
                );
            }
        }

        // MFA / OTP 步骤：检测 6 格或单框验证码输入
        let otp_boxes = find_control(client, session_id, data_dir, "otpBoxes", true, cancel)
            .await
            .ok();
        let otp_single = find_control(client, session_id, data_dir, "otpSingleInput", true, cancel)
            .await
            .ok();
        let has_otp_ui = otp_boxes
            .as_ref()
            .and_then(|v| v.get("found").and_then(Value::as_bool))
            == Some(true)
            || otp_single.as_ref().and_then(control_point).is_some();

        if has_otp_ui {
            blank_since = None;
            email_stalled_since = None;
            password_submitted_at = None;
            let is_mfa = RE_MFA_TEXT.is_match(&signals.text)
                || signals.url.contains("/mfa")
                || (credentials.totp_secret.is_some() && !RE_OTP_TEXT.is_match(&signals.text));

            if is_mfa {
                otp_submitted_at = None;
                let Some(secret) = credentials
                    .totp_secret
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                else {
                    return fail_outcome(
                        "页面要求两步验证（TOTP），但账号未配置 TOTP 密钥",
                        session_cleared,
                    );
                };
                let has_mfa_error = RE_MFA_ERROR.is_match(&signals.text);
                if let Some(submitted_at) = mfa_submitted_at {
                    // TOTP 已提交且无明确拒绝提示、未超 15 秒等待期：仅可取消等待跳转，绝不重提或消耗尝试次数
                    if !has_mfa_error && submitted_at.elapsed() < Duration::from_secs(15) {
                        match sleep_cancel_or_closed(Duration::from_millis(500), client, cancel)
                            .await
                        {
                            Ok(()) => continue,
                            Err(true) => return cancelled_outcome(session_cleared),
                            Err(false) => {
                                return fail_outcome(
                                    "浏览器窗口已关闭，自动重登已终止",
                                    session_cleared,
                                );
                            }
                        }
                    }
                }
                if mfa_attempts >= 2 {
                    return fail_outcome(
                        "TOTP 动态口令验证多次失败，请检查密钥与系统时间",
                        session_cleared,
                    );
                }
                mfa_attempts += 1;
                let rem = totp_seconds_remaining(now_ms().max(0) as u64, 30);
                if rem <= 3 {
                    match sleep_cancel_or_closed(Duration::from_secs(rem + 1), client, cancel).await
                    {
                        Ok(()) => {}
                        Err(true) => return cancelled_outcome(session_cleared),
                        Err(false) => {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                    }
                }
                let code = match generate_totp_now(secret) {
                    Ok(c) => c,
                    Err(e) => {
                        return fail_outcome(
                            format!("生成 TOTP 验证码失败：{}", e.message),
                            session_cleared,
                        );
                    }
                };
                if let Err(err) = fill_otp_controls(
                    client,
                    session_id,
                    otp_boxes.as_ref(),
                    otp_single.as_ref(),
                    &code,
                    cancel,
                )
                .await
                {
                    if matches!(err, CdpError::Cancelled) || cancel.is_cancelled() {
                        return cancelled_outcome(session_cleared);
                    }
                    if !client.is_connected() || err.is_missing_session() {
                        return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                    }
                    return fail_outcome(format!("填写 TOTP 验证码失败：{err}"), session_cleared);
                }
                mfa_submitted_at = Some(Instant::now());
                let _ = click_continue_or_enter(client, session_id, data_dir, cancel).await;
                match sleep_cancel_or_closed(Duration::from_millis(1_500), client, cancel).await {
                    Ok(()) => continue,
                    Err(true) => return cancelled_outcome(session_cleared),
                    Err(false) => {
                        return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                    }
                }
            }

            // 邮箱一次性验证码步骤
            mfa_submitted_at = None;
            let has_otp_error = RE_MFA_ERROR.is_match(&signals.text);
            if let Some(submitted_at) = otp_submitted_at {
                // 邮箱验证码已提交且无明确拒绝提示、未超 15 秒等待期：仅可取消等待跳转，不重复进入 IMAP 收码
                if !has_otp_error && submitted_at.elapsed() < Duration::from_secs(15) {
                    match sleep_cancel_or_closed(Duration::from_millis(500), client, cancel).await {
                        Ok(()) => continue,
                        Err(true) => return cancelled_outcome(session_cleared),
                        Err(false) => {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                    }
                }
                otp_submitted_at = None;
            }
            if otp_attempts >= 3 {
                return fail_outcome("邮箱验证码验证多次失败", session_cleared);
            }
            let Some(imap_cfg) = imap_config else {
                return fail_outcome(
                    "登录需要邮箱验证码，但尚未配置共享接码邮箱（IMAP）",
                    session_cleared,
                );
            };
            let Some(coordinator) = inbox_registry.get_coordinator(imap_cfg) else {
                return fail_outcome("共享接码邮箱配置不完整", session_cleared);
            };

            let is_icloud = normalized_email.ends_with("@icloud.com")
                || normalized_email.ends_with("@me.com")
                || normalized_email.ends_with("@mac.com");
            let wait_timeout = Duration::from_secs(if is_icloud { 120 } else { 90 });

            let mut cdp_events = client.subscribe();
            let otp_cancel = cancel.child_token();
            let mut otp_fut = std::pin::pin!(coordinator.wait_for_otp(WaitOtpRequest {
                email: normalized_email.clone(),
                after_ms: otp_after_ms,
                exclude_codes: used_otp_codes.clone(),
                timeout: wait_timeout,
                settle: Duration::from_secs(2),
                cancel: Some(otp_cancel.clone()),
            }));
            let otp_res = tokio::select! {
                res = &mut otp_fut => res,
                _ = wait_session_closed(&mut cdp_events, client, session_id) => {
                    otp_cancel.cancel();
                    // 等待 wait_for_otp 清理当前 waiter 登记后再返回，保留共享邮箱中其他账号的等待者
                    let _ = otp_fut.await;
                    return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                }
            };

            match otp_res {
                Ok(code) => {
                    if !client.is_connected() {
                        return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                    }
                    otp_attempts += 1;
                    used_otp_codes.insert(code.clone());
                    if let Err(err) = fill_otp_controls(
                        client,
                        session_id,
                        otp_boxes.as_ref(),
                        otp_single.as_ref(),
                        &code,
                        cancel,
                    )
                    .await
                    {
                        if matches!(err, CdpError::Cancelled) || cancel.is_cancelled() {
                            return cancelled_outcome(session_cleared);
                        }
                        if !client.is_connected() || err.is_missing_session() {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                        return fail_outcome(format!("填写邮箱验证码失败：{err}"), session_cleared);
                    }
                    otp_submitted_at = Some(Instant::now());
                    if let Err(err) =
                        click_continue_or_enter(client, session_id, data_dir, cancel).await
                    {
                        if matches!(err, CdpError::Cancelled) || cancel.is_cancelled() {
                            return cancelled_outcome(session_cleared);
                        }
                        if !client.is_connected() || err.is_missing_session() {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                    }
                    match sleep_cancel_or_closed(Duration::from_millis(1_500), client, cancel).await
                    {
                        Ok(()) => continue,
                        Err(true) => return cancelled_outcome(session_cleared),
                        Err(false) => {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                    }
                }
                Err(err) => {
                    if cancel.is_cancelled() || err.code == codes::CANCELLED {
                        return cancelled_outcome(session_cleared);
                    }
                    if !client.is_connected() {
                        return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
                    }
                    if !resent_once {
                        if let Ok(resend_btn) =
                            find_control(client, session_id, data_dir, "resendButton", true, cancel)
                                .await
                        {
                            if let Some((rx, ry)) = control_point(&resend_btn) {
                                resent_once = true;
                                let _ = client.click_at(session_id, rx, ry, cancel).await;
                                match sleep_cancel_or_closed(
                                    Duration::from_millis(1_000),
                                    client,
                                    cancel,
                                )
                                .await
                                {
                                    Ok(()) => continue,
                                    Err(true) => return cancelled_outcome(session_cleared),
                                    Err(false) => {
                                        return fail_outcome(
                                            "浏览器窗口已关闭，自动重登已终止",
                                            session_cleared,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    return fail_outcome(
                        format!("等待邮箱验证码失败：{}", err.message),
                        session_cleared,
                    );
                }
            }
        }

        // 邮箱输入步骤
        if let Ok(email_ctrl) =
            find_control(client, session_id, data_dir, "emailInput", true, cancel).await
        {
            if let Some((ex, ey)) = control_point(&email_ctrl) {
                blank_since = None;
                otp_submitted_at = None;
                mfa_submitted_at = None;
                if let Some(stalled_at) = email_stalled_since {
                    // 邮箱已提交且尚未满 15 秒等待窗口：仅做可取消等待，绝不重复提交
                    if stalled_at.elapsed() < Duration::from_secs(15) {
                        match sleep_cancel_or_closed(Duration::from_millis(500), client, cancel)
                            .await
                        {
                            Ok(()) => continue,
                            Err(true) => return cancelled_outcome(session_cleared),
                            Err(false) => {
                                return fail_outcome(
                                    "浏览器窗口已关闭，自动重登已终止",
                                    session_cleared,
                                );
                            }
                        }
                    }
                    email_stalled_since = None;
                    if email_attempts >= 3 {
                        return fail_outcome(
                            "提交登录邮箱多次未跳转，请检查网络或手动登录",
                            session_cleared,
                        );
                    }
                    let _ = client
                        .reload_and_wait(
                            session_id,
                            WaitUntil::DomContentLoaded,
                            Duration::from_secs(30),
                            cancel,
                        )
                        .await;
                    continue;
                }
                if email_attempts >= 3 {
                    return fail_outcome(
                        "提交登录邮箱多次未跳转，请检查网络或手动登录",
                        session_cleared,
                    );
                }
                email_attempts += 1;
                let _ = client.click_at(session_id, ex, ey, cancel).await;
                let _ = client.select_all_and_delete(session_id, cancel).await;
                let _ = client
                    .insert_text(session_id, &normalized_email, cancel)
                    .await;
                let readback = eval_relogin_script(
                    client,
                    session_id,
                    data_dir,
                    &json!({ "action": "readEmailValue" }),
                    cancel,
                )
                .await
                .ok()
                .and_then(|v| {
                    v.get("value")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .unwrap_or_default();
                if readback.trim().eq_ignore_ascii_case(&normalized_email) {
                    otp_after_ms = now_ms() - 5_000;
                    email_stalled_since = Some(Instant::now());
                    if let Err(err) =
                        click_continue_or_enter(client, session_id, data_dir, cancel).await
                    {
                        if matches!(err, CdpError::Cancelled) || cancel.is_cancelled() {
                            return cancelled_outcome(session_cleared);
                        }
                        if !client.is_connected() || err.is_missing_session() {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                    }
                    match sleep_cancel_or_closed(Duration::from_millis(1_500), client, cancel).await
                    {
                        Ok(()) => continue,
                        Err(true) => return cancelled_outcome(session_cleared),
                        Err(false) => {
                            return fail_outcome(
                                "浏览器窗口已关闭，自动重登已终止",
                                session_cleared,
                            );
                        }
                    }
                }
                continue;
            }
        }

        // 空白外壳页退避与单次刷新恢复
        if signals.text.trim().is_empty() && !signals.has_auth_input {
            let started = blank_since.get_or_insert_with(Instant::now);
            if started.elapsed() >= Duration::from_secs(12) && !blank_reloaded {
                blank_reloaded = true;
                let _ = client
                    .reload_and_wait(
                        session_id,
                        WaitUntil::DomContentLoaded,
                        Duration::from_secs(30),
                        cancel,
                    )
                    .await;
            } else if started.elapsed() >= Duration::from_secs(30) {
                return fail_outcome("登录页长时间空白未能渲染，请检查代理节点", session_cleared);
            }
        } else {
            blank_since = None;
        }

        match sleep_cancel_or_closed(Duration::from_millis(500), client, cancel).await {
            Ok(()) => {}
            Err(true) => return cancelled_outcome(session_cleared),
            Err(false) => {
                return fail_outcome("浏览器窗口已关闭，自动重登已终止", session_cleared);
            }
        }
    }

    fail_outcome("自动重登超时", session_cleared)
}

/// 监听整个 CDP 连接关闭或当前登录页 `session_id` 分离（如仅关闭登录标签而保留其他空白标签）。
async fn wait_session_closed(
    cdp_events: &mut tokio::sync::broadcast::Receiver<crate::cdp::CdpEvent>,
    client: &CdpClient,
    session_id: &str,
) {
    if !client.is_connected() {
        return;
    }
    if let Err(err) = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "1", "returnByValue": true }),
            Some(session_id),
            Duration::from_secs(2),
        )
        .await
    {
        if !client.is_connected() || err.is_missing_session() {
            return;
        }
    }
    loop {
        tokio::select! {
            _ = client.wait_closed() => return,
            evt = cdp_events.recv() => {
                match evt {
                    Ok(e)
                        if e.method == "Target.detachedFromTarget"
                            && e.params.get("sessionId").and_then(Value::as_str)
                                == Some(session_id) =>
                    {
                        return;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Err(err) = client
                            .send(
                                "Runtime.evaluate",
                                json!({ "expression": "1", "returnByValue": true }),
                                Some(session_id),
                                Duration::from_secs(2),
                            )
                            .await
                        {
                            if !client.is_connected() || err.is_missing_session() {
                                return;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

fn fail_outcome(detail: impl Into<String>, session_cleared: bool) -> AutoReloginOutcome {
    AutoReloginOutcome {
        ok: false,
        health: None,
        detail: Some(detail.into()),
        cancelled: false,
        session_cleared,
        storage_error: None,
    }
}

fn cancelled_outcome(session_cleared: bool) -> AutoReloginOutcome {
    AutoReloginOutcome {
        ok: false,
        health: None,
        detail: Some("自动重登已取消".into()),
        cancelled: true,
        session_cleared,
        storage_error: None,
    }
}

async fn click_continue_or_enter(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    cancel: &CancellationToken,
) -> Result<(), CdpError> {
    if let Ok(btn) =
        find_control(client, session_id, data_dir, "continueButton", true, cancel).await
    {
        if let Some((bx, by)) = control_point(&btn) {
            return client.click_at(session_id, bx, by, cancel).await;
        }
    }
    client
        .press_key(session_id, "Enter", "Enter", 13, 0, Some("\r"), cancel)
        .await
}

async fn fill_otp_controls(
    client: &CdpClient,
    session_id: &str,
    otp_boxes: Option<&Value>,
    otp_single: Option<&Value>,
    code: &str,
    cancel: &CancellationToken,
) -> Result<(), CdpError> {
    if let Some(boxes_val) = otp_boxes {
        if boxes_val.get("found").and_then(Value::as_bool) == Some(true) {
            if let Some(arr) = boxes_val.get("boxes").and_then(Value::as_array) {
                for (ch, box_val) in code.chars().zip(arr.iter()) {
                    if let (Some(x), Some(y)) = (
                        box_val.get("x").and_then(Value::as_f64),
                        box_val.get("y").and_then(Value::as_f64),
                    ) {
                        client.click_at(session_id, x, y, cancel).await?;
                        client
                            .insert_text(session_id, &ch.to_string(), cancel)
                            .await?;
                    }
                }
                return Ok(());
            }
        }
    }
    if let Some(single) = otp_single {
        if let Some((x, y)) = control_point(single) {
            client.click_at(session_id, x, y, cancel).await?;
            client.select_all_and_delete(session_id, cancel).await?;
            client.insert_text(session_id, code, cancel).await?;
        }
    }
    Ok(())
}

/// 批量自动重登入口（供 `accounts.relogin`）。
#[allow(clippy::too_many_arguments)]
pub async fn relogin_accounts_batch<FProgress>(
    ctx: &InspectAccountContext<'_>,
    ids: &[String],
    proxy_id_override: Option<&str>,
    force: bool,
    headless_override: Option<bool>,
    operation_id: Option<String>,
    cancel: &CancellationToken,
    on_progress: FProgress,
) -> Result<AccountCheckResultDto, CoreError>
where
    FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
{
    let trimmed_override = proxy_id_override.map(str::trim).filter(|s| !s.is_empty());
    match trimmed_override {
        Some(pid) => {
            ctx.proxies
                .with_plan_proxy(pid, Some(cancel), |proxy_url| {
                    relogin_accounts_loop(
                        ctx,
                        ids,
                        Some(proxy_url),
                        force,
                        headless_override,
                        operation_id,
                        cancel,
                        on_progress,
                    )
                })
                .await
        }
        None => {
            relogin_accounts_loop(
                ctx,
                ids,
                None,
                force,
                headless_override,
                operation_id,
                cancel,
                on_progress,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn relogin_accounts_loop<FProgress>(
    ctx: &InspectAccountContext<'_>,
    ids: &[String],
    override_proxy_url: Option<String>,
    force: bool,
    headless_override: Option<bool>,
    operation_id: Option<String>,
    cancel: &CancellationToken,
    on_progress: FProgress,
) -> Result<AccountCheckResultDto, CoreError>
where
    FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
{
    let total = ids.len() as u32;
    let mut done = 0u32;
    let mut success_ids = Vec::new();
    let mut promo_results = BTreeMap::new();
    let mut failures = Vec::new();

    for id in ids {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
        }

        let single_res = relogin_single_account(
            ctx,
            id,
            override_proxy_url.clone(),
            force,
            headless_override,
            operation_id.clone(),
            cancel,
        )
        .await;

        done += 1;
        match single_res {
            Ok((Some(elig), None)) => {
                success_ids.push(id.clone());
                promo_results.insert(id.clone(), elig);
            }
            Ok((None, None)) => {
                success_ids.push(id.clone());
            }
            Ok((_, Some(fail_detail))) => {
                failures.push(AccountCheckFailureDto {
                    id: id.clone(),
                    detail: fail_detail,
                });
            }
            Err(err) => {
                if err.code == codes::CANCELLED {
                    return Err(err);
                }
                failures.push(AccountCheckFailureDto {
                    id: id.clone(),
                    detail: err.message,
                });
            }
        }
        on_progress(done, total, success_ids.len() as u32, failures.len() as u32);
    }

    Ok(AccountCheckResultDto {
        total,
        succeeded: success_ids.len() as u32,
        success_ids,
        promo_results,
        failures,
    })
}

/// 统一后台队列调用的单账号自动重登入口（支持外部持锁、Chrome 槽与分阶段上报）。
#[allow(clippy::too_many_arguments)]
pub async fn relogin_single_account_with_queue(
    ctx: &InspectAccountContext<'_>,
    account_id: &str,
    proxy_id_override: Option<&str>,
    force: bool,
    headless_override: Option<bool>,
    operation_id: Option<String>,
    queue_ctx: Option<&QueueExecutionContext>,
    cancel: &CancellationToken,
) -> Result<(Option<String>, Option<String>), CoreError> {
    let trimmed_override = proxy_id_override.map(str::trim).filter(|s| !s.is_empty());
    match trimmed_override {
        Some(pid) => {
            ctx.proxies
                .with_plan_proxy(pid, Some(cancel), |proxy_url| {
                    relogin_single_account_inner(
                        ctx,
                        account_id,
                        Some(proxy_url),
                        force,
                        headless_override,
                        operation_id,
                        queue_ctx,
                        cancel,
                    )
                })
                .await
        }
        None => {
            relogin_single_account_inner(
                ctx,
                account_id,
                None,
                force,
                headless_override,
                operation_id,
                queue_ctx,
                cancel,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn relogin_single_account(
    ctx: &InspectAccountContext<'_>,
    account_id: &str,
    override_proxy_url: Option<String>,
    force: bool,
    headless_override: Option<bool>,
    operation_id: Option<String>,
    cancel: &CancellationToken,
) -> Result<(Option<String>, Option<String>), CoreError> {
    relogin_single_account_inner(
        ctx,
        account_id,
        override_proxy_url,
        force,
        headless_override,
        operation_id,
        None,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn relogin_single_account_inner(
    ctx: &InspectAccountContext<'_>,
    account_id: &str,
    override_proxy_url: Option<String>,
    force: bool,
    headless_override: Option<bool>,
    operation_id: Option<String>,
    queue_ctx: Option<&QueueExecutionContext>,
    cancel: &CancellationToken,
) -> Result<(Option<String>, Option<String>), CoreError> {
    let (account, credentials, imap_config, effective_headless, promo_check_enabled) = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        let account = repo
            .get_account(account_id, ctx.sealing)?
            .ok_or_else(|| CoreError::not_found("账号不存在"))?;
        let creds = repo.read_account_credentials(ctx.sealing, account_id)?;
        let imap = repo.get_imap_secret_config(ctx.sealing)?;
        let mail_settings = repo.get_mail_settings(ctx.sealing)?;
        let app_settings = repo.get_settings()?;
        let headless = headless_override
            .or(mail_settings.relogin_headless)
            .unwrap_or(app_settings.headless);
        (
            account,
            creds,
            imap,
            headless,
            app_settings.promo_check_enabled,
        )
    };

    let _lock_guard = if queue_ctx.is_some() {
        None
    } else {
        match ctx.locks.try_acquire(account_id) {
            Ok(g) => Some(g),
            Err(err) => return Ok((None, Some(err.message))),
        }
    };

    let pre_acquired_slot = if let Some(qctx) = queue_ctx {
        qctx.set_stage(QueueStage::WaitingChrome, Some("等待 Chrome 槽".into()));
        let slot = qctx
            .slots
            .acquire_chrome_slot(!effective_headless, cancel, Some(account_id.to_string()))
            .await?;
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
        }
        qctx.revalidate()?;
        qctx.set_stage(QueueStage::Launching, Some("正在启动 Chrome".into()));
        Some(slot)
    } else {
        None
    };

    let effective_source = queue_ctx
        .map(|q| q.effective_source().as_str().to_string())
        .unwrap_or_else(|| "manual".into());

    let (_, spec) = ctx
        .launcher
        .prepare_account_spec(
            AccountLaunchRequest {
                account_id,
                headless: effective_headless,
                purpose: "status-check",
                effective_source: Some(effective_source),
                operation_id,
                override_proxy_url,
                proxy_bypass: Vec::new(),
            },
            cancel,
        )
        .await?;

    let handle = match ctx
        .launcher
        .launch_automation_with_slot(spec, pre_acquired_slot, cancel)
        .await
    {
        Ok(h) => h,
        Err((err, close_reason)) => {
            if cancel.is_cancelled()
                || matches!(
                    close_reason.as_deref(),
                    Some("user-requested" | "app-shutdown" | "relogin-cancelled")
                )
            {
                return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
            }
            return Err(err);
        }
    };
    if let Some(qctx) = queue_ctx {
        qctx.attach_browser_run(&handle.run_id);
        qctx.set_stage(QueueStage::Running, Some("正在自动重登".into()));
    }
    let home_url = read_chatgpt_url(ctx.data_dir, ctx.resource_root);

    let (relogin_outcome, promo_eval) = async {
        if !force {
            let _ = handle
                .client
                .navigate_and_wait(
                    &handle.primary_session_id,
                    &home_url,
                    WaitUntil::DomContentLoaded,
                    Duration::from_secs(30),
                    cancel,
                )
                .await;
        }
        let on_cleared = || -> Result<(), CoreError> {
            let cleared_view = {
                let repo = ctx
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.clear_access_token(account_id)?;
                repo.get_account(account_id, ctx.sealing)?
            };
            if let Some(mut view) = cleared_view {
                view.page_open = ctx.open_pages.is_page_open(account_id);
                let dto = status_dto_from_account_view(&view, false, None, None);
                if let Ok(payload) = serde_json::to_value(&dto) {
                    let _ = ctx
                        .events_tx
                        .send(CoreEvent::new("accountStatus.changed", payload));
                }
                if let Ok(payload) = serde_json::to_value(&view) {
                    let _ = ctx
                        .events_tx
                        .send(CoreEvent::new("account.changed", payload));
                }
            }
            Ok(())
        };
        let outcome = auto_relogin_on_session_with_hook(
            &handle.client,
            &handle.primary_session_id,
            ctx.data_dir,
            account.email.as_deref(),
            &credentials,
            imap_config.as_ref(),
            ctx.inbox_registry,
            &AutoReloginConfig {
                home_url: home_url.clone(),
                login_url: CHATGPT_LOGIN_URL.into(),
                timeout: DEFAULT_RELOGIN_TIMEOUT,
                force,
                skip_initial_check: force,
            },
            Some(&on_cleared),
            cancel,
        )
        .await;

        let promo = if outcome.ok {
            Some(
                probe_promo_and_plan_on_automation(
                    &handle.client,
                    &handle.primary_session_id,
                    ctx.data_dir,
                    promo_check_enabled,
                    cancel,
                )
                .await,
            )
        } else {
            None
        };
        (outcome, promo)
    }
    .await;

    let close_tag = if cancel.is_cancelled() || relogin_outcome.cancelled {
        "relogin-cancelled"
    } else {
        "relogin-complete"
    };
    handle.close(close_tag).await;

    if relogin_outcome.cancelled || cancel.is_cancelled() {
        return Err(CoreError::new(codes::CANCELLED, "自动重登已取消", false));
    }
    if let Some(err) = relogin_outcome.storage_error {
        return Err(err);
    }

    if let Some(ref health) = relogin_outcome.health {
        let mut token_status_val: Option<String> = None;
        let mut token_failure: Option<String> = None;
        let mut updated_view = {
            let repo = ctx
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            if health.state == SESSION_OK {
                let _ = repo.update_account_profile_identity(
                    account_id,
                    health.email.as_deref(),
                    health.name.as_deref(),
                );
            }
            let prev = repo.get_account_status(account_id)?;
            let unconfirmed_promo =
                (promo_check_enabled && health.state != SESSION_OK).then(|| PromoCheckOutcome {
                    ok: false,
                    eligibility: None,
                    detail: Some("账号会话未确认，本次未检查优惠资格".into()),
                });
            let promo_outcome = promo_eval
                .as_ref()
                .and_then(|e| e.promo.as_ref())
                .or(unconfirmed_promo.as_ref());
            let next = merge_status_observation(
                prev.as_ref(),
                &health.state,
                health.email.as_deref(),
                health.detail.as_deref(),
                promo_outcome,
                None,
            );
            repo.save_account_status(account_id, &next)?;

            if health.state == SESSION_OK {
                if let (Some(email), Some(token)) =
                    (health.email.as_deref(), health.access_token.as_deref())
                {
                    match repo.save_access_token_for_email(ctx.sealing, account_id, email, token) {
                        Ok(Some(sealed)) => {
                            token_status_val = Some("saved".into());
                            if let Some(ref pe) = promo_eval {
                                if let Some(ref plan_type) = pe.plan_type {
                                    if should_backfill_plan(
                                        email,
                                        token,
                                        pe.email.as_deref(),
                                        pe.account_id.as_deref(),
                                    ) {
                                        let _ = repo.save_plan(
                                            account_id,
                                            &sealed,
                                            Some(plan_type),
                                            None,
                                        );
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            token_status_val = Some("unavailable".into());
                            token_failure = Some("未获取到 accessToken".into());
                        }
                        Err(err) => {
                            token_status_val = Some("failed".into());
                            token_failure = Some(format!("保存 accessToken 失败：{}", err.message));
                        }
                    }
                }
            }
            repo.get_account(account_id, ctx.sealing)?
                .ok_or_else(|| CoreError::not_found("账号不存在"))?
        };

        updated_view.page_open = ctx.open_pages.is_page_open(account_id);
        let mut dto = status_dto_from_account_view(&updated_view, false, None, None);
        if token_status_val.is_some() {
            dto.token_status = token_status_val;
        }
        if let Ok(payload) = serde_json::to_value(&dto) {
            let _ = ctx
                .events_tx
                .send(CoreEvent::new("accountStatus.changed", payload));
        }
        if let Ok(payload) = serde_json::to_value(&updated_view) {
            let _ = ctx
                .events_tx
                .send(CoreEvent::new("account.changed", payload));
        }

        if let Some(err_detail) = token_failure {
            return Ok((updated_view.promo_eligibility, Some(err_detail)));
        }
        if relogin_outcome.ok {
            return Ok((updated_view.promo_eligibility, None));
        }
    } else if relogin_outcome.session_cleared {
        // 已清会话但中途受阻（如人机验证）无新 health：同步推送清除旧 Token 后的账号视图
        if let Ok(repo) = ctx.repo.lock() {
            if let Ok(Some(mut view)) = repo.get_account(account_id, ctx.sealing) {
                view.page_open = ctx.open_pages.is_page_open(account_id);
                let dto = status_dto_from_account_view(&view, false, None, None);
                if let Ok(payload) = serde_json::to_value(&dto) {
                    let _ = ctx
                        .events_tx
                        .send(CoreEvent::new("accountStatus.changed", payload));
                }
                if let Ok(payload) = serde_json::to_value(&view) {
                    let _ = ctx
                        .events_tx
                        .send(CoreEvent::new("account.changed", payload));
                }
            }
        }
    }

    Ok((
        None,
        Some(
            relogin_outcome
                .detail
                .unwrap_or_else(|| "自动重登失败".into()),
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifiers_detect_challenge_blocked_signup_and_relogin_trigger() {
        assert!(should_attempt_auto_relogin(
            Some(SESSION_OUT),
            None,
            None,
            None,
            None
        ));
        assert!(should_attempt_auto_relogin(
            Some(SESSION_REAUTH),
            None,
            None,
            None,
            None
        ));
        assert!(should_attempt_auto_relogin(
            Some(SESSION_UNKNOWN),
            Some(SESSION_UNKNOWN),
            None,
            Some("鉴权接口返回 401"),
            None
        ));
        assert!(!should_attempt_auto_relogin(
            Some(SESSION_OK),
            Some(SESSION_OK),
            None,
            None,
            Some("saved")
        ));

        let cf = ReloginPageSignals {
            url: "https://auth.openai.com/log-in".into(),
            title: "Just a moment...".into(),
            text: "Verify you are human".into(),
            has_auth_input: false,
            has_challenge_ui: true,
            has_connecting_state: false,
        };
        assert!(classify_human_challenge(&cf).is_some());

        let blocked = ReloginPageSignals {
            text: "Your account has been suspended.".into(),
            ..Default::default()
        };
        assert!(classify_blocked_account(&blocked).is_some());

        let signup = ReloginPageSignals {
            url: "https://auth.openai.com/auth/signup".into(),
            ..Default::default()
        };
        assert!(classify_signup_flow(&signup).is_some());

        let net = ReloginPageSignals {
            url: "chrome-error://chromewebdata/".into(),
            ..Default::default()
        };
        assert!(classify_network_error(&net).is_some());

        // 常驻重发按钮文案绝不能误判为验证码被拒
        assert!(!RE_MFA_ERROR.is_match("Check your email. Request a new code"));
        assert!(RE_MFA_ERROR.is_match("The code you entered is incorrect"));
        assert!(RE_MFA_ERROR.is_match("Invalid verification code"));
        assert!(RE_MFA_ERROR.is_match("验证码无效，请重试"));
    }
}
