//! iCloud 隐藏邮件地址数据模型、输入校验、列表解析、冷却计算与错误分类（严格对齐 `src/icloud/model.js`）。

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::dto::{
    IcloudConfigDto, IcloudConfigOverridesDto, IcloudEmailDto, IcloudGlobalConfigDto,
    IcloudHistoryEntryDto,
};
use crate::error::{codes, CoreError};

pub const HOUR_MS: i64 = 60 * 60 * 1_000;
pub const RECENT_SUBMITTED_TTL_MS: i64 = 24 * HOUR_MS;
const MAX_RECENT_SUBMITTED: usize = 50;
/// 已确认永久删除邮箱的墓碑有效期（防止页面滞后 `/hme/list` 或 Apple 读副本最终一致性把已删邮箱复活为 `unknown`/`missing`）。
pub const RECENT_DELETED_TTL_MS: i64 = 15 * 60 * 1_000;
const MAX_RECENT_DELETED: usize = 600;
const MIN_RETRY_AFTER_MS: i64 = 60_000;
const ROLLING_CAP_PER_HOUR: usize = 5;
pub const MAX_DELETE_BATCH: usize = 5_000;
pub const MAX_ICLOUD_EMAIL_CAP: u32 = 100_000;

static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^\s@]+@[^\s@]+\.[^\s@]+$").unwrap());
static LIMIT_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)reached the limit|limit.*reach|maximum|quota|too many|rate.?limit|throttl|已达.*上限|上限|达到.*(?:限额|限制)|过于频繁|太多.*地址",
    )
    .unwrap()
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcloudError {
    pub kind: String,
    pub message: String,
    pub retry_at: Option<i64>,
    pub creation_rejected: bool,
    pub delete_rejected: bool,
}

impl IcloudError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            retry_at: None,
            creation_rejected: false,
            delete_rejected: false,
        }
    }

    pub fn with_retry_at(
        kind: impl Into<String>,
        message: impl Into<String>,
        retry_at: Option<i64>,
    ) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            retry_at,
            creation_rejected: false,
            delete_rejected: false,
        }
    }

    pub fn rejected(mut self) -> Self {
        self.creation_rejected = true;
        self
    }

    pub fn delete_rejected(mut self) -> Self {
        self.delete_rejected = true;
        self
    }
}

impl std::fmt::Display for IcloudError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for IcloudError {}

impl From<IcloudError> for CoreError {
    fn from(err: IcloudError) -> Self {
        match err.kind.as_str() {
            "validation" | "cap_reached" => CoreError::validation(err.message),
            "rate_limit" | "limit" => CoreError::new(codes::RESOURCE_BUSY, err.message, true),
            "timeout" => CoreError::new(codes::TIMEOUT, err.message, true),
            "cancelled" => CoreError::new(codes::CANCELLED, err.message, false),
            _ => CoreError::internal(err.message),
        }
    }
}

fn default_icloud_site() -> String {
    "cn".into()
}

pub fn validate_icloud_site(raw: &str) -> Result<String, IcloudError> {
    let trimmed = raw.trim();
    if matches!(trimmed, "cn" | "global") {
        Ok(trimmed.to_string())
    } else {
        Err(IcloudError::new("validation", "site 必须是 cn 或 global"))
    }
}

/// 全局 iCloud 申请配置（所有未单独设置的账号均沿用此配置）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IcloudGlobalConfig {
    pub mode: String,
    pub batch_size: u32,
    pub interval_minutes: u32,
    #[serde(default)]
    pub max_email_count: Option<u32>,
}

impl Default for IcloudGlobalConfig {
    fn default() -> Self {
        Self {
            mode: "until_limit".into(),
            batch_size: 5,
            interval_minutes: 61,
            max_email_count: None,
        }
    }
}

impl IcloudGlobalConfig {
    pub fn to_dto(&self) -> IcloudGlobalConfigDto {
        IcloudGlobalConfigDto {
            mode: self.mode.clone(),
            batch_size: self.batch_size,
            interval_minutes: self.interval_minutes,
            max_email_count: self.max_email_count,
        }
    }
}

/// 单账号持久化配置（策略字段为 `Option`，`None` 表示沿用全局配置）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IcloudStoredConfig {
    pub enabled: bool,
    /// `None` 沿用全局申请模式；`Some(...)` 为单账号覆盖。
    #[serde(default)]
    pub mode: Option<String>,
    /// `None` 沿用全局每轮数量；`Some(1..=5)` 为单账号覆盖。
    #[serde(default)]
    pub batch_size: Option<u32>,
    /// `None` 沿用全局间隔；`Some(1..=1440)` 为单账号覆盖。
    #[serde(default)]
    pub interval_minutes: Option<u32>,
    /// `None` 沿用全局上限；`Some(0)` 显式单账号不限制；`Some(1..=MAX_ICLOUD_EMAIL_CAP)` 单账号上限。
    #[serde(default)]
    pub max_email_count: Option<u32>,
    pub label: String,
    pub note: String,
    pub network_mode: String,
    /// 绑定时优先使用此节点。未绑定时才使用 network_mode。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_id: Option<String>,
    #[serde(default = "default_icloud_site")]
    pub site: String,
}

impl Default for IcloudStoredConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: None,
            batch_size: None,
            interval_minutes: None,
            max_email_count: None,
            label: "G".into(),
            note: String::new(),
            network_mode: "direct".into(),
            proxy_id: None,
            site: default_icloud_site(),
        }
    }
}

/// 合并全局配置与单账号覆盖后的生效配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcloudEffectiveConfig {
    pub enabled: bool,
    pub mode: String,
    pub batch_size: u32,
    pub interval_minutes: u32,
    /// `None` 表示不限制；`Some(n)` (`n >= 1`) 表示单账号邮箱上限。
    pub max_email_count: Option<u32>,
    pub label: String,
    pub note: String,
    pub network_mode: String,
    pub proxy_id: Option<String>,
    pub site: String,
    pub overrides: IcloudConfigOverridesDto,
}

impl IcloudStoredConfig {
    pub fn resolve(&self, global: &IcloudGlobalConfig) -> IcloudEffectiveConfig {
        let mode = self.mode.clone().unwrap_or_else(|| global.mode.clone());
        let batch_size = self.batch_size.unwrap_or(global.batch_size);
        let interval_minutes = self.interval_minutes.unwrap_or(global.interval_minutes);
        let max_email_count = match self.max_email_count {
            None => global.max_email_count,
            Some(0) => None,
            Some(n) => Some(n),
        };
        IcloudEffectiveConfig {
            enabled: self.enabled,
            mode,
            batch_size,
            interval_minutes,
            max_email_count,
            label: self.label.clone(),
            note: self.note.clone(),
            network_mode: self.network_mode.clone(),
            proxy_id: self.proxy_id.clone(),
            site: self.site.clone(),
            overrides: IcloudConfigOverridesDto {
                mode: self.mode.clone(),
                batch_size: self.batch_size,
                interval_minutes: self.interval_minutes,
                max_email_count: self.max_email_count,
            },
        }
    }

