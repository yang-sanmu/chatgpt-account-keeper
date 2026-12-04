//! 代理节点出口 IP / 时区 / 浏览器语言探测与代次缓存。
//!
//! 对齐 `src/geo.js`：
//! - 经目标代理出口发起 `http://ip-api.com/json/?fields=...`，绝不暴露本机 IP；
//! - 失败返回 `None` 且绝不缓存失败结果；
//! - 节点刷新推进 `generation`，刷新前发起的在途探测即使晚返回也绝不回写缓存或覆盖分组地区。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::dto::GroupDto;

const MAX_GEO_BODY_BYTES: usize = 16_384;
const GEO_TIMEOUT: Duration = Duration::from_secs(12);

/// 探测/落库的地区结果。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedRegion {
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub ip: Option<String>,
}

/// 传给浏览器/CDP 时区与语言覆盖的参数形状。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRegion {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRegionPreview {
    pub region: LaunchRegion,
    pub needs_probe: bool,
}

pub fn locale_for_country(country_code: Option<&str>) -> Option<String> {
    let raw = country_code?.trim();
    if raw.len() != 2 || !raw.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let code = raw.to_ascii_uppercase();
    let mapped = match code.as_str() {
        // 显式业务偏好（完全对齐 src/geo.js LOCALE_BY_COUNTRY）
        "US" => "en-US",
        "CN" => "zh-CN",
        "KR" => "ko-KR",
        "JP" => "ja-JP",
        "GB" => "en-GB",
        "DE" => "de-DE",
        "FR" => "fr-FR",
        "NL" => "nl-NL",
        "SG" => "en-SG",
        "TW" => "zh-TW",
        "HK" => "zh-HK",
        "MO" => "zh-MO",
        "CA" => "en-CA",
        "AU" => "en-AU",
        "IN" => "en-IN",
        "RU" => "ru-RU",
        "BR" => "pt-BR",
        "TR" => "tr-TR",
        "TH" => "th-TH",
        "PH" => "en-PH",
        "VN" => "vi-VN",
        "ID" => "id-ID",
        "MY" => "ms-MY",
        "NZ" => "en-NZ",
        "MX" => "es-MX",
        "AR" => "es-AR",
        "CL" => "es-CL",
        "CO" => "es-CO",
        "PE" => "es-PE",
        "ZA" => "en-ZA",
        "ES" => "es-ES",
        "IT" => "it-IT",
        "PT" => "pt-PT",
        "AT" => "de-AT",
        "CH" => "de-CH",
        "BE" => "nl-BE",
        "IE" => "en-IE",
        "PL" => "pl-PL",
        "CZ" => "cs-CZ",
        "RO" => "ro-RO",
        "HU" => "hu-HU",
        "GR" => "el-GR",
        "SE" => "sv-SE",
        "NO" => "nb-NO",
        "DK" => "da-DK",
        "FI" => "fi-FI",
        "UA" => "uk-UA",
        "IL" => "he-IL",
        "AE" => "ar-AE",
        "SA" => "ar-SA",
        "QA" => "ar-QA",
        "KW" => "ar-KW",
        "OM" => "ar-OM",
        "BH" => "ar-BH",
        "JO" => "ar-JO",
        "EG" => "ar-EG",
        "MA" => "ar-MA",
        "PK" => "ur-PK",
        "BD" => "bn-BD",
        "LK" => "en-LK",
        "NP" => "ne-NP",
        "KH" => "km-KH",
        "LA" => "lo-LA",
        "MM" => "my-MM",
        "KZ" => "kk-KZ",
        "UZ" => "uz-UZ",
        "NG" => "en-NG",
        "KE" => "en-KE",
        "GH" => "en-GH",
        // 常见冷门出口（替代 JS Intl.Locale maximize 的常用 CLDR 映射）
        "IS" => "is-IS",
        "GL" => "kl-GL",
        "FJ" => "en-FJ",
        "MN" => "mn-MN",
        "BT" => "dz-BT",
        "SK" => "sk-SK",
        "SI" => "sl-SI",
        "HR" => "hr-HR",
        "BG" => "bg-BG",
        "RS" => "sr-RS",
        "LT" => "lt-LT",
        "LV" => "lv-LV",
        "EE" => "et-EE",
        "LU" => "fr-LU",
        "CY" => "el-CY",
        "MT" => "mt-MT",
        "GE" => "ka-GE",
        "AM" => "hy-AM",
        "AZ" => "az-AZ",
        "MD" => "ro-MD",
        "BY" => "be-BY",
        "AL" => "sq-AL",
        "MK" => "mk-MK",
        "BA" => "bs-BA",
        "ME" => "sr-ME",
        "UY" => "es-UY",
        "PY" => "es-PY",
        "BO" => "es-BO",
        "EC" => "es-EC",
        "VE" => "es-VE",
        "CR" => "es-CR",
        "PA" => "es-PA",
        "DO" => "es-DO",
        "GT" => "es-GT",
        "HN" => "es-HN",
        "SV" => "es-SV",
        "NI" => "es-NI",
        "PR" => "es-PR",
        "JM" => "en-JM",
        "TN" => "ar-TN",
        "DZ" => "ar-DZ",
        "LB" => "ar-LB",
        "IQ" => "ar-IQ",
        "TZ" => "sw-TZ",
        "UG" => "en-UG",
        "ET" => "am-ET",
        "SN" => "fr-SN",
        "CI" => "fr-CI",
        "CM" => "fr-CM",
        "MU" => "en-MU",
        "BN" => "ms-BN",
        "MV" => "dv-MV",
        "KG" => "ky-KG",
        "TJ" => "tg-TJ",
        "TM" => "tk-TM",
        "AF" => "fa-AF",
        "IR" => "fa-IR",
        _ => return None,
    };
    Some(mapped.to_string())
}

