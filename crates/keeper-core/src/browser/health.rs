//! ChatGPT 会话四态判定（`ok` / `reauth` / `out` / `unknown`）与 WAF 滞回合并（对齐 `src/health.js` 与 `src/statusMonitor.js`）。

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::browser::page_scripts::{
    build_script_invocation, load_page_script, CHATGPT_HEALTH_SCRIPT_NAME,
};
use crate::cdp::{CdpClient, ManualBrowser};
use crate::mail::{is_promo_eligibility, merge_partial_eligibility, PromoCheckOutcome};
use crate::storage::repository::now_iso;

pub const SESSION_OK: &str = "ok";
pub const SESSION_REAUTH: &str = "reauth";
pub const SESSION_OUT: &str = "out";
pub const SESSION_UNKNOWN: &str = "unknown";

pub const SESSION_FETCH_TIMEOUT_MS: u64 = 4_000;
pub const SESSION_RETRY_DELAY_MS: u64 = 1_500;
pub const SESSION_CHECK_HARD_TIMEOUT: Duration = Duration::from_secs(22);

#[derive(Debug, Clone)]
pub struct HealthProbeOptions {
    pub capture_access_token: bool,
    pub fetch_timeout_ms: u64,
    pub retry_delay_ms: u64,
    pub attempts: u32,
    pub hard_timeout: Duration,
}