    pub fn has_strategy_overrides(&self) -> bool {
        self.mode.is_some()
            || self.batch_size.is_some()
            || self.interval_minutes.is_some()
            || self.max_email_count.is_some()
    }

    pub fn clear_strategy_overrides(&mut self) -> bool {
        let had = self.has_strategy_overrides();
        self.mode = None;
        self.batch_size = None;
        self.interval_minutes = None;
        self.max_email_count = None;
        had
    }

    pub fn to_dto(&self) -> IcloudConfigDto {
        self.resolve(&IcloudGlobalConfig::default()).to_dto()
    }
}

impl IcloudEffectiveConfig {
    pub fn to_dto(&self) -> IcloudConfigDto {
        IcloudConfigDto {
            enabled: self.enabled,
            mode: Some(self.mode.clone()),
            batch_size: Some(self.batch_size),
            interval_minutes: self.interval_minutes,
            max_email_count: self.max_email_count,
            overrides: Some(self.overrides.clone()),
            label: self.label.clone(),
            note: self.note.clone(),
            network_mode: self.network_mode.clone(),
            proxy_id: self.proxy_id.clone(),
            site: Some(self.site.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingCreateIntent {
    pub email: String,
    pub at: i64,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingDeleteIntent {
    pub id: String,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentDeletedEmail {
    pub id: String,
    pub email: String,
    pub at: i64,
}

/// 持久化在 SQLite `icloud_accounts.data_json`（及兼容旧版 `icloud_state(id=1).data_json`）的完整结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IcloudStoredData {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub account_key: Option<String>,
    #[serde(default = "default_raw_config_value")]
    pub config: Value,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub next_run_at: Option<i64>,
    #[serde(default)]
    pub cooldown_until: Option<i64>,
    #[serde(default)]
    pub last_sync_at: Option<i64>,
    #[serde(default)]
    pub last_message: String,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub attempts: Vec<i64>,
    #[serde(default)]
    pub pending_create: Option<PendingCreateIntent>,
    /// 近期已提交但当时尚未在 `/hme/list` 中出现的非阻塞观察列表（用于后续同步延迟出现时正确标为 `unused`）。
    #[serde(default)]
    pub recent_submitted: Vec<PendingCreateIntent>,
    #[serde(default)]
    pub pending_delete: Option<PendingDeleteIntent>,
    /// 近期已确认永久删除的邮箱墓碑，避免滞后 `/hme/list` 响应将其重新复活为 `unknown` 随后转成 `missing`。
    #[serde(default)]
    pub recent_deleted: Vec<RecentDeletedEmail>,
    #[serde(default)]
    pub emails: Vec<IcloudEmailDto>,
    #[serde(default)]
    pub history: Vec<IcloudHistoryEntryDto>,
}

fn default_raw_config_value() -> Value {
    serde_json::to_value(IcloudStoredConfig::default()).unwrap_or(Value::Null)
}

fn default_status() -> String {
    "not_logged_in".into()
}

impl Default for IcloudStoredData {
    fn default() -> Self {
        Self {
            version: 2,
            account_key: None,
            config: default_raw_config_value(),
            status: "not_logged_in".into(),
            next_run_at: None,
            cooldown_until: None,
            last_sync_at: None,
            last_message: String::new(),
            failures: 0,
            attempts: Vec::new(),
            pending_create: None,
            recent_submitted: Vec::new(),
            pending_delete: None,
            recent_deleted: Vec::new(),
            emails: Vec::new(),
            history: Vec::new(),
        }
    }
}

impl IcloudStoredData {
    /// 解析存储配置：
    /// - `version < 2`（引入全局配置前的旧账号）：保留原有具体参数，缺失 `mode`/`batchSize` 回退到 `"single"` / `5`，`maxEmailCount` 继承全局；
    /// - `version >= 2`：`null` 或缺失的策略字段按 `None`（沿用全局）解析。
    pub fn parsed_config(&self) -> IcloudStoredConfig {
        let mut obj = self.config.as_object().cloned().unwrap_or_default();
        if self.version < 2 {
            if !obj.contains_key("mode") {
                obj.insert("mode".into(), Value::String("single".into()));
            }
            if !obj.contains_key("batchSize") {
                obj.insert("batchSize".into(), Value::from(5u32));
            }
        }
        if !obj.contains_key("site") {
            obj.insert("site".into(), Value::String(default_icloud_site()));
        }
        let val = Value::Object(obj);
        validate_icloud_config(&val, None).unwrap_or_else(|_| {
            // 其他策略字段损坏也不能让绑定账号静默切换到直连。
            let mut cfg = IcloudStoredConfig::default();
            if let Some(id) = val.get("proxyId").filter(|v| !v.is_null()) {
                cfg.proxy_id = Some(id.as_str().unwrap_or_default().trim().to_owned());
            }
            cfg
        })
    }

    pub fn effective_config(&self, global: &IcloudGlobalConfig) -> IcloudEffectiveConfig {
        self.parsed_config().resolve(global)
    }

    pub fn set_config(&mut self, cfg: &IcloudStoredConfig) {
        self.version = self.version.max(2);
        if let Ok(v) = serde_json::to_value(cfg) {
            self.config = v;
        }
    }

    pub fn prune_recent_submitted(&mut self, now: i64) {
        let cutoff = now.saturating_sub(RECENT_SUBMITTED_TTL_MS);
        self.recent_submitted.retain(|item| item.at >= cutoff);
        if self.recent_submitted.len() > MAX_RECENT_SUBMITTED {
            self.recent_submitted.truncate(MAX_RECENT_SUBMITTED);
        }
    }

    pub fn remember_recent_submitted(&mut self, intent: PendingCreateIntent, now: i64) {
        self.prune_recent_submitted(now);
        self.recent_submitted
            .retain(|item| !item.email.eq_ignore_ascii_case(&intent.email));
        self.recent_submitted.insert(0, intent);
        if self.recent_submitted.len() > MAX_RECENT_SUBMITTED {
            self.recent_submitted.truncate(MAX_RECENT_SUBMITTED);
        }
    }

    pub fn prune_recent_deleted(&mut self, now: i64) {
        let cutoff = now.saturating_sub(RECENT_DELETED_TTL_MS);
        self.recent_deleted.retain(|item| item.at >= cutoff);
        if self.recent_deleted.len() > MAX_RECENT_DELETED {
            self.recent_deleted.truncate(MAX_RECENT_DELETED);
        }
    }

    pub fn remember_recent_deleted(&mut self, id: String, email: String, now: i64) {
        self.prune_recent_deleted(now);
        self.recent_deleted.retain(|item| {
            !(!id.is_empty() && item.id == id) && !item.email.eq_ignore_ascii_case(&email)
        });
        self.recent_deleted
            .insert(0, RecentDeletedEmail { id, email, at: now });
        if self.recent_deleted.len() > MAX_RECENT_DELETED {
            self.recent_deleted.truncate(MAX_RECENT_DELETED);
        }
    }

    pub fn filter_out_recent_deleted(&self, emails: &mut Vec<IcloudEmailDto>) {
        filter_emails_by_recent_deleted(&self.recent_deleted, emails);
    }

    pub fn remove_recent_deleted_from_local(&mut self) {
        filter_emails_by_recent_deleted(&self.recent_deleted, &mut self.emails);
    }
}

fn filter_emails_by_recent_deleted(
    recent_deleted: &[RecentDeletedEmail],
    emails: &mut Vec<IcloudEmailDto>,
) {
    if recent_deleted.is_empty() || emails.is_empty() {
        return;
    }
    let ids: HashSet<&str> = recent_deleted
        .iter()
        .map(|item| item.id.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    let addrs: HashSet<String> = recent_deleted
        .iter()
        .map(|item| item.email.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    emails.retain(|row| {
        !ids.contains(row.id.as_str()) && !addrs.contains(&row.email.trim().to_ascii_lowercase())
    });
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn ms_to_iso(ms: Option<i64>) -> Option<String> {
    let ms = ms?;
    let nanos = (ms as i128) * 1_000_000;
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
}

pub fn iso_to_ms(iso: &str) -> Option<i64> {
    OffsetDateTime::parse(iso, &Rfc3339)
        .ok()
        .map(|dt| (dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn parse_bounded_u32(v: &Value, min: u32, max: u32) -> Option<u32> {
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).ok().filter(|n| (min..=max).contains(n));
    }
    let f = v.as_f64()?;
    if !f.is_finite() || f.fract() != 0.0 || f < f64::from(min) || f > f64::from(max) {
        return None;
    }
    Some(f as u32)
}

pub(super) fn validate_icloud_proxy_id(raw: &str) -> Result<String, IcloudError> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(IcloudError::new("validation", "请选择有效的出口节点"));
    }
    Ok(id.to_owned())
}

/// 校验全局 iCloud 申请配置（`mode`/`batchSize`/`intervalMinutes` 必填；`maxEmailCount` 为 `null` 表示不限制，否则为 `1..=100000`）。
pub fn validate_icloud_global_config(
    raw: &Value,
    previous: Option<&IcloudGlobalConfig>,
) -> Result<IcloudGlobalConfig, IcloudError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| IcloudError::new("validation", "iCloud 全局配置必须是对象"))?;
    let defaults = IcloudGlobalConfig::default();
    let mode = match obj.get("mode") {
        None => previous
            .map(|p| p.mode.clone())
            .unwrap_or_else(|| defaults.mode.clone()),
        Some(v) => v
            .as_str()
            .filter(|s| matches!(*s, "single" | "batch" | "until_limit"))
            .map(ToString::to_string)
            .ok_or_else(|| {
                IcloudError::new("validation", "mode 必须是 single、batch 或 until_limit")
            })?,
    };
    let batch_size = match obj.get("batchSize") {
        None => previous
            .map(|p| p.batch_size)
            .unwrap_or(defaults.batch_size),
        Some(v) => parse_bounded_u32(v, 1, 5)
            .ok_or_else(|| IcloudError::new("validation", "batchSize 必须是 1 到 5 的整数"))?,
    };
    let interval_minutes = match obj.get("intervalMinutes") {
        None => previous
            .map(|p| p.interval_minutes)
            .unwrap_or(defaults.interval_minutes),
        Some(v) => parse_bounded_u32(v, 1, 1440).ok_or_else(|| {
            IcloudError::new("validation", "intervalMinutes 必须是 1 到 1440 的整数")
        })?,
    };
    let max_email_count = match obj.get("maxEmailCount") {
        None => previous.and_then(|p| p.max_email_count),
        Some(Value::Null) => None,
        Some(v) => Some(
            parse_bounded_u32(v, 1, MAX_ICLOUD_EMAIL_CAP).ok_or_else(|| {
                IcloudError::new(
                    "validation",
                    format!(
                        "单账号邮箱上限必须是 1 到 {MAX_ICLOUD_EMAIL_CAP} 的整数，或留空表示不限制"
                    ),
                )
            })?,
        ),
    };
    Ok(IcloudGlobalConfig {
        mode,
        batch_size,
        interval_minutes,
        max_email_count,
    })
}

/// 校验单账号配置：
/// - 策略字段（`mode`/`batchSize`/`intervalMinutes`/`maxEmailCount`）省略保留原覆盖，显式 `null` 恢复沿用全局；
/// - `maxEmailCount` 为 `0` 表示单账号显式覆盖为不限制，`1..=100000` 为单账号上限；
/// - 省略 `proxyId` 保留原绑定，显式 `null` 才解除绑定。
pub fn validate_icloud_config(
    raw: &Value,
    previous: Option<&IcloudStoredConfig>,
) -> Result<IcloudStoredConfig, IcloudError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| IcloudError::new("validation", "iCloud 配置必须是对象"))?;
    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| IcloudError::new("validation", "enabled 必须是布尔值"))?;
    let mode = match obj.get("mode") {
        None => previous.and_then(|p| p.mode.clone()),
        Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| matches!(*s, "single" | "batch" | "until_limit"))
                .map(ToString::to_string)
                .ok_or_else(|| {
                    IcloudError::new("validation", "mode 必须是 single、batch 或 until_limit")
                })?,
        ),
    };
    let batch_size = match obj.get("batchSize") {
        None => previous.and_then(|p| p.batch_size),
        Some(Value::Null) => None,
        Some(v) => Some(
            parse_bounded_u32(v, 1, 5)
                .ok_or_else(|| IcloudError::new("validation", "batchSize 必须是 1 到 5 的整数"))?,
        ),
    };
    let interval_minutes = match obj.get("intervalMinutes") {
        None => previous.and_then(|p| p.interval_minutes),
        Some(Value::Null) => None,
        Some(v) => Some(parse_bounded_u32(v, 1, 1440).ok_or_else(|| {
            IcloudError::new("validation", "intervalMinutes 必须是 1 到 1440 的整数")
        })?),
    };
    let max_email_count =
        match obj.get("maxEmailCount") {
            None => previous.and_then(|p| p.max_email_count),
            Some(Value::Null) => None,
            Some(v) => Some(
                parse_bounded_u32(v, 0, MAX_ICLOUD_EMAIL_CAP).ok_or_else(|| {
                    IcloudError::new(
                "validation",
                format!("单账号邮箱上限必须是 0 到 {MAX_ICLOUD_EMAIL_CAP} 的整数，或留空沿用全局"),
            )
                })?,
            ),
        };
    let raw_label = obj
        .get("label")
        .and_then(Value::as_str)
        .ok_or_else(|| IcloudError::new("validation", "固定标签必填，最多 100 个字符"))?;
    let trimmed_label = raw_label.trim();
    if trimmed_label.is_empty() || raw_label.encode_utf16().count() > 100 {
        return Err(IcloudError::new(
            "validation",
            "固定标签必填，最多 100 个字符",
        ));
    }
    let label = trimmed_label.to_string();
    let note = match obj.get("note") {
        None | Some(Value::Null) => String::new(),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| IcloudError::new("validation", "固定备注必须是字符串"))?;
            if s.encode_utf16().count() > 1000 {
                return Err(IcloudError::new(
                    "validation",
                    "固定 iCloud 备注最多 1000 个字符",
                ));
            }
            s.to_string()
        }
    };
    let network_mode = obj
        .get("networkMode")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "direct" | "inherit" | "system"))
        .map(ToString::to_string)
        .ok_or_else(|| {
            IcloudError::new("validation", "networkMode 必须是 direct、inherit 或 system")
        })?;
    let proxy_id = match obj.get("proxyId") {
        None => previous.and_then(|p| p.proxy_id.clone()),
        Some(Value::Null) => None,
        Some(v) => Some(validate_icloud_proxy_id(v.as_str().ok_or_else(|| {
            IcloudError::new("validation", "proxyId 必须是节点 ID 或 null")
        })?)?),
    };
    let site = match obj.get("site") {
        None | Some(Value::Null) => previous
            .map(|p| p.site.clone())
            .unwrap_or_else(default_icloud_site),
        Some(v) => v
            .as_str()
            .ok_or_else(|| IcloudError::new("validation", "site 必须是 cn 或 global"))
            .and_then(validate_icloud_site)?,
    };

    Ok(IcloudStoredConfig {
        enabled,
        mode,
        batch_size,
        interval_minutes,
        max_email_count,
        label,
        note,
        network_mode,
        proxy_id,
        site,
    })
}