pub fn locale_for_timezone(timezone: Option<&str>) -> Option<String> {
    let tz = timezone?.trim();
    if tz.is_empty() {
        return None;
    }
    let exact = match tz {
        "Asia/Manila" => Some("en-PH"),
        "Asia/Ho_Chi_Minh" | "Asia/Saigon" => Some("vi-VN"),
        "Asia/Bangkok" => Some("th-TH"),
        "Asia/Jakarta" | "Asia/Pontianak" | "Asia/Makassar" | "Asia/Jayapura" => Some("id-ID"),
        "Asia/Kuala_Lumpur" | "Asia/Kuching" => Some("ms-MY"),
        "Asia/Kolkata" | "Asia/Calcutta" => Some("en-IN"),
        "Asia/Kathmandu" | "Asia/Katmandu" => Some("ne-NP"),
        "Asia/Colombo" => Some("en-LK"),
        "Asia/Karachi" => Some("ur-PK"),
        "Asia/Dhaka" | "Asia/Dacca" => Some("bn-BD"),
        "Asia/Phnom_Penh" => Some("km-KH"),
        "Asia/Vientiane" => Some("lo-LA"),
        "Asia/Yangon" | "Asia/Rangoon" => Some("my-MM"),
        "Asia/Tashkent" | "Asia/Samarkand" => Some("uz-UZ"),
        "Asia/Almaty" | "Asia/Qostanay" => Some("kk-KZ"),
        "America/Sao_Paulo" => Some("pt-BR"),
        "Pacific/Auckland" | "Pacific/Chatham" => Some("en-NZ"),
        "Africa/Johannesburg" => Some("en-ZA"),
        "Africa/Lagos" => Some("en-NG"),
        "Africa/Nairobi" => Some("en-KE"),
        "Africa/Accra" => Some("en-GH"),
        _ => None,
    };
    if let Some(loc) = exact {
        return Some(loc.to_string());
    }
    for (prefix, loc) in [
        ("Australia/", "en-AU"),
        ("Brazil/", "pt-BR"),
        ("Mexico/", "es-MX"),
        ("America/Argentina/", "es-AR"),
        ("Chile/", "es-CL"),
    ] {
        if tz.starts_with(prefix) {
            return Some(loc.to_string());
        }
    }
    None
}

pub fn to_launch_region(timezone: Option<&str>, locale: Option<&str>) -> LaunchRegion {
    let Some(tz) = timezone.map(str::trim).filter(|s| !s.is_empty()) else {
        return LaunchRegion::default();
    };
    LaunchRegion {
        timezone_id: Some(tz.to_string()),
        locale: locale
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
    }
}

