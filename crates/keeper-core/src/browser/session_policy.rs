//! ChatGPT 会话清理与登录前置策略（对齐 `src/health.js:clearSession` 与 `src/sessionPolicy.js`）。

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use url::Url;

use crate::browser::health::{
    check_session_on_automation, HealthCheckResult, HealthProbeOptions, SESSION_OK,
};
use crate::cdp::{CdpClient, WaitUntil};
use crate::error::CoreError;

const AUTH_ORIGINS: &[&str] = &[
    "https://chatgpt.com",
    "https://auth.openai.com",
    "https://auth0.openai.com",
    "https://chat.openai.com",
];

pub const CODE_SESSION_CLEAR_FAILED: &str = "SESSION_CLEAR_FAILED";
pub const CODE_SESSION_CLEAR_STILL_AUTHENTICATED: &str = "SESSION_CLEAR_STILL_AUTHENTICATED";

pub fn should_clear_session_before_login(force: bool) -> bool {
    force
}

/// 彻底清理 ChatGPT 与 OpenAI 鉴权域的 Cookie 与浏览器存储，并核验 Cookie 清空（零静默放行）。
pub async fn clear_session_on_automation(
    client: &CdpClient,
    session_id: &str,
    target_url: Option<&str>,
    cancel: &CancellationToken,
) -> Result<bool, CoreError> {
    let mut origins: HashSet<String> = AUTH_ORIGINS.iter().map(|s| (*s).to_string()).collect();
    if let Some(raw) = target_url {
        if let Ok(parsed) = Url::parse(raw) {
            if matches!(parsed.scheme(), "http" | "https") {
                origins.insert(parsed.origin().ascii_serialization());
            }
        }
    }
    if let Ok(current) = client.current_url(session_id, cancel).await {
        if let Ok(parsed) = Url::parse(&current) {
            if matches!(parsed.scheme(), "http" | "https") {
                let origin = parsed.origin().ascii_serialization();
                if origins.contains(&origin) {
                    let _ = client
                        .evaluate(
                            session_id,
                            "(() => { try { localStorage.clear(); } catch {} try { sessionStorage.clear(); } catch {} })()",
                            false,
                            Duration::from_secs(3),
                            cancel,
                        )
                        .await;
                }
                origins.insert(origin);
            }
        }
    }

    let mut all_ok = true;
    for origin in &origins {
        if cancel.is_cancelled() {
            return Err(CoreError::new(
                crate::error::codes::CANCELLED,
                "操作已取消",
                false,
            ));
        }
        if client
            .clear_data_for_origin(session_id, origin, cancel)
            .await
            .is_err()
        {
            all_ok = false;
        }
    }

    if client
        .clear_browser_cookies(session_id, cancel)
        .await
        .is_err()
    {
        all_ok = false;
    }

    match client.get_all_cookies(session_id, cancel).await {
        Ok(cookies) => {
            if !cookies.is_empty() {
                all_ok = false;
            }
        }
        Err(_) => {
            all_ok = false;
        }
    }

    let _ = client
        .navigate_and_wait(
            session_id,
            "about:blank",
            WaitUntil::DomContentLoaded,
            Duration::from_secs(10),
            cancel,
        )
        .await;

    Ok(all_ok)
}

#[derive(Debug, Clone)]
pub struct PrepareSessionError {
    pub code: &'static str,
    pub message: String,
}

/// 统一执行登录前会话策略：
/// - `force = false`：保留旧会话，直接打开并检查当前会话；
/// - `force = true`：必须彻底清理旧会话并通过核验，清理后立即触发 `on_cleared`，再导航并断言未保持旧登录态。
pub async fn prepare_session_for_login<F>(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    url: &str,
    force: bool,
    on_cleared: F,
    cancel: &CancellationToken,
) -> Result<HealthCheckResult, PrepareSessionError>
where
    F: FnOnce() -> Result<(), CoreError>,
{
    if should_clear_session_before_login(force) {
        let cleared = clear_session_on_automation(client, session_id, Some(url), cancel)
            .await
            .unwrap_or(false);
        if !cleared {
            return Err(PrepareSessionError {
                code: CODE_SESSION_CLEAR_FAILED,
                message: "未能彻底清理旧登录态，已中止重新登录。请关闭该账号浏览器窗口后重试"
                    .into(),
            });
        }
        on_cleared().map_err(|err| PrepareSessionError {
            code: err.code,
            message: err.message,
        })?;
    }

    client
        .navigate_and_wait(
            session_id,
            url,
            WaitUntil::DomContentLoaded,
            Duration::from_secs(60),
            cancel,
        )
        .await
        .map_err(|e| PrepareSessionError {
            code: crate::error::codes::INTERNAL,
            message: format!("打开登录页失败：{e}"),
        })?;

    let probe = check_session_on_automation(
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

    if force && probe.state == SESSION_OK {
        return Err(PrepareSessionError {
            code: CODE_SESSION_CLEAR_STILL_AUTHENTICATED,
            message: "清理旧登录态后页面仍保持原账号登录，已中止重新登录，请重试".into(),
        });
    }

    Ok(probe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_clear_policy_only_clears_when_forced() {
        assert!(!should_clear_session_before_login(false));
        assert!(should_clear_session_before_login(true));
    }
}