/// 统计云端现存邮箱总数（活跃 + 已停用，排除云端已不存在的 `missing` 记录）。
pub fn count_cloud_emails(emails: &[IcloudEmailDto]) -> usize {
    emails
        .iter()
        .filter(|row| row.remote_state != "missing")
        .count()
}

/// 计算距离单账号邮箱上限的剩余可申请数量（`None` 表示不限制）。
pub fn remaining_email_capacity(
    emails: &[IcloudEmailDto],
    max_email_count: Option<u32>,
) -> Option<usize> {
    let cap = max_email_count? as usize;
    Some(cap.saturating_sub(count_cloud_emails(emails)))
}

/// 判断账号当前云端邮箱总数是否已达到或超过单账号邮箱上限。
pub fn is_email_cap_reached(emails: &[IcloudEmailDto], max_email_count: Option<u32>) -> bool {
    remaining_email_capacity(emails, max_email_count).is_some_and(|rem| rem == 0)
}

/// 校验并归一化 iCloud 账号显示名称（非空、去首尾空白、最多 100 字符）。
pub fn validate_icloud_display_name(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::validation("iCloud 账号名称不能为空"));
    }
    if trimmed.chars().count() > 100 {
        return Err(CoreError::validation("iCloud 账号名称不能超过 100 个字符"));
    }
    Ok(trimmed.to_string())
}