pub fn preview_group_region(group: Option<&GroupDto>) -> GroupRegionPreview {
    let Some(g) = group else {
        return GroupRegionPreview {
            region: LaunchRegion::default(),
            needs_probe: false,
        };
    };
    if g.proxy_id.is_none() {
        return GroupRegionPreview {
            region: LaunchRegion::default(),
            needs_probe: false,
        };
    }
    let Some(tz) = g
        .timezone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return GroupRegionPreview {
            region: LaunchRegion::default(),
            needs_probe: true,
        };
    };
    let saved_locale = g
        .locale
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let locale = saved_locale.or_else(|| locale_for_timezone(Some(tz)));
    let needs_probe = locale.is_none();
    GroupRegionPreview {
        region: to_launch_region(Some(tz), locale.as_deref()),
        needs_probe,
    }
}

fn looks_like_iana_timezone(tz: &str) -> bool {
    let trimmed = tz.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 64
        && (trimmed == "UTC" || trimmed == "GMT" || trimmed.contains('/'))
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
}

/// 经指定 HTTP 代理探测出口归属（失败返回 `None`，绝不阻断主流程）。
pub async fn lookup_through_proxy(proxy_server: &str, locale_only: bool) -> Option<DetectedRegion> {
    lookup_through_proxy_with_endpoint(proxy_server, "http://ip-api.com", locale_only).await
}

pub async fn lookup_through_proxy_with_endpoint(
    proxy_server: &str,
    endpoint_origin: &str,
    locale_only: bool,
) -> Option<DetectedRegion> {
    let proxy = reqwest::Proxy::all(proxy_server).ok()?;
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(GEO_TIMEOUT)
        .connect_timeout(GEO_TIMEOUT)
        .build()
        .ok()?;
    let fields = if locale_only {
        "status,query,countryCode"
    } else {
        "status,query,countryCode,timezone"
    };
    let target = format!(
        "{}/json/?fields={fields}",
        endpoint_origin.trim_end_matches('/')
    );
    let resp = client.get(&target).send().await.ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let mut body = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_GEO_BODY_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let data: Value = serde_json::from_slice(&body).ok()?;
    if data.get("status").and_then(Value::as_str) != Some("success") {
        return None;
    }
    let locale = locale_for_country(data.get("countryCode").and_then(Value::as_str));
    let timezone = if locale_only {
        None
    } else {
        let tz = data.get("timezone").and_then(Value::as_str)?.trim();
        if !looks_like_iana_timezone(tz) {
            return None;
        }
        Some(tz.to_string())
    };
    if locale_only && locale.is_none() {
        return None;
    }
    let ip = data
        .get("query")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Some(DetectedRegion {
        timezone,
        locale,
        ip,
    })
}

struct InflightSlot {
    generation: u64,
    notify: Arc<Notify>,
    result: Mutex<Option<Option<DetectedRegion>>>,
}

/// 节点出口地区探测缓存：支持按 `proxy_id` 合并并发请求、刷新推进代次防旧包回写、永不缓存瞬态失败。
#[derive(Default)]
pub struct GeoRegionCache {
    generation: AtomicU64,
    cache: Mutex<HashMap<String, DetectedRegion>>,
    inflight: Mutex<HashMap<String, Arc<InflightSlot>>>,
}