impl Default for HealthProbeOptions {
    fn default() -> Self {
        Self {
            capture_access_token: false,
            fetch_timeout_ms: SESSION_FETCH_TIMEOUT_MS,
            retry_delay_ms: SESSION_RETRY_DELAY_MS,
            attempts: 3,
            hard_timeout: SESSION_CHECK_HARD_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthCheckResult {
    pub state: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub detail: Option<String>,
    pub access_token: Option<String>,
}

/// 持久化在 `account_status` 表的完整状态记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatusRecord {
    pub state: Option<String>,
    pub logged_in: bool,
    pub email: Option<String>,
    pub detail: Option<String>,
    pub checked_at: Option<String>,
    pub last_check_state: Option<String>,
    pub last_check_detail: Option<String>,
    pub confirmed_state: Option<String>,
    pub confirmed_at: Option<String>,
    pub consecutive_unknowns: u32,
    pub unknown_since: Option<String>,
    pub stale: bool,
    pub promo_eligibility: Option<String>,
    pub promo_checked_at: Option<String>,
    pub promo_stale: bool,
    pub promo_check_detail: Option<String>,
}

impl Default for AccountStatusRecord {
    fn default() -> Self {
        Self {
            state: None,
            logged_in: false,
            email: None,
            detail: None,
            checked_at: None,
            last_check_state: None,
            last_check_detail: None,
            confirmed_state: None,
            confirmed_at: None,
            consecutive_unknowns: 0,
            unknown_since: None,
            stale: true,
            promo_eligibility: None,
            promo_checked_at: None,
            promo_stale: false,
            promo_check_detail: None,
        }
    }
}

pub fn is_definite_state(state: Option<&str>) -> bool {
    matches!(state, Some(SESSION_OK | SESSION_REAUTH | SESSION_OUT))
}

/// 在自动化模式（已 attach 的 `session_id`）页面上执行 `chatgpt-health.js` 并判定四态。
pub async fn check_session_on_automation(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    options: &HealthProbeOptions,
    cancel: &CancellationToken,
) -> HealthCheckResult {
    let script = load_page_script(data_dir, CHATGPT_HEALTH_SCRIPT_NAME);
    let expr = build_script_invocation(&script, &probe_args_json(options));
    match client
        .evaluate(session_id, &expr, true, options.hard_timeout, cancel)
        .await
    {
        Ok(raw) => evaluate_health_probe(&raw, options.capture_access_token),
        Err(err) => HealthCheckResult {
            state: SESSION_UNKNOWN.into(),
            email: None,
            name: None,
            detail: Some(format!("会话检查失败：{err}")),
            access_token: None,
        },
    }
}

/// 在轻量手动模式页面上按需临时 attach（校验 origin）执行 `chatgpt-health.js` 后立即 detach。
pub async fn check_session_on_manual(
    manual: &ManualBrowser,
    target_id: &str,
    expected_origin: &str,
    data_dir: &Path,
    options: &HealthProbeOptions,
    cancel: &CancellationToken,
) -> Result<HealthCheckResult, String> {
    let script = load_page_script(data_dir, CHATGPT_HEALTH_SCRIPT_NAME);
    let expr = build_script_invocation(&script, &probe_args_json(options));
    let raw = manual
        .evaluate_on_origin(
            target_id,
            expected_origin,
            &expr,
            options.hard_timeout,
            cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(evaluate_health_probe(&raw, options.capture_access_token))
}

fn probe_args_json(options: &HealthProbeOptions) -> Value {
    let mut obj = json!({
        "fetchTimeoutMs": options.fetch_timeout_ms,
        "retryDelayMs": options.retry_delay_ms,
        "attempts": options.attempts.max(1),
    });
    if options.capture_access_token {
        obj["captureAccessToken"] = Value::Bool(true);
    }
    obj
}

/// 纯函数：将 `chatgpt-health.js` 返回的原始观测对象判定为四态结论（精确对齐 `src/health.js:351-445`）。
pub fn evaluate_health_probe(probe: &Value, capture_access_token: bool) -> HealthCheckResult {
    let email = probe
        .get("email")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let name = probe
        .get("name")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let me_status = probe.get("meStatus").and_then(Value::as_u64);
    let me_valid_user = probe
        .get("meValidUser")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let challenge_page = probe
        .get("challengePage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let logged_out_page = probe
        .get("loggedOutPage")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if email.is_some() && me_status == Some(200) && me_valid_user {
        let access_token = if capture_access_token {
            probe
                .get("accessToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        } else {
            None
        };
        return HealthCheckResult {
            state: SESSION_OK.into(),
            email,
            name,
            detail: None,
            access_token,
        };
    }

    if logged_out_page && !challenge_page {
        return HealthCheckResult {
            state: if email.is_some() {
                SESSION_REAUTH.into()
            } else {
                SESSION_OUT.into()
            },
            detail: Some(if email.is_some() {
                "ChatGPT 页面要求重新登录".into()
            } else {
                "ChatGPT 页面显示未登录状态".into()
            }),
            email,
            name,
            access_token: None,
        };
    }

    if email.is_none() {
        let attempts = probe
            .get("sessionAttempts")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let empty_count = probe
            .get("sessionEmptyCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if !challenge_page && attempts > 0 && empty_count == attempts {
            return HealthCheckResult {
                state: SESSION_OUT.into(),
                email: None,
                name: None,
                detail: Some("session 无用户信息".into()),
                access_token: None,
            };
        }
        let reason = if challenge_page {
            "当前页面仍处于人机验证".to_string()
        } else if probe.get("notJson").and_then(Value::as_str).is_some() {
            "会话接口被验证页拦截".to_string()
        } else if probe
            .get("invalidSessionJson")
            .and_then(Value::as_str)
            .is_some()
        {
            "会话接口返回了非会话 JSON".to_string()
        } else if probe
            .get("sessionIncomplete")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            "会话接口返回的信息不完整".to_string()
        } else if let Some(status) = probe.get("sessionStatus").and_then(Value::as_u64) {
            format!("会话接口返回 {status}")
        } else if let Some(err) = probe.get("sessionError").and_then(Value::as_str) {
            format!("会话接口请求失败：{err}")
        } else {
            "未能读取会话接口".to_string()
        };
        return HealthCheckResult {
            state: SESSION_UNKNOWN.into(),
            email: None,
            name: None,
            detail: Some(format!("{reason}，暂不能确认登录状态")),
            access_token: None,
        };
    }

    let has_token = probe
        .get("hasToken")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_token {
        return HealthCheckResult {
            state: SESSION_UNKNOWN.into(),
            email,
            name,
            detail: Some("session 暂未提供 accessToken，未能确认会话状态".into()),
            access_token: None,
        };
    }

    let me_token_invalid = probe
        .get("meTokenInvalid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if me_status == Some(401) && me_token_invalid {
        return HealthCheckResult {
            state: SESSION_REAUTH.into(),
            email,
            name,
            detail: Some("认证令牌已失效，需重新登录".into()),
            access_token: None,
        };
    }

    let detail = match me_status {
        Some(200) => "鉴权接口未返回预期的用户信息，未能确认会话状态".to_string(),
        Some(code) => format!("鉴权接口返回 {code}，未能确认会话状态"),
        None => match probe.get("meError").and_then(Value::as_str) {
            Some(err) if !err.is_empty() => format!("未能验证会话状态：{err}"),
            _ => "未能验证会话状态".to_string(),
        },
    };
    HealthCheckResult {
        state: SESSION_UNKNOWN.into(),
        email,
        name,
        detail: Some(detail),
        access_token: None,
    }
}

/// 将单次状态/优惠观测与历史状态合并，落实 WAF `unknown` 滞回与切换账号重置优惠缓存。
pub fn merge_status_observation(
    previous: Option<&AccountStatusRecord>,
    state: &str,
    email: Option<&str>,
    detail: Option<&str>,
    promo: Option<&PromoCheckOutcome>,
    now_override: Option<&str>,
) -> AccountStatusRecord {
    let prev = previous.cloned().unwrap_or_default();
    let now = now_override
        .map(ToString::to_string)
        .unwrap_or_else(now_iso);
    let next_email = email
        .map(ToString::to_string)
        .or_else(|| prev.email.clone());

    let definite = is_definite_state(Some(state));
    let identity_changed = definite
        && next_email.as_deref().map(|s| s.trim().to_ascii_lowercase())
            != prev.email.as_deref().map(|s| s.trim().to_ascii_lowercase());

    let promo_base = if identity_changed { None } else { Some(&prev) };
    let (promo_eligibility, promo_checked_at, promo_stale, promo_check_detail) =
        merge_promo_fields(promo_base, promo, &now);

    if definite {
        return AccountStatusRecord {
            state: Some(state.to_string()),
            logged_in: state == SESSION_OK,
            email: next_email,
            detail: detail.map(ToString::to_string),
            checked_at: Some(now.clone()),
            last_check_state: Some(state.to_string()),
            last_check_detail: detail.map(ToString::to_string),
            confirmed_state: Some(state.to_string()),
            confirmed_at: Some(now),
            consecutive_unknowns: 0,
            unknown_since: None,
            stale: false,
            promo_eligibility,
            promo_checked_at,
            promo_stale,
            promo_check_detail,
        };
    }

    let consecutive_unknowns = if prev.last_check_state.as_deref() == Some(SESSION_UNKNOWN) {
        prev.consecutive_unknowns + 1
    } else {
        1
    };
    let unknown_since = if prev.last_check_state.as_deref() == Some(SESSION_UNKNOWN) {
        prev.unknown_since.clone().or_else(|| Some(now.clone()))
    } else {
        Some(now.clone())
    };
    let confirmed_state = if is_definite_state(prev.confirmed_state.as_deref()) {
        prev.confirmed_state.clone()
    } else if is_definite_state(prev.state.as_deref()) {
        prev.state.clone()
    } else {
        None
    };
    let confirmed_at = prev
        .confirmed_at
        .clone()
        .or_else(|| prev.checked_at.clone());

    let Some(confirmed) = confirmed_state else {
        return AccountStatusRecord {
            state: Some(SESSION_UNKNOWN.into()),
            logged_in: false,
            email: next_email,
            detail: detail.map(ToString::to_string),
            checked_at: Some(now),
            last_check_state: Some(SESSION_UNKNOWN.into()),
            last_check_detail: detail.map(ToString::to_string),
            confirmed_state: None,
            confirmed_at: None,
            consecutive_unknowns,
            unknown_since,
            stale: false,
            promo_eligibility,
            promo_checked_at,
            promo_stale,
            promo_check_detail,
        };
    };

    AccountStatusRecord {
        state: Some(confirmed.clone()),
        logged_in: confirmed == SESSION_OK,
        // unknown 的身份不可信，不能覆盖上次明确确认的邮箱
        email: prev.email,
        detail: prev.detail,
        checked_at: Some(now),
        last_check_state: Some(SESSION_UNKNOWN.into()),
        last_check_detail: detail.map(ToString::to_string),
        confirmed_state: Some(confirmed),
        confirmed_at,
        consecutive_unknowns,
        unknown_since,
        stale: true,
        promo_eligibility,
        promo_checked_at,
        promo_stale,
        promo_check_detail,
    }
}

fn merge_promo_fields(
    previous: Option<&AccountStatusRecord>,
    promo: Option<&PromoCheckOutcome>,
    checked_at: &str,
) -> (Option<String>, Option<String>, bool, Option<String>) {
    let (cur_elig, cur_at, cur_stale, cur_detail) = match previous {
        Some(p) => (
            p.promo_eligibility
                .as_deref()
                .filter(|v| is_promo_eligibility(v))
                .map(ToString::to_string),
            p.promo_checked_at.clone(),
            p.promo_stale,
            p.promo_check_detail.clone(),
        ),
        None => (None, None, false, None),
    };
    let Some(obs) = promo else {
        return (cur_elig, cur_at, cur_stale, cur_detail);
    };
    if obs.ok && obs.eligibility.as_deref().is_some_and(is_promo_eligibility) {
        return (
            obs.eligibility.clone(),
            Some(checked_at.to_string()),
            false,
            None,
        );
    }
    let merged = merge_partial_eligibility(cur_elig.as_deref(), obs.eligibility.as_deref());
    let gained = merged.is_some() && merged != cur_elig;
    let next_at = if gained {
        Some(checked_at.to_string())
    } else {
        cur_at
    };
    let detail = obs
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| "本次未能确认优惠资格".into());
    (merged, next_at, true, Some(detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::{PROMO_BOTH, PROMO_FREE_TRIAL, PROMO_HALF_PRICE};

    #[test]
    fn evaluates_four_session_states() {
        let ok = evaluate_health_probe(
            &json!({
                "email": "a@example.com",
                "name": "Alice",
                "hasToken": true,
                "meStatus": 200,
                "meValidUser": true,
                "accessToken": "tok-1"
            }),
            true,
        );
        assert_eq!(ok.state, SESSION_OK);
        assert_eq!(ok.access_token.as_deref(), Some("tok-1"));

        let reauth = evaluate_health_probe(
            &json!({
                "email": "a@example.com",
                "hasToken": true,
                "meStatus": 401,
                "meTokenInvalid": true
            }),
            false,
        );
        assert_eq!(reauth.state, SESSION_REAUTH);

        let out = evaluate_health_probe(
            &json!({
                "email": null,
                "challengePage": false,
                "sessionAttempts": 3,
                "sessionEmptyCount": 3
            }),
            false,
        );
        assert_eq!(out.state, SESSION_OUT);

        let waf_unknown = evaluate_health_probe(
            &json!({
                "email": "a@example.com",
                "hasToken": true,
                "meStatus": 403,
                "meTokenInvalid": false
            }),
            false,
        );
        assert_eq!(waf_unknown.state, SESSION_UNKNOWN);
    }

    #[test]
    fn waf_unknown_hysteresis_preserves_confirmed_state_and_resets_promo_on_identity_change() {
        let initial = merge_status_observation(
            None,
            SESSION_OK,
            Some("a@example.com"),
            None,
            Some(&PromoCheckOutcome {
                ok: true,
                eligibility: Some(PROMO_FREE_TRIAL.into()),
                detail: None,
            }),
            Some("2026-01-01T00:00:00Z"),
        );
        assert_eq!(initial.state.as_deref(), Some(SESSION_OK));
        assert!(!initial.stale);
        assert_eq!(initial.promo_eligibility.as_deref(), Some(PROMO_FREE_TRIAL));

        // 遇到 WAF unknown 时保留 confirmedState = ok，仅置 stale=true 与 lastCheckState=unknown
        let after_waf = merge_status_observation(
            Some(&initial),
            SESSION_UNKNOWN,
            Some("other@example.com"),
            Some("鉴权接口返回 403"),
            Some(&PromoCheckOutcome {
                ok: false,
                eligibility: Some(PROMO_HALF_PRICE.into()),
                detail: Some("部分失败".into()),
            }),
            Some("2026-01-01T00:05:00Z"),
        );
        assert_eq!(after_waf.state.as_deref(), Some(SESSION_OK));
        assert!(after_waf.logged_in);
        assert!(after_waf.stale);
        assert_eq!(after_waf.email.as_deref(), Some("a@example.com"));
        assert_eq!(after_waf.last_check_state.as_deref(), Some(SESSION_UNKNOWN));
        assert_eq!(after_waf.consecutive_unknowns, 1);
        // 优惠部分观测按维度并集收敛
        assert_eq!(after_waf.promo_eligibility.as_deref(), Some(PROMO_BOTH));
        assert!(after_waf.promo_stale);

        // 切换邮箱登录后重置旧邮箱的优惠缓存
        let switched = merge_status_observation(
            Some(&after_waf),
            SESSION_OK,
            Some("b@example.com"),
            None,
            None,
            Some("2026-01-01T00:10:00Z"),
        );
        assert_eq!(switched.email.as_deref(), Some("b@example.com"));
        assert_eq!(switched.promo_eligibility, None);
        assert!(!switched.stale);
    }
}
