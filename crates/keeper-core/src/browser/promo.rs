//! ChatGPT Plus 优惠资格探测与巡检套餐解析（复用 P2 `crate::mail` 维度收敛与 `parse_account_plan`）。

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::browser::page_scripts::{
    build_script_invocation, load_page_script, CHATGPT_PROMO_SCRIPT_NAME,
};
use crate::cdp::CdpClient;
use crate::mail::{
    classify_campaigns, parse_account_plan, promo_for_discount, CampaignCheck, PromoCheckOutcome,
    ACCOUNTS_CHECK_PATH, PROMO_CAMPAIGNS,
};

pub const PROMO_FETCH_TIMEOUT_MS: u64 = 4_000;
pub const PROMO_TOKEN_READY_ATTEMPTS: u32 = 4;
pub const PROMO_TOKEN_READY_DELAY_MS: u64 = 900;
pub const PROMO_TOKEN_READY_BUDGET_MS: u64 = 7_000;
pub const PROMO_CHECK_HARD_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoProbeEvaluation {
    pub promo: Option<PromoCheckOutcome>,
    pub plan_type: Option<String>,
    pub account_id: Option<String>,
    pub email: Option<String>,
}

/// 在已登录 ChatGPT 页面上执行 `chatgpt-promo.js`：
/// - `check_coupons == true`：查询全部 4 张优惠券 + `ACCOUNTS_CHECK_PATH`（用于同时更新优惠与回填套餐）；
/// - `check_coupons == false`：仅查询 `ACCOUNTS_CHECK_PATH`（不发优惠券请求，只用于 Chrome 巡检静默回填套餐）。
pub async fn probe_promo_and_plan_on_automation(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    check_coupons: bool,
    cancel: &CancellationToken,
) -> PromoProbeEvaluation {
    let script = load_page_script(data_dir, CHATGPT_PROMO_SCRIPT_NAME);
    let campaigns: Vec<Value> = if check_coupons {
        PROMO_CAMPAIGNS
            .iter()
            .map(|(coupon, _)| json!({ "coupon": coupon }))
            .collect()
    } else {
        Vec::new()
    };
    let args = json!({
        "fetchTimeoutMs": PROMO_FETCH_TIMEOUT_MS,
        "tokenReadyAttempts": PROMO_TOKEN_READY_ATTEMPTS,
        "tokenReadyDelayMs": PROMO_TOKEN_READY_DELAY_MS,
        "tokenReadyBudgetMs": PROMO_TOKEN_READY_BUDGET_MS,
        "campaigns": campaigns,
        "accountsCheckPath": ACCOUNTS_CHECK_PATH,
    });
    let expr = build_script_invocation(&script, &args);

    match client
        .evaluate(session_id, &expr, true, PROMO_CHECK_HARD_TIMEOUT, cancel)
        .await
    {
        Ok(raw) => evaluate_promo_probe(&raw, check_coupons),
        Err(err) => PromoProbeEvaluation {
            promo: check_coupons.then(|| PromoCheckOutcome {
                ok: false,
                eligibility: None,
                detail: Some(format!("优惠资格检查失败：{err}")),
            }),
            plan_type: None,
            account_id: None,
            email: None,
        },
    }
}