/// 整批校验待删除邮箱列表（1..=5000 个合法邮箱，按小写去重并保持顺序）。
pub fn validate_delete_emails(emails: &[String]) -> Result<Vec<String>, IcloudError> {
    if emails.is_empty() || emails.len() > MAX_DELETE_BATCH {
        return Err(IcloudError::new(
            "validation",
            format!("待删除邮箱数量需在 1 到 {MAX_DELETE_BATCH} 之间"),
        ));
    }
    let mut seen = HashSet::with_capacity(emails.len());
    let mut out = Vec::with_capacity(emails.len());
    for raw in emails {
        let normalized = raw.trim().to_ascii_lowercase();
        if !EMAIL_RE.is_match(&normalized) {
            return Err(IcloudError::new(
                "validation",
                format!("待删除邮箱格式无效：{raw}"),
            ));
        }
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    if out.is_empty() {
        return Err(IcloudError::new("validation", "请至少提供一个待删除邮箱"));
    }
    Ok(out)
}

/// 按显式区域（`cn` / `global`）与 `dsid` 计算 Apple 账号防混用指纹：`SHA-256("{region}:{dsid}")`。
pub fn compute_account_key_for_region(region: &str, dsid: &str) -> String {
    let normalized_region = if region.eq_ignore_ascii_case("cn") {
        "cn"
    } else {
        "global"
    };
    let input = format!("{normalized_region}:{dsid}");
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// 计算 Apple 账号防混用指纹：`SHA-256("cn:<dsid>" | "global:<dsid>")`。
pub fn compute_account_key(hostname: &str, dsid: &str) -> String {
    let lower = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    let region = if lower.ends_with(".cn") {
        "cn"
    } else {
        "global"
    };
    compute_account_key_for_region(region, dsid)
}

/// 计算同一 Apple ID（同一 `dsid`）在 `icloud.com.cn` 与 `icloud.com` 之间的等价指纹。
///
/// 同一 Apple ID 在两个站点返回的 `dsid` 相同，但历史落盘的 `accountKey` 把站点区域拼入了哈希；
/// 通过对侧区域的等价指纹校验，可允许同一 Apple ID 在中国大陆版与国际版间平滑切换，同时继续严格拦截不同 `dsid` 的账号混用。
pub fn compute_equivalent_account_keys(hostname: &str, dsid: &str) -> Vec<String> {
    let lower = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    let alt_region = if lower.ends_with(".cn") {
        "global"
    } else {
        "cn"
    };
    vec![compute_account_key_for_region(alt_region, dsid)]
}

/// 严格校验并解析 iCloud `/hme/list` JSON 响应（不完整/重复 ID/异常字段直接抛 `format` 错误）。
pub fn parse_icloud_list(body: &Value) -> Result<Vec<IcloudEmailDto>, IcloudError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(IcloudError::new("format", "iCloud 列表响应格式无效"));
    }
    let arr = body
        .pointer("/result/hmeEmails")
        .and_then(Value::as_array)
        .ok_or_else(|| IcloudError::new("format", "iCloud 列表响应缺少 hmeEmails"))?;

    let mut seen_ids = HashSet::with_capacity(arr.len());
    let mut seen_emails = HashSet::with_capacity(arr.len());
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项格式无效"))?;
        let id = obj
            .get("anonymousId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 200)
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项缺少有效 anonymousId"))?
            .to_string();
        if !seen_ids.insert(id.clone()) {
            return Err(IcloudError::new("format", "iCloud 列表包含重复的邮箱 ID"));
        }
        let email = obj
            .get("hme")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.len() <= 320 && EMAIL_RE.is_match(s))
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项包含无效邮箱地址"))?
            .to_string();
        if !seen_emails.insert(email.to_ascii_lowercase()) {
            return Err(IcloudError::new("format", "iCloud 列表包含重复的邮箱地址"));
        }
        let is_active = obj
            .get("isActive")
            .and_then(Value::as_bool)
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项 isActive 类型无效"))?;
        let create_ts = obj
            .get("createTimestamp")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项 createTimestamp 无效"))?;
        let created_at = ms_to_iso(Some(create_ts as i64))
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项创建时间超出范围"))?;
        let label = obj
            .get("label")
            .and_then(Value::as_str)
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项 label 类型无效"))?
            .to_string();
        let cloud_note = obj
            .get("note")
            .and_then(Value::as_str)
            .ok_or_else(|| IcloudError::new("format", "iCloud 列表项 note 类型无效"))?
            .to_string();

        out.push(IcloudEmailDto {
            id,
            email,
            label,
            cloud_note,
            local_note: String::new(),
            usage: "unknown".into(),
            remote_state: if is_active { "active" } else { "inactive" }.into(),
            created_at,
        });
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(out)
}

