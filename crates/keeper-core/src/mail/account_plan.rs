//! ChatGPT 账号套餐与优惠资格 HTTP 查询（`reqwest` + `rustls` + 强制代理隧道）。
//!
//! 对齐 `src/accountPlanResponse.js`、`src/promoEligibility.js` 与 `src/accountPlan.js`：
//! - 严格使用带版本日期的 `ACCOUNTS_CHECK_PATH = "/backend-api/accounts/check/v4-2023-04-27"`；
//! - 所有外连必须显式绑定传入的 `proxy_url`，绝不静默直连；
//! - 429 共享限流窗口，超过 `MAX_RETRY_WAIT` 立即短路返回 429；
//! - 403 或 200 非 JSON 响应时在同一节点 `GET /` 预热站点 Cookie 后重试一次；
//! - 403/错误落库时不覆盖上次可信 `plan_type` / `checked_at`（由 `KeeperRepository::save_plan` 保证）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, COOKIE, REFERER, RETRY_AFTER,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::CoreError;

pub const ACCOUNTS_CHECK_PATH: &str = "/backend-api/accounts/check/v4-2023-04-27";
pub const DEFAULT_CHATGPT_ORIGIN: &str = "https://chatgpt.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
const BODY_LIMIT: usize = 1024 * 1024;

pub const PROMO_FREE_TRIAL: &str = "free_trial";
pub const PROMO_HALF_PRICE: &str = "half_price";
pub const PROMO_BOTH: &str = "both";
pub const PROMO_NONE: &str = "none";

pub const PROMO_CAMPAIGNS: &[(&str, &str)] = &[
    ("plus-1-month-free", PROMO_FREE_TRIAL),
    ("plus-1-month-50-pct-off", PROMO_HALF_PRICE),
    ("plus-2-months-50-pct-off", PROMO_HALF_PRICE),
    ("plus-3-months-50-pct-off", PROMO_HALF_PRICE),
];

pub fn is_promo_eligibility(value: &str) -> bool {
    matches!(
        value,
        PROMO_FREE_TRIAL | PROMO_HALF_PRICE | PROMO_BOTH | PROMO_NONE
    )
}

pub fn promo_for_discount(percentage: Option<f64>) -> Option<&'static str> {
    match percentage {
        Some(p) if (p - 100.0).abs() < f64::EPSILON => Some(PROMO_FREE_TRIAL),
        Some(p) if (p - 50.0).abs() < f64::EPSILON => Some(PROMO_HALF_PRICE),
        _ => None,
    }
}

/// 将一次部分确认的观测与已有优惠资格取并集（只补充，不抹掉此前确认过的维度）。
pub fn merge_partial_eligibility(previous: Option<&str>, partial: Option<&str>) -> Option<String> {
    let Some(p) = partial.filter(|v| is_promo_eligibility(v)) else {
        return previous.map(ToString::to_string);
    };
    let Some(prev) = previous.filter(|v| is_promo_eligibility(v)) else {
        return Some(p.to_string());
    };
    let has_free = |v: &str| v == PROMO_FREE_TRIAL || v == PROMO_BOTH;
    let has_half = |v: &str| v == PROMO_HALF_PRICE || v == PROMO_BOTH;
    let free = has_free(p) || has_free(prev);
    let half = has_half(p) || has_half(prev);
    Some(
        match (free, half) {
            (true, true) => PROMO_BOTH,
            (true, false) => PROMO_FREE_TRIAL,
            (false, true) => PROMO_HALF_PRICE,
            (false, false) => PROMO_NONE,
        }
        .to_string(),
    )
}

