use std::collections::HashSet;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};

use super::model::{DoAccountBalance, DoAccountCatalog, DoCatalogRegion, DoCatalogSize};
use crate::error::CoreError;
use crate::storage::repository::now_iso;

pub(crate) const DEFAULT_DO_API_BASE: &str = "https://api.digitalocean.com/v2";

#[derive(Clone)]
pub(crate) struct DoApiClient {
    http: reqwest::Client,
    api_base: String,
    token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiAccount {
    pub email: Option<String>,
    pub droplet_limit: Option<u32>,
    pub status: Option<String>,
    #[serde(default)]
    pub status_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiSnapshot {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub regions: Vec<String>,
    #[serde(default)]
    pub size_gigabytes: f64,
    #[serde(default)]
    pub min_disk_size: u32,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiRegion {
    pub slug: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiCatalogRegion {
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub available: Option<bool>,
    #[serde(default)]
    pub sizes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiSize {
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub memory: Option<u32>,
    #[serde(default)]
    pub vcpus: Option<u32>,
    #[serde(default)]
    pub disk: Option<u32>,
    #[serde(default)]
    pub transfer: Option<f64>,
    #[serde(default)]
    pub price_monthly: Option<f64>,
    #[serde(default)]
    pub price_hourly: Option<f64>,
    #[serde(default)]
    pub regions: Option<Vec<String>>,
    #[serde(default)]
    pub available: Option<bool>,
    #[serde(default)]
    pub description: Option<String>,
}

fn sanitize_non_negative_f64(val: Option<f64>) -> f64 {
    match val {
        Some(v) if v.is_finite() && v >= 0.0 => v,
        _ => 0.0,
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiNetworkV4 {
    pub ip_address: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct DoApiNetworks {
    #[serde(default)]
    pub v4: Vec<DoApiNetworkV4>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiDroplet {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub size_slug: String,
    pub region: DoApiRegion,
    #[serde(default)]
    pub networks: DoApiNetworks,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at: Option<String>,
}

impl DoApiDroplet {
    pub(crate) fn public_ipv4(&self) -> Option<String> {
        self.networks
            .v4
            .iter()
            .find(|n| n.kind == "public")
            .map(|n| n.ip_address.clone())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DoApiAction {
    pub id: i64,
    pub status: String,
}

impl DoApiClient {
    pub(crate) fn new(
        token: impl Into<String>,
        proxy_url: Option<&str>,
        api_base: Option<&str>,
    ) -> Result<Self, CoreError> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(15));
        if let Some(url) = proxy_url.filter(|s| !s.trim().is_empty()) {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|e| CoreError::proxy_unavailable(format!("代理地址无效：{e}")))?;
            builder = builder.proxy(proxy);
        }
        let http = builder.build().map_err(|e| {
            CoreError::internal(format!("初始化 DigitalOcean HTTP 客户端失败：{e}"))
        })?;
        Ok(Self {
            http,
            api_base: api_base
                .unwrap_or(DEFAULT_DO_API_BASE)
                .trim_end_matches('/')
                .to_string(),
            token: token.into(),
        })
    }

    fn resolve_url(&self, path_or_url: &str) -> String {
        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            path_or_url.to_string()
        } else {
            format!("{}{}", self.api_base, path_or_url)
        }
    }

    async fn request_json(
        &self,
        method: Method,
        path_or_url: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), CoreError> {
        let url = self.resolve_url(path_or_url);
        let mut req = self
            .http
            .request(method, &url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json");
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(|e| {
            CoreError::proxy_unavailable(format!("请求 DigitalOcean API 失败：{e}"))
        })?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| CoreError::internal(format!("读取 DigitalOcean 响应失败：{e}")))?;

        if !status.is_success() {
            let api_msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    let msg = v.get("message").and_then(Value::as_str)?;
                    let id = v.get("id").and_then(Value::as_str);
                    Some(match id {
                        Some(code) => format!("{code}: {msg}"),
                        None => msg.to_string(),
                    })
                })
                .unwrap_or_else(|| text.chars().take(240).collect());
            let detail = match status {
                StatusCode::UNAUTHORIZED => format!("Token 无效或已失效（401）：{api_msg}"),
                StatusCode::FORBIDDEN => format!("Token 权限不足或账号受限（403）：{api_msg}"),
                StatusCode::TOO_MANY_REQUESTS => format!("DigitalOcean API 限流（429）：{api_msg}"),
                _ => format!(
                    "DigitalOcean API 错误（HTTP {}）：{api_msg}",
                    status.as_u16()
                ),
            };
            return Err(CoreError::validation(detail));
        }

        if text.trim().is_empty() {
            return Ok((status, Value::Null));
        }
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| CoreError::internal(format!("解析 DigitalOcean JSON 响应失败：{e}")))?;
        Ok((status, parsed))
    }

    pub(crate) async fn get_account(&self) -> Result<DoApiAccount, CoreError> {
        let (_, val) = self.request_json(Method::GET, "/account", None).await?;
        let account = val
            .get("account")
            .cloned()
            .ok_or_else(|| CoreError::internal("DigitalOcean /account 响应缺少 account 字段"))?;
        serde_json::from_value(account)
            .map_err(|e| CoreError::internal(format!("解析 DO 账号信息失败：{e}")))
    }

    /// 余额接口在某些只读/作用域受限的 Token 上可能返回 403/404，此时静默降级为 None 不阻断主同步。
    pub(crate) async fn get_balance_optional(&self) -> Option<DoAccountBalance> {
        let url = self.resolve_url("/customers/my/balance");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        Some(DoAccountBalance {
            account_balance: val
                .get("account_balance")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            month_to_date_balance: val
                .get("month_to_date_balance")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            month_to_date_usage: val
                .get("month_to_date_usage")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            generated_at: val
                .get("generated_at")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        })
    }

    pub(crate) async fn list_regions(&self) -> Result<Vec<DoCatalogRegion>, CoreError> {
        let mut all = Vec::new();
        let mut seen_slugs = HashSet::new();
        let mut next: Option<String> = Some("/regions?per_page=200".into());
        let mut guard = 0usize;
        while let Some(url) = next {
            guard += 1;
            if guard > 25 {
                break;
            }
            let (_, val) = self.request_json(Method::GET, &url, None).await?;
            if let Some(arr) = val.get("regions").and_then(Value::as_array) {
                for item in arr {
                    if let Ok(r) = serde_json::from_value::<DoApiCatalogRegion>(item.clone()) {
                        let slug = r.slug.unwrap_or_default().trim().to_ascii_lowercase();
                        if slug.is_empty() || !seen_slugs.insert(slug.clone()) {
                            continue;
                        }
                        let mut size_seen = HashSet::new();
                        let sizes: Vec<String> = r
                            .sizes
                            .unwrap_or_default()
                            .into_iter()
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty() && size_seen.insert(s.clone()))
                            .collect();
                        all.push(DoCatalogRegion {
                            slug,
                            name: r.name.unwrap_or_default().trim().to_string(),
                            available: r.available.unwrap_or(false),
                            sizes,
                        });
                    }
                }
            }
            next = val
                .pointer("/links/pages/next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        all.sort_by(|a, b| {
            let a_deployable = a.available && !a.sizes.is_empty();
            let b_deployable = b.available && !b.sizes.is_empty();
            b_deployable
                .cmp(&a_deployable)
                .then_with(|| b.available.cmp(&a.available))
                .then_with(|| a.slug.cmp(&b.slug))
        });
        Ok(all)
    }

    pub(crate) async fn list_sizes(&self) -> Result<Vec<DoCatalogSize>, CoreError> {
        let mut all = Vec::new();
        let mut seen_slugs = HashSet::new();
        let mut next: Option<String> = Some("/sizes?per_page=200".into());
        let mut guard = 0usize;
        while let Some(url) = next {
            guard += 1;
            if guard > 25 {
                break;
            }
            let (_, val) = self.request_json(Method::GET, &url, None).await?;
            if let Some(arr) = val.get("sizes").and_then(Value::as_array) {
                for item in arr {
                    if let Ok(s) = serde_json::from_value::<DoApiSize>(item.clone()) {
                        let slug = s.slug.unwrap_or_default().trim().to_ascii_lowercase();
                        if slug.is_empty() || !seen_slugs.insert(slug.clone()) {
                            continue;
                        }
                        let mut reg_seen = HashSet::new();
                        let regions: Vec<String> = s
                            .regions
                            .unwrap_or_default()
                            .into_iter()
                            .map(|r| r.trim().to_ascii_lowercase())
                            .filter(|r| !r.is_empty() && reg_seen.insert(r.clone()))
                            .collect();
                        all.push(DoCatalogSize {
                            slug,
                            memory_mb: s.memory.unwrap_or(0),
                            vcpus: s.vcpus.unwrap_or(0),
                            disk_gb: s.disk.unwrap_or(0),
                            transfer_tb: sanitize_non_negative_f64(s.transfer),
                            price_monthly: sanitize_non_negative_f64(s.price_monthly),
                            price_hourly: sanitize_non_negative_f64(s.price_hourly),
                            regions,
                            available: s.available.unwrap_or(false),
                            description: s.description.unwrap_or_default().trim().to_string(),
                        });
                    }
                }
            }
            next = val
                .pointer("/links/pages/next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        all.sort_by(|a, b| {
            a.price_monthly
                .total_cmp(&b.price_monthly)
                .then_with(|| a.memory_mb.cmp(&b.memory_mb))
                .then_with(|| a.vcpus.cmp(&b.vcpus))
                .then_with(|| a.disk_gb.cmp(&b.disk_gb))
                .then_with(|| a.slug.cmp(&b.slug))
        });
        Ok(all)
    }

    pub(crate) async fn fetch_catalog(&self) -> Result<DoAccountCatalog, CoreError> {
        let (regions, sizes) = tokio::try_join!(self.list_regions(), self.list_sizes())?;
        Ok(DoAccountCatalog {
            regions,
            sizes,
            synced_at: now_iso(),
        })
    }

    /// 目录接口在权限受限 Token 上可能返回 403/404，同步主流程静默降级为 None 不阻断账号/实例同步。
    pub(crate) async fn fetch_catalog_optional(&self) -> Option<DoAccountCatalog> {
        let (reg_res, size_res) = tokio::join!(self.list_regions(), self.list_sizes());
        match (reg_res, size_res) {
            (Ok(regions), Ok(sizes)) => Some(DoAccountCatalog {
                regions,
                sizes,
                synced_at: now_iso(),
            }),
            (Ok(regions), Err(_)) if !regions.is_empty() => Some(DoAccountCatalog {
                regions,
                sizes: Vec::new(),
                synced_at: now_iso(),
            }),
            (Err(_), Ok(sizes)) if !sizes.is_empty() => Some(DoAccountCatalog {
                regions: Vec::new(),
                sizes,
                synced_at: now_iso(),
            }),
            _ => None,
        }
    }

    pub(crate) async fn list_snapshots(&self) -> Result<Vec<DoApiSnapshot>, CoreError> {
        let mut all = Vec::new();
        let mut next: Option<String> = Some("/snapshots?resource_type=droplet&per_page=200".into());
        let mut guard = 0usize;
        while let Some(url) = next {
            guard += 1;
            if guard > 25 {
                break;
            }
            let (_, val) = self.request_json(Method::GET, &url, None).await?;
            if let Some(arr) = val.get("snapshots").and_then(Value::as_array) {
                for item in arr {
                    if let Ok(s) = serde_json::from_value::<DoApiSnapshot>(item.clone()) {
                        all.push(s);
                    }
                }
            }
            next = val
                .pointer("/links/pages/next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        Ok(all)
    }

    pub(crate) async fn delete_snapshot(&self, snapshot_id: &str) -> Result<(), CoreError> {
        let encoded = percent_encoding::utf8_percent_encode(
            snapshot_id.trim(),
            percent_encoding::NON_ALPHANUMERIC,
        );
        self.request_json(Method::DELETE, &format!("/snapshots/{encoded}"), None)
            .await?;
        Ok(())
    }

    pub(crate) async fn list_droplets_by_tag(
        &self,
        tag_name: &str,
    ) -> Result<Vec<DoApiDroplet>, CoreError> {
        let encoded = percent_encoding::utf8_percent_encode(
            tag_name.trim(),
            percent_encoding::NON_ALPHANUMERIC,
        );
        let mut all = Vec::new();
        let mut next: Option<String> = Some(format!("/droplets?tag_name={encoded}&per_page=200"));
        let mut guard = 0usize;
        while let Some(url) = next {
            guard += 1;
            if guard > 25 {
                break;
            }
            let (_, val) = self.request_json(Method::GET, &url, None).await?;
            if let Some(arr) = val.get("droplets").and_then(Value::as_array) {
                for item in arr {
                    if let Ok(d) = serde_json::from_value::<DoApiDroplet>(item.clone()) {
                        all.push(d);
                    }
                }
            }
            next = val
                .pointer("/links/pages/next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        Ok(all)
    }

    pub(crate) async fn get_droplet_optional(
        &self,
        droplet_id: i64,
    ) -> Result<Option<DoApiDroplet>, CoreError> {
        let url = self.resolve_url(&format!("/droplets/{droplet_id}"));
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| {
                CoreError::proxy_unavailable(format!("请求 DigitalOcean API 失败：{e}"))
            })?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| CoreError::internal(format!("读取 DigitalOcean 响应失败：{e}")))?;
        if !status.is_success() {
            return Err(CoreError::validation(format!(
                "查询 Droplet {droplet_id} 失败（HTTP {}）",
                status.as_u16()
            )));
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| CoreError::internal(format!("解析 DigitalOcean JSON 响应失败：{e}")))?;
        let d = val
            .get("droplet")
            .cloned()
            .ok_or_else(|| CoreError::internal("DO 响应缺少 droplet 字段"))?;
        serde_json::from_value(d)
            .map(Some)
            .map_err(|e| CoreError::internal(format!("解析 Droplet 信息失败：{e}")))
    }

    pub(crate) async fn get_droplet(&self, droplet_id: i64) -> Result<DoApiDroplet, CoreError> {
        let (_, val) = self
            .request_json(Method::GET, &format!("/droplets/{droplet_id}"), None)
            .await?;
        let d = val
            .get("droplet")
            .cloned()
            .ok_or_else(|| CoreError::internal("DO 响应缺少 droplet 字段"))?;
        serde_json::from_value(d)
            .map_err(|e| CoreError::internal(format!("解析 Droplet 信息失败：{e}")))
    }

    pub(crate) async fn create_droplets(
        &self,
        names: &[String],
        region: &str,
        size: &str,
        image: &str,
        tags: &[String],
        user_data: Option<&str>,
    ) -> Result<Vec<DoApiDroplet>, CoreError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        // /snapshots 返回字符串 ID，但创建 Droplet 时只有公开镜像的 slug 使用字符串。
        let image_value = image
            .parse::<u64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::from(image));
        let mut payload = json!({
            "region": region,
            "size": size,
            "image": image_value,
            "tags": tags,
        });
        if names.len() == 1 {
            payload["name"] = json!(names[0]);
        } else {
            payload["names"] = json!(names);
        }
        if let Some(ud) = user_data {
            payload["user_data"] = json!(ud);
        }
        let (_, val) = self
            .request_json(Method::POST, "/droplets", Some(&payload))
            .await
            .map_err(|mut err| {
                let lower = err.message.to_ascii_lowercase();
                if lower.contains("invalid image") {
                    err.message.push_str(&format!(
                        " 请确认镜像 [{image}] 仍可用，且当前账号可在区域 [{region}] 使用该镜像。"
                    ));
                } else if lower.contains("invalid size")
                    || lower.contains("size is not available")
                    || lower.contains("invalid region")
                    || lower.contains("region is not available")
                    || (lower.contains("not available")
                        && (lower.contains("region") || lower.contains("size")))
                {
                    err.message.push_str(&format!(
                        " 请在 DO 账号配置中点击「刷新地区/机型」，确认当前账号可在区域 [{region}] 创建 [{size}] 规格实例。"
                    ));
                }
                err
            })?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("droplets").and_then(Value::as_array) {
            for item in arr {
                if let Ok(d) = serde_json::from_value::<DoApiDroplet>(item.clone()) {
                    out.push(d);
                }
            }
        } else if let Some(one) = val.get("droplet") {
            if let Ok(d) = serde_json::from_value::<DoApiDroplet>(one.clone()) {
                out.push(d);
            }
        }
        Ok(out)
    }

    pub(crate) async fn trigger_snapshot(
        &self,
        droplet_id: i64,
        snapshot_name: &str,
    ) -> Result<DoApiAction, CoreError> {
        let payload = json!({
            "type": "snapshot",
            "name": snapshot_name,
        });
        let (_, val) = self
            .request_json(
                Method::POST,
                &format!("/droplets/{droplet_id}/actions"),
                Some(&payload),
            )
            .await?;
        let act = val
            .get("action")
            .cloned()
            .ok_or_else(|| CoreError::internal("DO 快照响应缺少 action 字段"))?;
        serde_json::from_value(act)
            .map_err(|e| CoreError::internal(format!("解析 DO Action 失败：{e}")))
    }

    pub(crate) async fn get_droplet_action(
        &self,
        droplet_id: i64,
        action_id: i64,
    ) -> Result<DoApiAction, CoreError> {
        let (_, val) = self
            .request_json(
                Method::GET,
                &format!("/droplets/{droplet_id}/actions/{action_id}"),
                None,
            )
            .await?;
        let act = val
            .get("action")
            .cloned()
            .ok_or_else(|| CoreError::internal("DO Action 状态响应缺少 action 字段"))?;
        serde_json::from_value(act)
            .map_err(|e| CoreError::internal(format!("解析 DO Action 状态失败：{e}")))
    }

    pub(crate) async fn delete_droplet(&self, droplet_id: i64) -> Result<(), CoreError> {
        self.request_json(Method::DELETE, &format!("/droplets/{droplet_id}"), None)
            .await?;
        Ok(())
    }

    pub(crate) async fn delete_droplets_by_tag(&self, tag_name: &str) -> Result<(), CoreError> {
        let encoded = percent_encoding::utf8_percent_encode(
            tag_name.trim(),
            percent_encoding::NON_ALPHANUMERIC,
        );
        self.request_json(
            Method::DELETE,
            &format!("/droplets?tag_name={encoded}"),
            None,
        )
        .await?;
        Ok(())
    }
}
