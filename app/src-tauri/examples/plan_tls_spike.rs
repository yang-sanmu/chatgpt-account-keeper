//! P0 验证 B：Rust `reqwest`（rustls）套餐查询 TLS 功能对照实验。
//!
//! 对齐 `src/accountPlan.js`，经同一 HTTP(S) 代理请求版本化路径
//! `/backend-api/accounts/check/v4-2023-04-27`，并在首次 403 时执行相同的
//! 首页预热（`GET /` + `set-cookie`）重试一次。
//!
//! 凭据通过环境变量或 stdin 传入，输出仅含脱敏统计字段（绝不打印 Token、邮箱、Cookie 或代理凭据）：
//! ```powershell
//! $env:PLAN_SPIKE_PROXY = "http://127.0.0.1:7890"
//! $env:PLAN_SPIKE_TOKEN = "<accessToken>"
//! cargo run --example plan_tls_spike
//! ```

use std::time::Duration;

use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, COOKIE, REFERER};
use serde_json::{json, Value};

const ORIGIN: &str = "https://chatgpt.com";
const ACCOUNTS_CHECK_PATH: &str = "/backend-api/accounts/check/v4-2023-04-27";

fn account_id_from_token(token: &str) -> Option<String> {
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| URL_SAFE.decode(payload_b64))
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let id = claims
        .pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
        .and_then(Value::as_str)?;
    let valid = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then(|| id.to_string())
}

fn parse_plan_type(payload: &Value, account_id: Option<&str>) -> Option<String> {
    let accounts = payload.get("accounts")?.as_object()?;
    let non_default: Vec<&Value> = accounts
        .iter()
        .filter(|(k, _)| k.as_str() != "default")
        .map(|(_, v)| v)
        .collect();
    let fallback = accounts
        .get("default")
        .or_else(|| (non_default.len() == 1).then(|| non_default[0]));
    let item = if let Some(id) = account_id {
        accounts.get(id).or_else(|| {
            fallback
                .filter(|f| f.pointer("/account/account_id").and_then(Value::as_str) == Some(id))
        })
    } else {
        fallback
    }?;
    let raw = item
        .pointer("/account/plan_type")
        .or_else(|| item.pointer("/entitlement/subscription_plan"))
        .and_then(Value::as_str)?;
    let valid = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then(|| raw.to_ascii_lowercase())
}

fn base_headers(
    token: &str,
    account_id: Option<&str>,
    cookie: Option<&str>,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|e| e.to_string())?,
    );
    headers.insert(REFERER, HeaderValue::from_static("https://chatgpt.com/"));
    headers.insert(
        "x-openai-target-path",
        HeaderValue::from_static(ACCOUNTS_CHECK_PATH),
    );
    headers.insert(
        "x-openai-target-route",
        HeaderValue::from_static(ACCOUNTS_CHECK_PATH),
    );
    if let Some(id) = account_id {
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_str(id).map_err(|e| e.to_string())?,
        );
    }
    if let Some(c) = cookie {
        headers.insert(COOKIE, HeaderValue::from_str(c).map_err(|e| e.to_string())?);
    }
    Ok(headers)
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("plan_tls_spike error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let proxy_url = std::env::var("PLAN_SPIKE_PROXY")
        .map_err(|_| "缺少环境变量 PLAN_SPIKE_PROXY".to_string())?;
    let token = std::env::var("PLAN_SPIKE_TOKEN")
        .map_err(|_| "缺少环境变量 PLAN_SPIKE_TOKEN".to_string())?;
    let http1_only = std::env::var("PLAN_SPIKE_HTTP1_ONLY").ok().as_deref() == Some("1");

    let proxy = reqwest::Proxy::all(&proxy_url).map_err(|e| format!("代理地址无效: {e}"))?;
    let mut builder = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(Duration::from_secs(12))
        .connect_timeout(Duration::from_secs(10));
    if http1_only {
        builder = builder.http1_only();
    }
    let client = builder
        .build()
        .map_err(|e| format!("构造 reqwest::Client 失败: {e}"))?;

    let account_id = account_id_from_token(&token);
    let url = format!("{ORIGIN}{ACCOUNTS_CHECK_PATH}?timezone_offset_min=-480");

    let first_resp = client
        .get(&url)
        .headers(base_headers(&token, account_id.as_deref(), None)?)
        .send()
        .await
        .map_err(|e| format!("首次请求失败: {e}"))?;

    let first_status = first_resp.status().as_u16();
    let first_version = format!("{:?}", first_resp.version());
    let first_cf = first_resp
        .headers()
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let first_server = first_resp
        .headers()
        .get("server")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let first_payload = first_resp.json::<Value>().await.ok();

    let mut retried = false;
    let mut warmup_status: Option<u16> = None;
    let mut warmup_cookie_count: usize = 0;
    let mut final_status = first_status;
    let mut final_version = first_version.clone();
    let mut final_cf = first_cf.clone();
    let mut final_server = first_server.clone();
    let mut final_payload = first_payload;

    let retryable = matches!(first_status, 403 | 408 | 409 | 425 | 429)
        || first_status >= 500
        || (first_status == 200 && final_payload.is_none());

    if retryable {
        retried = true;
        let mut cookie_header: Option<String> = None;
        if first_status == 403 || first_status == 200 {
            if let Ok(landing) = client
                .get(format!("{ORIGIN}/"))
                .header(ACCEPT, "text/html")
                .send()
                .await
            {
                warmup_status = Some(landing.status().as_u16());
                let cookies: Vec<String> = landing
                    .headers()
                    .get_all("set-cookie")
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .filter_map(|s| s.split(';').next())
                    .map(ToOwned::to_owned)
                    .collect();
                warmup_cookie_count = cookies.len();
                if !cookies.is_empty() {
                    cookie_header = Some(cookies.join("; "));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let retry_resp = client
            .get(&url)
            .headers(base_headers(
                &token,
                account_id.as_deref(),
                cookie_header.as_deref(),
            )?)
            .send()
            .await
            .map_err(|e| format!("重试请求失败: {e}"))?;

        final_status = retry_resp.status().as_u16();
        final_version = format!("{:?}", retry_resp.version());
        final_cf = retry_resp
            .headers()
            .get("cf-mitigated")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        final_server = retry_resp
            .headers()
            .get("server")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        final_payload = retry_resp.json::<Value>().await.ok();
    }

    let plan_type = final_payload
        .as_ref()
        .and_then(|p| parse_plan_type(p, account_id.as_deref()));
    let authenticated = matches!(plan_type.as_deref(), Some(p) if p != "guest");

    let summary = json!({
        "client": if http1_only { "rust-reqwest-rustls-h1" } else { "rust-reqwest-rustls-auto" },
        "first_status": first_status,
        "first_http_version": first_version,
        "first_cf_mitigated": first_cf,
        "retried": retried,
        "warmup_status": warmup_status,
        "warmup_cookie_count": warmup_cookie_count,
        "final_status": final_status,
        "final_http_version": final_version,
        "final_cf_mitigated": final_cf,
        "server": final_server,
        "has_json_payload": final_payload.is_some(),
        "plan_type": plan_type,
        "authenticated": authenticated,
    });
    println!("{summary}");
    Ok(())
}