/// 合并远端列表与本地元数据：保留 `localNote` / `usage`，仅将刚确认创建的地址标为 `unused`，远端消失项标为 `missing`。
pub fn merge_icloud_emails(
    existing: &[IcloudEmailDto],
    remote: &[IcloudEmailDto],
    created_email: Option<&str>,
) -> Vec<IcloudEmailDto> {
    let mut created_set = HashSet::new();
    if let Some(email) = created_email {
        let low = email.trim().to_ascii_lowercase();
        if !low.is_empty() {
            created_set.insert(low);
        }
    }
    merge_icloud_emails_with_created(existing, remote, &created_set)
}

/// 合并远端列表与本地元数据，支持同时识别多个由本软件提交（含延迟同步出现）的新邮箱并标为 `unused`。
pub fn merge_icloud_emails_with_created(
    existing: &[IcloudEmailDto],
    remote: &[IcloudEmailDto],
    created_emails_lower: &HashSet<String>,
) -> Vec<IcloudEmailDto> {
    let prev_by_id: HashMap<&str, &IcloudEmailDto> =
        existing.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut remote_ids = HashSet::with_capacity(remote.len());
    let mut merged = Vec::with_capacity(remote.len().max(existing.len()));

    for row in remote {
        remote_ids.insert(row.id.as_str());
        let prev = prev_by_id.get(row.id.as_str()).copied();
        let is_just_created = created_emails_lower.contains(&row.email.to_ascii_lowercase());
        let usage = match prev {
            Some(p) => p.usage.clone(),
            None if is_just_created => "unused".into(),
            None => "unknown".into(),
        };
        let local_note = prev.map(|p| p.local_note.clone()).unwrap_or_default();
        merged.push(IcloudEmailDto {
            id: row.id.clone(),
            email: row.email.clone(),
            label: row.label.clone(),
            cloud_note: row.cloud_note.clone(),
            local_note,
            usage,
            remote_state: row.remote_state.clone(),
            created_at: row.created_at.clone(),
        });
    }

    for prev in existing {
        if !remote_ids.contains(prev.id.as_str()) {
            let mut missing = prev.clone();
            missing.remote_state = "missing".into();
            merged.push(missing);
        }
    }

    merged.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    merged
}

/// 解析 HTTP `Retry-After`（支持秒数与 HTTP Date，沿用旧版 1 分钟下限）。
pub fn retry_after_time(raw: Option<&str>, now: i64) -> Option<i64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(seconds) = text.parse::<f64>() {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some((now + (seconds * 1_000.0) as i64).max(now + MIN_RETRY_AFTER_MS));
        }
    }
    if let Ok(dt) = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc2822) {
        let ms = (dt.unix_timestamp_nanos() / 1_000_000) as i64;
        return Some(ms.max(now + MIN_RETRY_AFTER_MS));
    }
    None
}

/// 分类 iCloud HME 接口失败（严格对齐 `src/icloud/model.js:classifyIcloudFailure`）：
/// - `401 / 403 / 421 / 450` -> `auth`
/// - `429` -> `rate_limit`（尊重有效 `Retry-After` 且设 1 分钟下限，缺失或无效回退 1 小时）
/// - JSON `error.errorCode == "-41015"` 或限额文案 -> `limit`（冷却至少 1 小时或更长 `Retry-After`）
/// - 绝不把普通 503 通用重试文案或用户自定义标签/备注文本误判为限额。
pub fn classify_icloud_failure(
    status: Option<u16>,
    body: Option<&Value>,
    retry_after: Option<&str>,
    now: i64,
) -> Option<IcloudError> {
    classify_icloud_failure_for_action(None, status, body, retry_after, now)
}

fn format_limit_detail(err_code: &str, reason_str: &str) -> String {
    let code = err_code.trim();
    let trimmed_reason = reason_str.trim();
    let short_reason: String = if trimmed_reason.chars().count() > 120 {
        let mut s: String = trimmed_reason.chars().take(120).collect();
        s.push('…');
        s
    } else {
        trimmed_reason.to_string()
    };
    match (code.is_empty(), short_reason.is_empty()) {
        (false, false) => format!("{code}：{short_reason}"),
        (false, true) => code.to_string(),
        (true, false) => short_reason,
        (true, true) => "-41015".to_string(),
    }
}