/// 从 JWT `accessToken` payload 中提取 `chatgpt_account_id`。
pub fn account_id_from_token(token: &str) -> Option<String> {
    let payload_part = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_part.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_part.as_bytes()))
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let id = claims
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(Value::as_str)?;
    if !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(id.to_string())
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedPlusCampaign {
    /// `eligible_promo_campaigns` 存在且明确没有 `plus` 活动（缺失或为 `null`）。
    NoneListed,
    /// `eligible_promo_campaigns.plus` 存在且包含非空 `id`。
    Id(String),
    /// `eligible_promo_campaigns.plus` 存在但缺少可识别 `id`（需回落查询四张优惠券）。
    Unrecognized,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAccountPlan {
    pub plan_type: Option<String>,
    pub discount_percentage: Option<f64>,
    pub listed_plus_campaign: Option<ListedPlusCampaign>,
}

/// 解析 `/backend-api/accounts/check/v4-2023-04-27` 响应体（按 `chatgpt_account_id` 选工作区）。
pub fn parse_account_plan(
    payload: &Value,
    account_id: Option<&str>,
    allow_missing_plan: bool,
) -> Option<ParsedAccountPlan> {
    let accounts = payload.get("accounts")?.as_object()?;
    let non_default: Vec<(&String, &Value)> = accounts
        .iter()
        .filter(|(k, _)| k.as_str() != "default")
        .collect();
    let fallback = accounts.get("default").or(match non_default.as_slice() {
        [(_, value)] => Some(*value),
        _ => None,
    });

    let item = match account_id {
        Some(id) => accounts.get(id).or_else(|| {
            fallback.filter(|fb| {
                fb.get("account")
                    .and_then(|a| a.get("account_id"))
                    .and_then(Value::as_str)
                    == Some(id)
            })
        })?,
        None => fallback?,
    };

    let raw_plan = item
        .get("account")
        .and_then(|a| a.get("plan_type"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            item.get("entitlement")
                .and_then(|e| e.get("subscription_plan"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });

    let plan_type = raw_plan
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .map(|s| s.to_ascii_lowercase());

    if plan_type.is_none() && !allow_missing_plan {
        return None;
    }

    let check_campaigns = plan_type
        .as_deref()
        .is_none_or(|p| p == "free" || p == "chatgptfreeplan");
    let campaigns_obj = if check_campaigns {
        item.get("eligible_promo_campaigns")
            .and_then(Value::as_object)
    } else {
        None
    };
    let plus = campaigns_obj.and_then(|c| c.get("plus"));
    let discount_percentage = plus
        .and_then(|p| p.get("metadata"))
        .and_then(|m| m.get("discount"))
        .and_then(|d| d.get("percentage"))
        .and_then(Value::as_f64);

    let listed_plus_campaign = if allow_missing_plan {
        campaigns_obj.map(|_| match plus {
            None | Some(Value::Null) => ListedPlusCampaign::NoneListed,
            Some(p) => match p
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(id) => ListedPlusCampaign::Id(id.to_string()),
                None => ListedPlusCampaign::Unrecognized,
            },
        })
    } else {
        None
    };

    Some(ParsedAccountPlan {
        plan_type,
        discount_percentage,
        listed_plus_campaign,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CampaignCheck {
    Confirmed { eligible: bool },
    Failed { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoCheckOutcome {
    pub ok: bool,
    pub eligibility: Option<String>,
    pub detail: Option<String>,
}

/// 按维度收敛四张优惠券的查询结论（正例单调，负例须该维度全部确认）。
pub fn classify_campaigns(results: &HashMap<String, CampaignCheck>) -> PromoCheckOutcome {
    let classify_dim = |target_elig: &str| -> Result<bool, String> {
        let relevant: Vec<(&str, Option<&CampaignCheck>)> = PROMO_CAMPAIGNS
            .iter()
            .filter(|(_, elig)| *elig == target_elig)
            .map(|(coupon, _)| (*coupon, results.get(*coupon)))
            .collect();
        if relevant
            .iter()
            .any(|(_, res)| matches!(res, Some(CampaignCheck::Confirmed { eligible: true })))
        {
            return Ok(true);
        }
        let unresolved: Vec<String> = relevant
            .iter()
            .filter_map(|(coupon, res)| match res {
                Some(CampaignCheck::Confirmed { .. }) => None,
                Some(CampaignCheck::Failed { detail }) => Some(detail.clone()),
                None => Some(format!("{coupon}：未能确认")),
            })
            .collect();
        if unresolved.is_empty() {
            Ok(false)
        } else {
            Err(unresolved.join("；"))
        }
    };

    let free = classify_dim(PROMO_FREE_TRIAL);
    let half = classify_dim(PROMO_HALF_PRICE);

    match (&free, &half) {
        (Ok(true), Ok(true)) => PromoCheckOutcome {
            ok: true,
            eligibility: Some(PROMO_BOTH.into()),
            detail: None,
        },
        (Ok(true), Ok(false)) => PromoCheckOutcome {
            ok: true,
            eligibility: Some(PROMO_FREE_TRIAL.into()),
            detail: None,
        },
        (Ok(false), Ok(true)) => PromoCheckOutcome {
            ok: true,
            eligibility: Some(PROMO_HALF_PRICE.into()),
            detail: None,
        },
        (Ok(false), Ok(false)) => PromoCheckOutcome {
            ok: true,
            eligibility: Some(PROMO_NONE.into()),
            detail: None,
        },
        _ => {
            let confirmed = match (&free, &half) {
                (Ok(true), _) => Some(PROMO_FREE_TRIAL.to_string()),
                (_, Ok(true)) => Some(PROMO_HALF_PRICE.to_string()),
                _ => None,
            };
            let mut details = Vec::new();
            if let Err(d) = free {
                details.push(d);
            }
            if let Err(d) = half {
                details.push(d);
            }
            PromoCheckOutcome {
                ok: false,
                eligibility: confirmed,
                detail: Some(details.join("；")),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanCheckOutcome {
    pub plan_type: Option<String>,
    pub promo: Option<PromoCheckOutcome>,
    pub detail: Option<String>,
}

struct JsonResponse {
    status: u16,
    retry_after: Option<String>,
    set_cookies: Vec<String>,
    payload: Option<Value>,
}

pub struct PlanClient {
    http: reqwest::Client,
    origin: String,
    throttled_until: Mutex<Option<Instant>>,
}

impl PlanClient {
    /// 创建强制走代理隧道的套餐/优惠查询客户端（绝不静默直连）。
    pub fn new(proxy_url: &str) -> Result<Self, CoreError> {
        Self::with_origin(proxy_url, DEFAULT_CHATGPT_ORIGIN)
    }

    pub fn with_origin(proxy_url: &str, origin: &str) -> Result<Self, CoreError> {
        let parsed =
            Url::parse(proxy_url).map_err(|_| CoreError::validation("账号查询代理地址无效"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::validation("账号查询代理地址无效"));
        }
        let proxy = reqwest::Proxy::all(parsed.as_str())
            .map_err(|e| CoreError::validation(format!("账号查询代理地址无效：{e}")))?;
        let http = reqwest::Client::builder()
            .proxy(proxy)
            .timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| CoreError::internal(format!("创建账号查询客户端失败：{e}")))?;
        Ok(Self {
            http,
            origin: origin.trim_end_matches('/').to_string(),
            throttled_until: Mutex::new(None),
        })
    }

    async fn request_json(
        &self,
        path: &str,
        headers: &HeaderMap,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<JsonResponse>, CoreError> {
        loop {
            check_cancelled(cancel)?;
            let wait = {
                let guard = self.throttled_until.lock().unwrap();
                guard.and_then(|until| until.checked_duration_since(Instant::now()))
            };
            let Some(remaining) = wait else {
                break;
            };
            if remaining > MAX_RETRY_WAIT {
                return Ok(Some(JsonResponse {
                    status: 429,
                    retry_after: None,
                    set_cookies: Vec::new(),
                    payload: None,
                }));
            }
            sleep_cancellable(remaining, cancel).await?;
        }

        let url = format!("{}{}", self.origin, path);
        let req_fut = self.http.get(&url).headers(headers.clone()).send();
        let resp_res = match cancel {
            Some(token) => tokio::select! {
                res = req_fut => res,
                _ = token.cancelled() => return Err(CoreError::internal("操作已取消")),
            },
            None => req_fut.await,
        };
        let Ok(mut resp) = resp_res else {
            check_cancelled(cancel)?;
            return Ok(None);
        };

        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let set_cookies: Vec<String> = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|s| s.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();

        let mut body = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > BODY_LIMIT {
                        return Ok(None);
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => {
                    check_cancelled(cancel)?;
                    return Ok(None);
                }
            }
        }
        let payload = serde_json::from_slice::<Value>(&body).ok();

        if status == 429 {
            let delay = parse_retry_after(retry_after.as_deref());
            let target = Instant::now() + delay;
            let mut guard = self.throttled_until.lock().unwrap();
            if guard.is_none_or(|cur| target > cur) {
                *guard = Some(target);
            }
        }

        Ok(Some(JsonResponse {
            status,
            retry_after,
            set_cookies,
            payload,
        }))
    }

    pub async fn check(
        &self,
        token: &str,
        promo_only: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<PlanCheckOutcome, CoreError> {
        let account_id = account_id_from_token(token);
        let mut base_headers = HeaderMap::new();
        base_headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let auth_val = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| CoreError::validation("accessToken 格式无效"))?;
        base_headers.insert(AUTHORIZATION, auth_val);
        if let Ok(ref_val) = HeaderValue::from_str(&format!("{}/", self.origin)) {
            base_headers.insert(REFERER, ref_val);
        }
        if let Some(ref aid) = account_id {
            if let Ok(val) = HeaderValue::from_str(aid) {
                base_headers.insert("chatgpt-account-id", val);
            }
        }

        let mut account_headers = base_headers.clone();
        account_headers.insert(
            "x-openai-target-path",
            HeaderValue::from_static(ACCOUNTS_CHECK_PATH),
        );
        account_headers.insert(
            "x-openai-target-route",
            HeaderValue::from_static(ACCOUNTS_CHECK_PATH),
        );

        let path = format!("{ACCOUNTS_CHECK_PATH}?timezone_offset_min=0");
        let mut response = self.request_json(&path, &account_headers, cancel).await?;
        let wait = match response.as_ref() {
            Some(r) if r.status == 429 => Duration::ZERO,
            Some(r) => parse_retry_after(r.retry_after.as_deref()),
            None => Duration::from_millis(1200),
        };
        let retryable = match response.as_ref() {
            None => true,
            Some(r) => {
                matches!(r.status, 403 | 408 | 409 | 425 | 429)
                    || r.status >= 500
                    || (r.status == 200 && r.payload.is_none())
            }
        };

        if retryable && wait <= MAX_RETRY_WAIT {
            if response
                .as_ref()
                .is_some_and(|r| r.status == 403 || r.status == 200)
            {
                let mut landing_headers = HeaderMap::new();
                landing_headers.insert(ACCEPT, HeaderValue::from_static("text/html"));
                if let Some(landing) = self.request_json("/", &landing_headers, cancel).await? {
                    if !landing.set_cookies.is_empty() {
                        if let Ok(cookie_hdr) =
                            HeaderValue::from_str(&landing.set_cookies.join("; "))
                        {
                            base_headers.insert(COOKIE, cookie_hdr.clone());
                            account_headers.insert(COOKIE, cookie_hdr);
                        }
                    }
                }
            }
            if !wait.is_zero() {
                sleep_cancellable(wait, cancel).await?;
            }
            response = self.request_json(&path, &account_headers, cancel).await?;
        }

        let plan = response
            .as_ref()
            .filter(|r| r.status == 200)
            .and_then(|r| r.payload.as_ref())
            .and_then(|p| parse_account_plan(p, account_id.as_deref(), promo_only));
        let known_promo = promo_for_discount(plan.as_ref().and_then(|p| p.discount_percentage));

        if promo_only {
            if let Some(ref p) = plan {
                if let Some(ref listed) = p.listed_plus_campaign {
                    let advertised = known_promo.or_else(|| match listed {
                        ListedPlusCampaign::Id(cid) => PROMO_CAMPAIGNS
                            .iter()
                            .find(|(coupon, _)| *coupon == cid.as_str())
                            .map(|(_, elig)| *elig),
                        ListedPlusCampaign::NoneListed | ListedPlusCampaign::Unrecognized => None,
                    });
                    if advertised.is_some() || matches!(listed, ListedPlusCampaign::NoneListed) {
                        return Ok(PlanCheckOutcome {
                            plan_type: None,
                            promo: Some(PromoCheckOutcome {
                                ok: true,
                                eligibility: Some(advertised.unwrap_or(PROMO_NONE).to_string()),
                                detail: None,
                            }),
                            detail: None,
                        });
                    }
                }
            }
            if plan
                .as_ref()
                .is_none_or(|p| p.plan_type.as_deref() == Some("guest"))
            {
                let verified_status = match response.as_ref().map(|r| r.status) {
                    Some(401 | 429) => response.as_ref().map(|r| r.status),
                    _ => self
                        .request_json("/backend-api/me", &base_headers, cancel)
                        .await?
                        .map(|r| r.status),
                };
                if verified_status != Some(200) {
                    return Ok(PlanCheckOutcome {
                        plan_type: None,
                        promo: None,
                        detail: Some(response_detail(verified_status, "优惠")),
                    });
                }
            }
        } else {
            let status = response.as_ref().map(|r| r.status);
            if status != Some(200) {
                return Ok(PlanCheckOutcome {
                    plan_type: None,
                    promo: None,
                    detail: Some(response_detail(status, "套餐")),
                });
            }
            if plan.is_none() {
                return Ok(PlanCheckOutcome {
                    plan_type: None,
                    promo: None,
                    detail: Some("套餐接口未返回可确认的账号套餐".into()),
                });
            }
        }

        let campaign_futs = PROMO_CAMPAIGNS.iter().map(|&(coupon, eligibility)| {
            let headers = base_headers.clone();
            async move {
                if known_promo == Some(eligibility) {
                    return Ok::<_, CoreError>((
                        coupon.to_string(),
                        CampaignCheck::Confirmed { eligible: true },
                    ));
                }
                let url_path = format!(
                    "/backend-api/promo_campaign/check_coupon?coupon={coupon}&is_coupon_from_query_param=true"
                );
                let result = self.request_json(&url_path, &headers, cancel).await?;
                if let Some(ref r) = result {
                    if r.status == 200 {
                        if let Some(ref payload) = r.payload {
                            if payload.get("coupon").and_then(Value::as_str) == Some(coupon) {
                                if let Some(state) = payload.get("state").and_then(Value::as_str) {
                                    if state == "eligible" || state == "not_eligible" {
                                        return Ok((
                                            coupon.to_string(),
                                            CampaignCheck::Confirmed {
                                                eligible: state == "eligible",
                                            },
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                let detail = match result.as_ref().map(|r| r.status) {
                    Some(200) => "优惠资格未确认".to_string(),
                    other => response_detail(other, "优惠"),
                };
                Ok((
                    coupon.to_string(),
                    CampaignCheck::Failed {
                        detail: format!("{coupon}：{detail}"),
                    },
                ))
            }
        });
        let pairs = futures_util::future::try_join_all(campaign_futs).await?;
        let map: HashMap<String, CampaignCheck> = pairs.into_iter().collect();
        let promo = classify_campaigns(&map);

        Ok(PlanCheckOutcome {
            plan_type: if promo_only {
                None
            } else {
                plan.and_then(|p| p.plan_type)
            },
            promo: Some(promo),
            detail: None,
        })
    }
}

fn parse_retry_after(value: Option<&str>) -> Duration {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Duration::from_millis(1200);
    };
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Duration::from_secs_f64(secs);
        }
    }
    if let Ok(target) =
        time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc2822)
    {
        let diff = target - time::OffsetDateTime::now_utc();
        if diff.is_negative() {
            return Duration::ZERO;
        }
        return Duration::from_secs_f64(diff.as_seconds_f64());
    }
    Duration::from_millis(1200)
}

fn response_detail(status: Option<u16>, subject: &str) -> String {
    match status {
        Some(401) => "accessToken 已失效或鉴权失败，请刷新状态获取新 Token".into(),
        Some(403) => format!("{subject}接口拒绝请求（HTTP 403），请检查所选节点"),
        Some(429) => format!("{subject}接口限流（HTTP 429），请稍后重试"),
        Some(code) => format!("{subject}接口返回 HTTP {code}"),
        None => format!("节点连接失败或{subject}接口超时"),
    }
}

fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<(), CoreError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(CoreError::internal("操作已取消"));
    }
    Ok(())
}

async fn sleep_cancellable(
    dur: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<(), CoreError> {
    match cancel {
        Some(token) => tokio::select! {
            _ = tokio::time::sleep(dur) => Ok(()),
            _ = token.cancelled() => Err(CoreError::internal("操作已取消")),
        },
        None => {
            tokio::time::sleep(dur).await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_jwt(account_id: &str) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({
                "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
            })
            .to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn parse_account_plan_selects_workspace_and_merges_partial_promo() {
        let payload = json!({
            "accounts": {
                "default": { "account": { "account_id": "acct-personal", "plan_type": "free" } },
                "acct-team": { "account": { "account_id": "acct-team", "plan_type": "Team" } }
            }
        });
        assert_eq!(
            parse_account_plan(&payload, Some("acct-team"), false)
                .unwrap()
                .plan_type
                .as_deref(),
            Some("team")
        );
        assert_eq!(
            parse_account_plan(&payload, None, false)
                .unwrap()
                .plan_type
                .as_deref(),
            Some("free")
        );
        assert_eq!(
            merge_partial_eligibility(Some(PROMO_FREE_TRIAL), Some(PROMO_HALF_PRICE)).as_deref(),
            Some(PROMO_BOTH)
        );
        assert_eq!(
            merge_partial_eligibility(Some(PROMO_FREE_TRIAL), Some(PROMO_NONE)).as_deref(),
            Some(PROMO_FREE_TRIAL)
        );
    }

    #[tokio::test]
    async fn plan_client_enforces_http_proxy_cookie_warmup_and_429_short_circuit() {
        // 拒绝非 http(s) 代理地址
        assert!(PlanClient::new("socks5://127.0.0.1:1080").is_err());

        // 启动本地 HTTP 代理替身（直接响应绝对 URI 请求）
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        tokio::spawn(async move {
            let check_calls = Arc::new(AtomicUsize::new(0));
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let hits_inner = Arc::clone(&hits_clone);
                let check_calls = Arc::clone(&check_calls);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    hits_inner.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let response = if first_line.contains(ACCOUNTS_CHECK_PATH) {
                        let attempt = check_calls.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            // 第一次返回 403，触发 GET / 预热 Cookie 后重试
                            "HTTP/1.1 403 Forbidden\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        } else if attempt == 1 {
                            assert!(
                                req.to_ascii_lowercase()
                                    .contains("cookie: cf_clearance=warm"),
                                "expected warmup cookie on retry, got:\n{req}"
                            );
                            let body = json!({
                                "accounts": {
                                    "acct-1": {
                                        "account": { "account_id": "acct-1", "plan_type": "free" },
                                        "eligible_promo_campaigns": {
                                            "plus": {
                                                "id": "plus-1-month-free",
                                                "metadata": { "discount": { "percentage": 100 } }
                                            }
                                        }
                                    }
                                }
                            })
                            .to_string();
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            // 第三次返回 HTTP-date 长 429，测试日期解析与共享限流短路
                            let future = (time::OffsetDateTime::now_utc()
                                + time::Duration::minutes(5))
                            .format(&time::format_description::well_known::Rfc2822)
                            .unwrap()
                            .replace("+0000", "GMT");
                            format!(
                                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {future}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                        }
                    } else if first_line.contains("/backend-api/promo_campaign/check_coupon") {
                        let coupon = first_line
                            .split("coupon=")
                            .nth(1)
                            .and_then(|s| s.split('&').next())
                            .unwrap_or("");
                        let body = json!({ "coupon": coupon, "state": "not_eligible" }).to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        // GET / 站点预热
                        "HTTP/1.1 200 OK\r\nSet-Cookie: cf_clearance=warm; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .to_string()
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let proxy_url = format!("http://127.0.0.1:{port}");
        let client = PlanClient::with_origin(&proxy_url, "http://chatgpt.test").unwrap();
        let token = make_jwt("acct-1");

        // 1) 403 -> GET / 预热 Cookie -> 200（套餐 free + 免费试用资格）
        let first = client.check(&token, false, None).await.unwrap();
        assert_eq!(first.plan_type.as_deref(), Some("free"));
        let promo = first.promo.unwrap();
        assert!(promo.ok);
        assert_eq!(promo.eligibility.as_deref(), Some(PROMO_FREE_TRIAL));
        assert!(hits.load(Ordering::SeqCst) >= 3);

        // 2) 长 Retry-After（HTTP-date）的 429 命中后，下一次请求直接本地短路不发网络请求
        assert!(parse_account_plan(&json!({ "accounts": {} }), None, false).is_none());
        let future_date = (time::OffsetDateTime::now_utc() + time::Duration::minutes(5))
            .format(&time::format_description::well_known::Rfc2822)
            .unwrap()
            .replace("+0000", "GMT");
        assert!(future_date.ends_with("GMT"));
        assert!(parse_retry_after(Some(&future_date)) >= Duration::from_secs(240));
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            Duration::ZERO
        );

        let throttled = client.check(&token, false, None).await.unwrap();
        assert!(throttled.plan_type.is_none());
        assert!(throttled.detail.unwrap().contains("429"));
        let count_after_429 = hits.load(Ordering::SeqCst);
        let short_circuited = client.check(&token, false, None).await.unwrap();
        assert!(short_circuited.detail.unwrap().contains("429"));
        assert_eq!(hits.load(Ordering::SeqCst), count_after_429);
    }

    #[tokio::test]
    async fn promo_only_falls_back_to_coupon_checks_when_plus_campaign_is_unrecognized() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let coupon_hits = Arc::new(AtomicUsize::new(0));
        let coupon_hits_srv = Arc::clone(&coupon_hits);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let coupon_hits_inner = Arc::clone(&coupon_hits_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.contains(ACCOUNTS_CHECK_PATH) {
                        // plus 活动存在但无 id/可识别折扣，绝不能误判为 none
                        json!({
                            "accounts": {
                                "acct-promo": {
                                    "account": { "account_id": "acct-promo", "plan_type": "free" },
                                    "eligible_promo_campaigns": {
                                        "plus": { "metadata": {} }
                                    }
                                }
                            }
                        })
                        .to_string()
                    } else if first_line.contains("/backend-api/promo_campaign/check_coupon") {
                        coupon_hits_inner.fetch_add(1, Ordering::SeqCst);
                        let coupon = first_line
                            .split("coupon=")
                            .nth(1)
                            .and_then(|s| s.split('&').next())
                            .unwrap_or("");
                        let state = if coupon == "plus-1-month-free" {
                            "eligible"
                        } else {
                            "not_eligible"
                        };
                        json!({ "coupon": coupon, "state": state }).to_string()
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client =
            PlanClient::with_origin(&format!("http://127.0.0.1:{port}"), "http://chatgpt.test")
                .unwrap();
        let token = make_jwt("acct-promo");
        let outcome = client.check(&token, true, None).await.unwrap();
        let promo = outcome.promo.unwrap();
        assert!(promo.ok);
        assert_eq!(promo.eligibility.as_deref(), Some(PROMO_FREE_TRIAL));
        assert_eq!(coupon_hits.load(Ordering::SeqCst), 4);
    }
}