impl GeoRegionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.inflight.lock() {
            for slot in guard.values() {
                slot.notify.notify_waiters();
            }
            guard.clear();
        }
    }

    pub fn get_cached(&self, proxy_id: &str) -> Option<DetectedRegion> {
        self.cache.lock().ok()?.get(proxy_id).cloned()
    }

    /// 合并同一 `proxy_id` 的并发探测；若探测期间缓存代次递增，返回 `(None, false)` 且绝不回写缓存。
    pub async fn lookup_or_join<F, Fut>(
        &self,
        proxy_id: &str,
        probe: F,
    ) -> (Option<DetectedRegion>, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<DetectedRegion>>,
    {
        if let Some(hit) = self.get_cached(proxy_id) {
            return (Some(hit), true);
        }

        enum Role {
            Leader(Arc<InflightSlot>),
            Follower(Arc<InflightSlot>),
        }

        let role = {
            let mut guard = self.inflight.lock().unwrap();
            if let Some(existing) = guard.get(proxy_id) {
                Role::Follower(Arc::clone(existing))
            } else {
                let slot = Arc::new(InflightSlot {
                    generation: self.generation(),
                    notify: Arc::new(Notify::new()),
                    result: Mutex::new(None),
                });
                guard.insert(proxy_id.to_string(), Arc::clone(&slot));
                Role::Leader(slot)
            }
        };

        match role {
            Role::Follower(slot) => loop {
                let notified = slot.notify.notified();
                if let Some(res) = slot.result.lock().unwrap().clone() {
                    let fresh = slot.generation == self.generation();
                    return if fresh { (res, true) } else { (None, false) };
                }
                if slot.generation != self.generation() {
                    return (None, false);
                }
                notified.await;
            },
            Role::Leader(slot) => {
                let found = probe().await;
                let fresh = slot.generation == self.generation();
                if fresh {
                    if let Some(ref region) = found {
                        if let Ok(mut c) = self.cache.lock() {
                            c.insert(proxy_id.to_string(), region.clone());
                        }
                    }
                }
                *slot.result.lock().unwrap() = Some(found.clone());
                if let Ok(mut inf) = self.inflight.lock() {
                    if inf.get(proxy_id).is_some_and(|cur| Arc::ptr_eq(cur, &slot)) {
                        inf.remove(proxy_id);
                    }
                }
                slot.notify.notify_waiters();
                if fresh {
                    (found, true)
                } else {
                    (None, false)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn country_and_timezone_locale_mapping_matches_reference() {
        for (code, expected) in [
            ("KR", "ko-KR"),
            ("US", "en-US"),
            ("IN", "en-IN"),
            ("PH", "en-PH"),
            ("IS", "is-IS"),
            ("GL", "kl-GL"),
            ("FJ", "en-FJ"),
            ("MN", "mn-MN"),
            ("BT", "dz-BT"),
        ] {
            assert_eq!(locale_for_country(Some(code)).as_deref(), Some(expected));
        }
        assert_eq!(locale_for_country(Some("ph")).as_deref(), Some("en-PH"));
        assert_eq!(locale_for_country(Some("ZZ")), None);
        assert_eq!(locale_for_country(Some("USA")), None);

        assert_eq!(
            locale_for_timezone(Some("Asia/Kolkata")).as_deref(),
            Some("en-IN")
        );
        assert_eq!(
            locale_for_timezone(Some("Australia/Sydney")).as_deref(),
            Some("en-AU")
        );
        assert_eq!(locale_for_timezone(Some("America/Unknown")), None);
    }

    #[tokio::test]
    async fn cache_never_caches_failures_and_drops_stale_generation_results() {
        let cache = Arc::new(GeoRegionCache::new());
        let calls = Arc::new(AtomicUsize::new(0));

        // 首次失败不被缓存，第二次重试成功并入缓存
        let (first, ok1) = cache.lookup_or_join("p1", || async { None }).await;
        assert!(ok1 && first.is_none());
        assert!(cache.get_cached("p1").is_none());

        let (second, ok2) = cache
            .lookup_or_join("p1", || async {
                Some(DetectedRegion {
                    timezone: Some("Atlantic/Reykjavik".into()),
                    locale: Some("is-IS".into()),
                    ip: Some("1.2.3.4".into()),
                })
            })
            .await;
        assert!(ok2);
        assert_eq!(
            second.as_ref().and_then(|r| r.timezone.as_deref()),
            Some("Atlantic/Reykjavik")
        );

        // 旧代次在途探测不得污染新代次缓存
        let gate = Arc::new(Notify::new());
        let cache_clone = Arc::clone(&cache);
        let gate_clone = Arc::clone(&gate);
        let calls_clone = Arc::clone(&calls);
        let stale = tokio::spawn(async move {
            cache_clone
                .lookup_or_join("p2", || async move {
                    calls_clone.fetch_add(1, Ordering::SeqCst);
                    gate_clone.notified().await;
                    Some(DetectedRegion {
                        timezone: Some("America/Los_Angeles".into()),
                        locale: Some("en-US".into()),
                        ip: None,
                    })
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cache.clear();
        let (fresh, fresh_ok) = cache
            .lookup_or_join("p2", || async {
                Some(DetectedRegion {
                    timezone: Some("Asia/Tokyo".into()),
                    locale: Some("ja-JP".into()),
                    ip: None,
                })
            })
            .await;
        gate.notify_waiters();
        let (stale_res, stale_ok) = stale.await.unwrap();
        assert!(!stale_ok && stale_res.is_none());
        assert!(fresh_ok);
        assert_eq!(
            fresh.as_ref().and_then(|r| r.timezone.as_deref()),
            Some("Asia/Tokyo")
        );
        assert_eq!(
            cache.get_cached("p2").and_then(|r| r.timezone).as_deref(),
            Some("Asia/Tokyo")
        );
    }
}