/// 按具体 HME 动作（`list` / `generate` / `reserve` / `deactivate` / `delete`）分类失败，
/// 区分创建限额与停用/删除限流并保留 Apple 原始错误码与原因文案。
pub fn classify_icloud_failure_for_action(
    action: Option<&str>,
    status: Option<u16>,
    body: Option<&Value>,
    retry_after: Option<&str>,
    now: i64,
) -> Option<IcloudError> {
    if let Some(code) = status {
        if matches!(code, 401 | 403 | 421 | 450) {
            return Some(IcloudError::new(
                "auth",
                "iCloud 登录已失效或需要重新验证，请打开 iCloud 浏览器手动登录",
            ));
        }
        if code == 429 {
            let retry_at = retry_after_time(retry_after, now).unwrap_or(now + HOUR_MS);
            let msg = match action {
                Some("deactivate") => "iCloud 停用邮箱请求过于频繁（429），已进入冷却等待",
                Some("delete") => "iCloud 删除邮箱请求过于频繁（429），已进入冷却等待",
                Some("list") => "iCloud 同步列表请求过于频繁（429），已进入冷却等待",
                _ => "iCloud 提示请求过于频繁（429），已进入冷却等待",
            };
            return Some(IcloudError::with_retry_at(
                "rate_limit",
                msg,
                Some(retry_at),
            ));
        }
    }

    if let Some(val) = body {
        let success = val.get("success").and_then(Value::as_bool);
        let err_obj = val.get("error");
        let reason_str = val
            .get("reason")
            .and_then(Value::as_str)
            .or_else(|| err_obj.and_then(|e| e.get("errorMessage").and_then(Value::as_str)))
            .or_else(|| err_obj.and_then(|e| e.get("message").and_then(Value::as_str)))
            .or_else(|| val.get("errorMessage").and_then(Value::as_str))
            .unwrap_or("");
        let err_code = err_obj
            .and_then(|e| e.get("errorCode"))
            .or_else(|| val.get("errorCode"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();

        let body_retry_secs = err_obj
            .and_then(|e| e.get("retryAfter"))
            .or_else(|| val.get("retryAfter"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|s| now + (s * 1_000.0) as i64);

        let is_delete_action = matches!(action, Some("deactivate" | "delete"));
        let effective_retry = if is_delete_action {
            // 删除/停用接口：若服务端明确给出 >= 60s 的 Retry-After 或 retryAfter 则尊重之，否则回退 1 小时
            retry_after_time(retry_after, now)
                .or_else(|| body_retry_secs.filter(|&t| t >= now + MIN_RETRY_AFTER_MS))
                .unwrap_or(now + HOUR_MS)
        } else {
            retry_after_time(retry_after, now)
                .or(body_retry_secs)
                .map(|t| t.max(now + HOUR_MS))
                .unwrap_or(now + HOUR_MS)
        };

        if err_code == "-41015" || LIMIT_TEXT_RE.is_match(reason_str) {
            let detail = format_limit_detail(&err_code, reason_str);
            let msg = match action {
                Some("deactivate") => {
                    format!("iCloud 停用邮箱触发频率限额（{detail}），已进入冷却等待")
                }
                Some("delete") => {
                    format!("iCloud 删除邮箱触发频率限额（{detail}），已进入冷却等待")
                }
                Some("list") => {
                    format!("iCloud 同步列表触发频率限额（{detail}），已进入冷却等待")
                }
                _ => {
                    if err_code == "-41015" {
                        "iCloud 已达到每小时创建限额（-41015），已进入冷却等待".to_string()
                    } else {
                        format!("iCloud 已达到创建限额（{detail}），已进入冷却等待")
                    }
                }
            };
            return Some(IcloudError::with_retry_at(
                "limit",
                msg,
                Some(effective_retry),
            ));
        }

        if success == Some(false) {
            let msg = if !reason_str.trim().is_empty() && !err_code.is_empty() {
                format!("iCloud 拒绝了请求（{err_code}）：{}", reason_str.trim())
            } else if !reason_str.trim().is_empty() {
                format!("iCloud 拒绝了请求：{}", reason_str.trim())
            } else if !err_code.is_empty() {
                format!("iCloud 返回错误（{err_code}）")
            } else {
                "iCloud 服务暂时拒绝了操作，请稍后重试".into()
            };
            return Some(IcloudError::new("service", msg));
        }
    }

    if let Some(code) = status {
        if code >= 400 {
            return Some(IcloudError::new(
                "service",
                format!("iCloud 服务返回 HTTP {code}"),
            ));
        }
    }

    None
}

/// 按生效申请模式计算本地允许的下一次创建时间戳（ms）：
/// - 始终尊重服务端 `cooldownUntil`；
/// - `single` / `batch` 模式受本地滚动 1 小时 5 次上限约束；`until_limit` 仅尊重服务端冷却。
pub fn next_allowed_create_with_mode(data: &IcloudStoredData, mode: &str, now: i64) -> i64 {
    let mut allowed = data.cooldown_until.filter(|&c| c > now).unwrap_or(0);
    if mode != "until_limit" {
        let mut recent: Vec<i64> = data
            .attempts
            .iter()
            .copied()
            .filter(|&at| at > now - HOUR_MS)
            .collect();
        recent.sort_unstable();
        if recent.len() >= ROLLING_CAP_PER_HOUR {
            let fifth_from_end = recent[recent.len() - ROLLING_CAP_PER_HOUR];
            allowed = allowed.max(fifth_from_end + HOUR_MS + 1_000);
        }
    }
    allowed
}

/// 兼容无全局配置入参的调用（按默认全局配置解析模式）。
pub fn next_allowed_create(data: &IcloudStoredData, now: i64) -> i64 {
    let eff = data.effective_config(&IcloudGlobalConfig::default());
    next_allowed_create_with_mode(data, &eff.mode, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_delete_emails_and_deduplicates_case_insensitively() {
        let res = validate_delete_emails(&[
            " Old@example.com ".into(),
            "old@example.com".into(),
            "two@icloud.com".into(),
        ])
        .unwrap();
        assert_eq!(res, vec!["old@example.com", "two@icloud.com"]);

        assert!(validate_delete_emails(&[]).is_err());
        assert!(validate_delete_emails(&["bad address".into()]).is_err());
        let max_allowed = (0..MAX_DELETE_BATCH)
            .map(|i| format!("u{i}@example.com"))
            .collect::<Vec<_>>();
        assert_eq!(
            validate_delete_emails(&max_allowed).unwrap().len(),
            MAX_DELETE_BATCH
        );
        let too_many = vec!["a@example.com".to_string(); MAX_DELETE_BATCH + 1];
        assert!(validate_delete_emails(&too_many).is_err());
    }

    #[test]
    fn classifies_41015_and_429_and_auth_and_account_key() {
        let now = 1_760_000_000_000i64;
        let err_41015 = classify_icloud_failure(
            Some(200),
            Some(&json!({
                "success": false,
                "error": { "errorCode": "-41015", "errorMessage": "limit reached", "retryAfter": 2 }
            })),
            None,
            now,
        )
        .unwrap();
        assert_eq!(err_41015.kind, "limit");
        assert!(err_41015.retry_at.unwrap() >= now + HOUR_MS);

        let err_429 = classify_icloud_failure(Some(429), None, Some("7200"), now).unwrap();
        assert_eq!(err_429.kind, "rate_limit");
        assert_eq!(err_429.retry_at, Some(now + 2 * HOUR_MS));

        // 429 尊重有效 Retry-After（含 1 分钟下限），缺失或非法时回退 1 小时
        let err_429_300 = classify_icloud_failure(Some(429), None, Some("300"), now).unwrap();
        assert_eq!(err_429_300.kind, "rate_limit");
        assert_eq!(err_429_300.retry_at, Some(now + 300_000));

        let err_429_short = classify_icloud_failure(Some(429), None, Some("10"), now).unwrap();
        assert_eq!(err_429_short.retry_at, Some(now + 60_000));

        let err_429_missing = classify_icloud_failure(Some(429), None, None, now).unwrap();
        assert_eq!(err_429_missing.retry_at, Some(now + HOUR_MS));

        // 普通 503 中英文通用重试文案归为 service，不触发配额冷却
        for msg in [
            "Something went wrong. Please try again later.",
            "服务暂时不可用，请稍后再试",
        ] {
            let err_503 = classify_icloud_failure(
                Some(503),
                Some(&json!({
                    "success": false,
                    "error": { "errorMessage": msg }
                })),
                None,
                now,
            )
            .unwrap();
            assert_eq!(err_503.kind, "service", "普通重试文案不应误判为限额：{msg}");
            assert!(err_503.retry_at.is_none());
        }

        // 标签 100 / 备注 1000 UTF-16 码元校验契约
        let valid_cfg = validate_icloud_config(
            &json!({
                "enabled": false,
                "mode": "single",
                "batchSize": 1,
                "intervalMinutes": 60,
                "label": "a".repeat(100),
                "note": "n".repeat(1000),
                "networkMode": "system"
            }),
            None,
        )
        .unwrap();
        assert!(!valid_cfg.enabled);
        assert_eq!(valid_cfg.label.len(), 100);
        assert_eq!(valid_cfg.note.len(), 1000);
        assert!(validate_icloud_config(
            &json!({
                "enabled": false,
                "mode": "single",
                "batchSize": 1,
                "intervalMinutes": 60,
                "label": "a".repeat(101),
                "note": "",
                "networkMode": "direct"
            }),
            None,
        )
        .is_err());
        assert!(validate_icloud_config(
            &json!({
                "enabled": false,
                "mode": "single",
                "batchSize": 1,
                "intervalMinutes": 60,
                "label": "😀".repeat(51), // 102 UTF-16 code units
                "note": "",
                "networkMode": "direct"
            }),
            None,
        )
        .is_err());
        assert!(validate_icloud_config(
            &json!({
                "enabled": false,
                "mode": "single",
                "batchSize": 1,
                "intervalMinutes": 60,
                "label": "G",
                "note": "n".repeat(1001),
                "networkMode": "direct"
            }),
            None,
        )
        .is_err());

        let err_auth = classify_icloud_failure(Some(401), None, None, now).unwrap();
        assert_eq!(err_auth.kind, "auth");

        let k_cn = compute_account_key("p203-maildomainws.icloud.com.cn", "123");
        let k_global = compute_account_key("p203-maildomainws.icloud.com", "123");
        assert_ne!(k_cn, k_global);
        assert_eq!(k_cn.len(), 64);
        assert_eq!(
            compute_account_key("P203-MAILDOMAINWS.ICLOUD.COM.CN.", "123"),
            k_cn
        );
        assert_eq!(
            compute_equivalent_account_keys("p203-maildomainws.icloud.com.cn", "123"),
            vec![k_global.clone()]
        );
        assert_eq!(
            compute_equivalent_account_keys("p203-maildomainws.icloud.com", "123"),
            vec![k_cn.clone()]
        );
        assert!(
            !compute_equivalent_account_keys("p203-maildomainws.icloud.com.cn", "456")
                .contains(&k_global)
        );
    }

    #[test]
    fn parses_list_and_merges_local_metadata() {
        let body = json!({
            "success": true,
            "result": {
                "hmeEmails": [
                    {
                        "anonymousId": "id1",
                        "hme": "a@icloud.com",
                        "label": "G",
                        "note": "云端",
                        "isActive": true,
                        "createTimestamp": 1792600000000.0
                    }
                ]
            }
        });
        let rows = parse_icloud_list(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remote_state, "active");
        assert_eq!(rows[0].usage, "unknown");

        let mut existing = rows.clone();
        existing[0].local_note = "本地备注".into();
        existing[0].usage = "used".into();
        let merged = merge_icloud_emails(&existing, &[], None);
        assert_eq!(merged[0].remote_state, "missing");
        assert_eq!(merged[0].local_note, "本地备注");
        assert_eq!(merged[0].usage, "used");
    }

    #[test]
    fn parse_icloud_list_rejects_missing_label_note_and_duplicate_emails() {
        let missing_label = json!({
            "success": true,
            "result": {
                "hmeEmails": [{
                    "anonymousId": "id1",
                    "hme": "a@icloud.com",
                    "note": "",
                    "isActive": true,
                    "createTimestamp": 1792600000000.0
                }]
            }
        });
        assert!(parse_icloud_list(&missing_label).is_err());

        let bad_note = json!({
            "success": true,
            "result": {
                "hmeEmails": [{
                    "anonymousId": "id1",
                    "hme": "a@icloud.com",
                    "label": "G",
                    "note": 123,
                    "isActive": true,
                    "createTimestamp": 1792600000000.0
                }]
            }
        });
        assert!(parse_icloud_list(&bad_note).is_err());

        let dup_email = json!({
            "success": true,
            "result": {
                "hmeEmails": [
                    {
                        "anonymousId": "id1",
                        "hme": "Dup@icloud.com",
                        "label": "G",
                        "note": "",
                        "isActive": true,
                        "createTimestamp": 1792600000000.0
                    },
                    {
                        "anonymousId": "id2",
                        "hme": "dup@icloud.com",
                        "label": "G",
                        "note": "",
                        "isActive": true,
                        "createTimestamp": 1792600001000.0
                    }
                ]
            }
        });
        assert!(parse_icloud_list(&dup_email).is_err());
    }

    #[test]
    fn validate_icloud_config_accepts_json_value_roundtrip_and_integral_floats() {
        // 模拟 Tauri 命令 core_icloud_save_config 的完整反序列化 -> 序列化链路
        let raw_ipc = json!({
            "enabled": true,
            "mode": "until_limit",
            "batchSize": 5,
            "intervalMinutes": 61,
            "label": "G",
            "note": "",
            "networkMode": "direct"
        });
        let dto: crate::dto::JsonValue = serde_json::from_value(raw_ipc).unwrap();
        let val = serde_json::to_value(&dto).unwrap();
        let cfg = validate_icloud_config(&val, None).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.mode.as_deref(), Some("until_limit"));
        assert_eq!(cfg.batch_size, Some(5));
        assert_eq!(cfg.interval_minutes, Some(61));
        assert_eq!(cfg.max_email_count, None);

        // 直接传入带小数位 0 的浮点整数（如 5.0 / 61.0）也应通过，非整数或越界必须拒绝
        let float_int = validate_icloud_config(
            &json!({
                "enabled": true,
                "mode": "batch",
                "batchSize": 5.0,
                "intervalMinutes": 61.0,
                "maxEmailCount": 750.0,
                "label": "G",
                "note": "",
                "networkMode": "direct"
            }),
            None,
        )
        .unwrap();
        assert_eq!(float_int.batch_size, Some(5));
        assert_eq!(float_int.interval_minutes, Some(61));
        assert_eq!(float_int.max_email_count, Some(750));

        // 单账号配置允许显式 null 清除覆盖以沿用全局；0 表示显式单账号不限制
        let cleared = validate_icloud_config(
            &json!({
                "enabled": true,
                "mode": null,
                "batchSize": null,
                "intervalMinutes": null,
                "maxEmailCount": null,
                "label": "G",
                "note": "",
                "networkMode": "direct"
            }),
            Some(&float_int),
        )
        .unwrap();
        assert_eq!(cleared.mode, None);
        assert_eq!(cleared.batch_size, None);
        assert_eq!(cleared.interval_minutes, None);
        assert_eq!(cleared.max_email_count, None);

        let unlimited_override = validate_icloud_config(
            &json!({
                "enabled": true,
                "maxEmailCount": 0,
                "label": "G",
                "note": "",
                "networkMode": "direct"
            }),
            Some(&cleared),
        )
        .unwrap();
        assert_eq!(unlimited_override.max_email_count, Some(0));
        let global_750 = IcloudGlobalConfig {
            mode: "batch".into(),
            batch_size: 4,
            interval_minutes: 45,
            max_email_count: Some(750),
        };
        assert_eq!(cleared.resolve(&global_750).max_email_count, Some(750));
        assert_eq!(
            unlimited_override.resolve(&global_750).max_email_count,
            None
        );

        for bad_batch in [json!(0), json!(6), json!(2.5), json!(-1.0), json!("5")] {
            let err = validate_icloud_config(
                &json!({
                    "enabled": true,
                    "mode": "batch",
                    "batchSize": bad_batch,
                    "intervalMinutes": 60,
                    "label": "G",
                    "note": "",
                    "networkMode": "direct"
                }),
                None,
            )
            .unwrap_err();
            assert_eq!(err.message, "batchSize 必须是 1 到 5 的整数");
        }

        for bad_interval in [json!(0.0), json!(1441.0), json!(15.5), json!("60")] {
            let err = validate_icloud_config(
                &json!({
                    "enabled": true,
                    "mode": "single",
                    "batchSize": 5,
                    "intervalMinutes": bad_interval,
                    "label": "G",
                    "note": "",
                    "networkMode": "direct"
                }),
                None,
            )
            .unwrap_err();
            assert_eq!(err.message, "intervalMinutes 必须是 1 到 1440 的整数");
        }

        // 全局配置中 mode / batchSize / intervalMinutes 不可为 null，maxEmailCount 可为 null 或 1..=100000
        let global_valid = validate_icloud_global_config(
            &json!({
                "mode": "batch",
                "batchSize": 5,
                "intervalMinutes": 60,
                "maxEmailCount": 750
            }),
            None,
        )
        .unwrap();
        assert_eq!(global_valid.mode, "batch");
        assert_eq!(global_valid.batch_size, 5);
        assert_eq!(global_valid.interval_minutes, 60);
        assert_eq!(global_valid.max_email_count, Some(750));
        assert_eq!(
            validate_icloud_global_config(&json!({ "maxEmailCount": null }), Some(&global_valid))
                .unwrap()
                .max_email_count,
            None
        );
        for bad_global in [
            json!({ "mode": null }),
            json!({ "batchSize": null }),
            json!({ "intervalMinutes": null }),
            json!({ "maxEmailCount": 0 }),
            json!({ "maxEmailCount": -1 }),
            json!({ "maxEmailCount": MAX_ICLOUD_EMAIL_CAP + 1 }),
        ] {
            assert!(validate_icloud_global_config(&bad_global, Some(&global_valid)).is_err());
        }
    }

    #[test]
    fn icloud_site_defaults_to_cn_preserves_previous_and_validates_values() {
        // 旧版 data_json 中不包含 site 字段时，默认回退为 cn
        let legacy: IcloudStoredData = serde_json::from_value(json!({
            "config": {
                "enabled": false,
                "mode": "single",
                "batchSize": 5,
                "intervalMinutes": 15,
                "label": "GptAccount",
                "note": "",
                "networkMode": "direct"
            }
        }))
        .unwrap();
        assert_eq!(legacy.parsed_config().site, "cn");
        assert_eq!(legacy.parsed_config().to_dto().site.as_deref(), Some("cn"));

        let global_cfg = validate_icloud_config(
            &json!({
                "enabled": false,
                "intervalMinutes": 15,
                "label": "US",
                "note": "",
                "networkMode": "direct",
                "site": "global"
            }),
            None,
        )
        .unwrap();
        assert_eq!(global_cfg.site, "global");

        // 省略 site 或传 null 时保留前值
        for patch_site in [None, Some(Value::Null)] {
            let mut body = json!({
                "enabled": true,
                "intervalMinutes": 30,
                "label": "US",
                "note": "",
                "networkMode": "direct"
            });
            if let Some(v) = patch_site {
                body.as_object_mut().unwrap().insert("site".into(), v);
            }
            let kept = validate_icloud_config(&body, Some(&global_cfg)).unwrap();
            assert_eq!(kept.site, "global");
        }

        for bad_site in [json!(""), json!("jp"), json!("CN"), json!(123)] {
            let err = validate_icloud_config(
                &json!({
                    "enabled": false,
                    "intervalMinutes": 15,
                    "label": "G",
                    "note": "",
                    "networkMode": "direct",
                    "site": bad_site
                }),
                None,
            )
            .unwrap_err();
            assert_eq!(err.kind, "validation");
        }
    }

    #[test]
    fn classifies_action_specific_rate_limit_messages_and_retry_after() {
        let now = 1_760_000_000_000i64;

        let deact_err = classify_icloud_failure_for_action(
            Some("deactivate"),
            Some(200),
            Some(&json!({
                "success": false,
                "error": { "errorCode": "-41015", "errorMessage": "Too many deactivate requests" }
            })),
            None,
            now,
        )
        .unwrap();
        assert_eq!(deact_err.kind, "limit");
        assert!(deact_err.message.contains("停用邮箱触发频率限额"));
        assert!(deact_err.message.contains("-41015"));
        assert!(deact_err.message.contains("Too many deactivate requests"));
        assert!(!deact_err.message.contains("创建限额"));
        assert_eq!(deact_err.retry_at, Some(now + HOUR_MS));

        let del_429 =
            classify_icloud_failure_for_action(Some("delete"), Some(429), None, Some("180"), now)
                .unwrap();
        assert_eq!(del_429.kind, "rate_limit");
        assert!(del_429.message.contains("删除邮箱请求过于频繁（429）"));
        assert_eq!(del_429.retry_at, Some(now + 180_000));

        // 删除接口若服务端明确给出 >= 60s 的 retryAfter，则尊重而不强拉到 1 小时
        let del_short_retry = classify_icloud_failure_for_action(
            Some("delete"),
            Some(200),
            Some(&json!({
                "success": false,
                "error": { "errorCode": "-41015", "retryAfter": 120 }
            })),
            None,
            now,
        )
        .unwrap();
        assert_eq!(del_short_retry.kind, "limit");
        assert!(del_short_retry.message.contains("删除邮箱触发频率限额"));
        assert_eq!(del_short_retry.retry_at, Some(now + 120_000));

        // 创建接口（reserve）遇 -41015 仍保持每小时创建限额提示与 1 小时冷却下限
        let reserve_err = classify_icloud_failure_for_action(
            Some("reserve"),
            Some(200),
            Some(&json!({
                "success": false,
                "error": { "errorCode": "-41015", "retryAfter": 120 }
            })),
            None,
            now,
        )
        .unwrap();
        assert_eq!(reserve_err.kind, "limit");
        assert!(reserve_err.message.contains("每小时创建限额（-41015）"));
        assert_eq!(reserve_err.retry_at, Some(now + HOUR_MS));

        let list_err = classify_icloud_failure_for_action(
            Some("list"),
            Some(200),
            Some(&json!({
                "success": false,
                "reason": "Rate limit exceeded"
            })),
            None,
            now,
        )
        .unwrap();
        assert_eq!(list_err.kind, "limit");
        assert!(list_err.message.contains("同步列表触发频率限额"));
        assert!(list_err.message.contains("Rate limit exceeded"));
    }
}