/// 纯函数：解析 `chatgpt-promo.js` 返回值，产出维度收敛后的优惠结论与 `ACCOUNTS_CHECK_PATH` 套餐类型。
pub fn evaluate_promo_probe(probe: &Value, check_coupons: bool) -> PromoProbeEvaluation {
    let ok = probe.get("ok").and_then(Value::as_bool) == Some(true);
    if !ok {
        let detail = probe
            .get("detail")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| "优惠资格检查未返回可信结果".into());
        return PromoProbeEvaluation {
            promo: check_coupons.then_some(PromoCheckOutcome {
                ok: false,
                eligibility: None,
                detail: Some(detail),
            }),
            plan_type: None,
            account_id: None,
            email: None,
        };
    }

    let account_id = probe
        .get("accountId")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let email = probe
        .get("email")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let parsed_plan = probe
        .get("offers")
        .and_then(|offers| parse_account_plan(offers, account_id.as_deref(), false));
    let plan_type = parsed_plan.as_ref().and_then(|p| p.plan_type.clone());

    let promo = if check_coupons {
        let Some(campaigns_obj) = probe.get("campaigns").and_then(Value::as_object) else {
            return PromoProbeEvaluation {
                promo: Some(PromoCheckOutcome {
                    ok: false,
                    eligibility: None,
                    detail: Some("优惠资格检查未返回可信结果".into()),
                }),
                plan_type,
                account_id,
                email,
            };
        };
        let mut results: HashMap<String, CampaignCheck> = HashMap::new();
        for (coupon, item) in campaigns_obj {
            if item.get("ok").and_then(Value::as_bool) == Some(true) {
                let eligible = item
                    .get("eligible")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                results.insert(coupon.clone(), CampaignCheck::Confirmed { eligible });
            } else {
                let detail = item
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("未能确认该优惠券")
                    .to_string();
                results.insert(coupon.clone(), CampaignCheck::Failed { detail });
            }
        }
        // 与 src/promoEligibility.js:382-384 一致：若 offers 已明确标示 100%/50% 折扣，补正对应维度正例
        if let Some(advertised) =
            promo_for_discount(parsed_plan.as_ref().and_then(|p| p.discount_percentage))
        {
            if let Some((coupon, _)) = PROMO_CAMPAIGNS.iter().find(|(_, elig)| *elig == advertised)
            {
                results.insert(
                    (*coupon).to_string(),
                    CampaignCheck::Confirmed { eligible: true },
                );
            }
        }
        Some(classify_campaigns(&results))
    } else {
        None
    };

    PromoProbeEvaluation {
        promo,
        plan_type,
        account_id,
        email,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::{PROMO_BOTH, PROMO_FREE_TRIAL, PROMO_HALF_PRICE};

    #[test]
    fn evaluates_promo_dimensions_and_extracts_plan_type() {
        let raw = json!({
            "ok": true,
            "accountId": "acct-1",
            "email": "user@example.com",
            "offers": {
                "accounts": {
                    "acct-1": {
                        "account": { "account_id": "acct-1", "plan_type": "Free" },
                        "eligible_promo_campaigns": {
                            "plus": { "metadata": { "discount": { "percentage": 100 } } }
                        }
                    }
                }
            },
            "campaigns": {
                "plus-1-month-free": { "ok": false, "detail": "503" },
                "plus-1-month-50-pct-off": { "ok": true, "eligible": true },
                "plus-2-months-50-pct-off": { "ok": false, "detail": "timeout" },
                "plus-3-months-50-pct-off": { "ok": true, "eligible": false }
            }
        });
        let eval = evaluate_promo_probe(&raw, true);
        assert_eq!(eval.plan_type.as_deref(), Some("free"));
        assert_eq!(eval.account_id.as_deref(), Some("acct-1"));
        assert_eq!(eval.email.as_deref(), Some("user@example.com"));
        let promo = eval.promo.unwrap();
        assert!(promo.ok);
        assert_eq!(promo.eligibility.as_deref(), Some(PROMO_BOTH));

        // 仅回填套餐模式（campaigns=[]）不返回 promo 结论，只提取 plan_type
        let plan_only = evaluate_promo_probe(
            &json!({
                "ok": true,
                "accountId": "acct-1",
                "email": "user@example.com",
                "offers": {
                    "accounts": {
                        "acct-1": {
                            "account": { "account_id": "acct-1", "plan_type": "plus" }
                        }
                    }
                },
                "campaigns": {}
            }),
            false,
        );
        assert!(plan_only.promo.is_none());
        assert_eq!(plan_only.plan_type.as_deref(), Some("plus"));

        // 部分确认（免费试用确认、半价某张失败且其余均 false）
        let partial = evaluate_promo_probe(
            &json!({
                "ok": true,
                "campaigns": {
                    "plus-1-month-free": { "ok": true, "eligible": true },
                    "plus-1-month-50-pct-off": { "ok": true, "eligible": false },
                    "plus-2-months-50-pct-off": { "ok": false, "detail": "503" },
                    "plus-3-months-50-pct-off": { "ok": true, "eligible": false }
                }
            }),
            true,
        );
        let p = partial.promo.unwrap();
        assert!(!p.ok);
        assert_eq!(p.eligibility.as_deref(), Some(PROMO_FREE_TRIAL));
        assert_ne!(p.eligibility.as_deref(), Some(PROMO_HALF_PRICE));
    }
}
