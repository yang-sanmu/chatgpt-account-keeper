//! `keeper-core` 对外 DTO（唯一定义源，按需启用 `feature = "specta"` 供壳层导出 TS 绑定）。

use std::collections::BTreeMap;

pub use crate::do_pool::*;
pub use crate::vps::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::ApiError;
use crate::network::{
    LegacySubscriptionSummaryDto, MihomoInfoDto, NetworkConfigResultDto, ProxyNodeDto,
    ProxyStatusDto, ProxySubscriptionItemDto,
};

/// 与 JavaScript/JSON 数值精度完全对齐的通用 JSON 值（不暴露 64 位整型枚举给 TypeScript）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl Serialize for JsonValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Number(n) => {
                // JS 安全整数范围内的无小数数值按整数序列化，避免 `JsonValue -> serde_json::Value`
                // 往返时把整数 `5` 变成浮点 `5.0`，导致下游 `Value::as_u64/as_i64` 误判失败。
                const MAX_SAFE_INT: f64 = 9_007_199_254_740_991.0;
                if n.is_finite() && n.fract() == 0.0 && n.abs() <= MAX_SAFE_INT {
                    if *n >= 0.0 {
                        serializer.serialize_u64(*n as u64)
                    } else {
                        serializer.serialize_i64(*n as i64)
                    }
                } else {
                    serializer.serialize_f64(*n)
                }
            }
            Self::String(s) => serializer.serialize_str(s),
            Self::Array(arr) => arr.serialize(serializer),
            Self::Object(map) => map.serialize(serializer),
        }
    }
}

/// 反序列化三态可选字段：
/// - 字段缺失（配合 `#[serde(default)]`）-> `None`（保持原值）
/// - 显式 `null` -> `Some(None)`（清空为 NULL）
/// - 显式值 `v` -> `Some(Some(v))`（设置为新值）
pub fn deserialize_nullable_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum SwitchRule {
    Random,
    Sequential,
}

impl SwitchRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::Sequential => "sequential",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "sequential" => Self::Sequential,
            _ => Self::Random,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RotationState {
    pub current_set: Option<String>,
    pub windows_done: u32,
    pub windows_target: u32,
}

/// 对外公开的账号视图（与现有前端 `AccountResult` / `normalizeAccount` 保持字段对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountView {
    pub id: String,
    pub sort_order: i32,
    pub note: String,
    pub email: Option<String>,
    pub gpt_name: Option<String>,
    pub profile_name: String,
    pub profile_dir: String,
    pub group_id: Option<String>,
    pub enabled: bool,
    pub switch_rule: SwitchRule,
    pub min_windows: u32,
    pub max_windows: u32,
    pub rotation: RotationState,

    pub state: Option<String>,
    pub logged_in: bool,
    pub status_detail: Option<String>,
    pub checked_at: Option<String>,
    pub stale: bool,
    pub last_check_state: Option<String>,
    pub last_check_detail: Option<String>,
    pub confirmed_state: Option<String>,
    pub confirmed_at: Option<String>,
    pub consecutive_unknowns: u32,
    pub unknown_since: Option<String>,

    pub promo_eligibility: Option<String>,
    pub promo_checked_at: Option<String>,
    pub promo_stale: bool,
    pub promo_check_detail: Option<String>,

    pub plan_type: Option<String>,
    pub plan_checked_at: Option<String>,
    pub plan_check_detail: Option<String>,
    pub has_access_token: bool,
    pub access_token_expires_at: Option<String>,
    pub has_password: bool,
    pub has_totp_secret: bool,

    pub page_open: bool,
    pub rotation_current_set: Option<String>,
    pub rotation_windows_done: u32,
    pub rotation_windows_target: u32,

    pub group_name: Option<String>,
    pub proxy_id: Option<String>,
    pub proxy_name: Option<String>,
    pub proxy_missing: bool,

    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub running: bool,
    pub last_run_ok: Option<bool>,
    pub last_run_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CreateAccountInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub note: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub group_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub enabled: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub switch_rule: Option<SwitchRule>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub min_windows: Option<u32>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub max_windows: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountPatch {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub note: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub group_id: Option<Option<String>>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub enabled: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub switch_rule: Option<SwitchRule>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub min_windows: Option<u32>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub max_windows: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RemoveAccountResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub profile: Option<JsonValue>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RemoveAccountInput {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub profile_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct GroupDto {
    pub id: String,
    pub sort_order: i32,
    pub name: String,
    pub proxy_id: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub tz_manual: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CreateGroupInput {
    pub name: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub timezone: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct GroupPatch {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub proxy_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub timezone: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub locale: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RemoveGroupResult {
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AppSettingsDto {
    #[cfg_attr(feature = "specta", specta(type = u32))]
    pub interval_minutes: f64,
    #[cfg_attr(feature = "specta", specta(type = u32))]
    pub jitter_minutes: f64,
    pub headless: bool,
    #[cfg_attr(feature = "specta", specta(type = u32))]
    pub status_check_minutes: f64,
    pub status_check_on_startup: bool,
    pub status_check_enabled: bool,
    pub promo_check_enabled: bool,
    pub scheduled_promo_check_enabled: bool,
    #[cfg_attr(feature = "specta", specta(type = u32))]
    pub open_page_timeout_minutes: f64,
    pub profile_auto_clean_enabled: bool,
    pub scheduler_enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AppSettingsPatch {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<u32>))]
    pub interval_minutes: Option<f64>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<u32>))]
    pub jitter_minutes: Option<f64>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub headless: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<u32>))]
    pub status_check_minutes: Option<f64>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub status_check_on_startup: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub status_check_enabled: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub promo_check_enabled: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub scheduled_promo_check_enabled: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<u32>))]
    pub open_page_timeout_minutes: Option<f64>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub profile_auto_clean_enabled: Option<bool>,
}

/// 持久化任务记录（`operations` 表）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct OperationDto {
    pub id: String,
    pub kind: String,
    pub resource_id: Option<String>,
    pub state: String,
    pub stage: Option<String>,
    pub message: Option<String>,
    pub progress: Option<f64>,
    pub blocks_update: bool,
    pub started_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
    pub result: Option<JsonValue>,
    pub error: Option<ApiError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub effective_source: Option<String>,
}

/// 代理与网络完整状态快照（与前端 `ProxyStateResult` 形状严格对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CoreProxyStateDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub network: Option<NetworkConfigResultDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub subscriptions: Option<Vec<ProxySubscriptionItemDto>>,
    pub nodes: Vec<ProxyNodeDto>,
    pub status: ProxyStatusDto,
    pub subscription: Option<LegacySubscriptionSummaryDto>,
    pub runtime: Option<MihomoInfoDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SchedulerAccountSummaryDto {
    pub next_at: Option<String>,
    pub last_at: Option<String>,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CoreSchedulerStateDto {
    pub running: bool,
    pub enabled: bool,
    pub accounts: BTreeMap<String, SchedulerAccountSummaryDto>,
    pub last_results: BTreeMap<String, JsonValue>,
}

/// 单进程核心全量启动快照，与前端 `handleBootstrap` 形状对齐。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CoreBootstrapDto {
    pub instance_id: String,
    pub revision: u32,
    pub accounts: Vec<AccountView>,
    pub statuses: BTreeMap<String, JsonValue>,
    pub open_pages: BTreeMap<String, OpenPageEntryDto>,
    pub temporary_windows: Vec<TemporaryWindowResultDto>,
    pub temporary_window_groups: Vec<TemporaryWindowGroupDto>,
    pub temporary_windows_trash: Vec<TemporaryWindowTrashItemDto>,
    pub temporary_window_homepage_presets: Vec<TemporaryWindowHomepagePresetDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub icloud: Option<IcloudOverviewDto>,
    pub groups: Vec<GroupDto>,
    pub proxies: CoreProxyStateDto,
    pub conversations: BTreeMap<String, ConversationSetDto>,
    pub scheduler: CoreSchedulerStateDto,
    pub settings: AppSettingsDto,
    pub operations: Vec<OperationDto>,
    pub active_operations: Vec<OperationDto>,
    pub history_accounts: Vec<HistoryAccountDto>,
    pub draining: bool,
}

// -----------------------------------------------------------------------------
// P2 邮件 / 账号凭据 / 套餐与优惠查询 / 代理命令入参与回执 DTO
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct MailSettingsDto {
    pub imap_host: Option<String>,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub imap_user: Option<String>,
    pub imap_password_configured: bool,
    pub auto_relogin_default: bool,
    pub relogin_headless: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct MailSettingsPatch {
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub imap_host: Option<Option<String>>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_port: Option<u16>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_tls: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub imap_user: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub imap_password: Option<Option<String>>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub auto_relogin_default: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<bool>))]
    pub relogin_headless: Option<Option<bool>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct MailTestInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_host: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_port: Option<u16>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_tls: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_user: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub imap_password: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountCredentialsInput {
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub email: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub password: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub totp_secret: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountTokensResultDto {
    pub tokens: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountCheckFailureDto {
    pub id: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountCheckResultDto {
    pub total: u32,
    pub succeeded: u32,
    pub success_ids: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub promo_results: BTreeMap<String, String>,
    pub failures: Vec<AccountCheckFailureDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountPlanQueryInput {
    pub ids: Vec<String>,
    pub proxy_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub single: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountPromoQueryInput {
    pub ids: Vec<String>,
    pub proxy_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPlanSummaryDto {
    pub plan_type: Option<String>,
    pub plan_checked_at: Option<String>,
    pub plan_check_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPromoSummaryDto {
    pub promo_eligibility: Option<String>,
    pub promo_checked_at: Option<String>,
    pub promo_stale: bool,
    pub promo_check_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatusPatchEventDto {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_checked_at: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_check_detail: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promo_eligibility: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promo_checked_at: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promo_stale: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promo_check_detail: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AddSubscriptionsInput {
    pub urls: Vec<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub names: Option<Vec<Option<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct UpdateSubscriptionInput {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub name: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RefreshSubscriptionsInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ImportCustomProxyInput {
    pub input: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub protocol: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SetNodeDirectOutboundInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub ids: Option<Vec<String>>,
    pub direct_outbound: bool,
}

// -----------------------------------------------------------------------------
// P3a BrowserRun / 打开网页 / 状态巡检 / 浏览器环境 / 临时窗口与 Chrome Profile 导入 DTO
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BrowserRunDto {
    pub browser_run_id: String,
    pub account_id: String,
    pub operation_id: Option<String>,
    pub purpose: String,
    pub effective_source: Option<String>,
    pub profile_path: Option<String>,
    pub root_pid: Option<u32>,
    pub root_start_time: Option<f64>,
    pub debug_endpoint_fingerprint: Option<String>,
    pub launcher_run_token: Option<String>,
    pub broker_generation_id: Option<String>,
    pub started_at: String,
    pub state: String,
    pub close_reason: Option<String>,
    pub close_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct QuarantinedAccountDto {
    pub account_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BrowserRunListResultDto {
    pub active: Vec<BrowserRunDto>,
    pub recent: Vec<BrowserRunDto>,
    pub chrome_occupancy: u32,
    pub quarantined: Vec<QuarantinedAccountDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BrowserRunCloseResultDto {
    pub ok: bool,
    pub run: Option<BrowserRunDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct OpenPageEntryDto {
    pub url: String,
    pub opened_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct OpenPageResultDto {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub reused: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountStatusResultDto {
    pub id: String,
    pub state: Option<String>,
    pub logged_in: bool,
    pub email: Option<String>,
    pub detail: Option<String>,
    pub checked_at: Option<String>,
    pub stale: bool,
    pub last_check_state: Option<String>,
    pub last_check_detail: Option<String>,
    pub confirmed_state: Option<String>,
    pub confirmed_at: Option<String>,
    pub consecutive_unknowns: u32,
    pub unknown_since: Option<String>,
    pub promo_eligibility: Option<String>,
    pub promo_checked_at: Option<String>,
    pub promo_stale: bool,
    pub promo_check_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub plan_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub plan_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub plan_check_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub has_access_token: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub access_token_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub token_status: Option<String>,
    pub skipped: bool,
    pub skip_kind: Option<String>,
    pub skip_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountRefreshStatusInput {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountInspectInput {
    pub ids: Vec<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub auto_relogin: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct EnvironmentConfigurationDto {
    pub account_id: String,
    pub mode: String,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub version: u32,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct EnvironmentSnapshotDto {
    pub mode: String,
    pub version: u32,
    pub group_id: Option<String>,
    pub locale: String,
    pub timezone_id: Option<String>,
    pub locale_source: String,
    pub timezone_source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct EnvironmentStateResultDto {
    pub configuration: EnvironmentConfigurationDto,
    pub next: EnvironmentSnapshotDto,
    pub running: Vec<EnvironmentSnapshotDto>,
    pub pending: bool,
    pub probe_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct EnvironmentUpdateInput {
    pub account_id: String,
    pub expected_version: u32,
    pub locale: String,
    pub timezone: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct EnvironmentResetInput {
    pub account_id: String,
    pub expected_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowGroupDto {
    pub id: String,
    pub name: String,
    pub sort_order: i32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowGroupCreateInput {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowGroupRenameInput {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowMoveGroupInput {
    pub ids: Vec<String>,
    #[serde(default)]
    pub group_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowSiteAccountsDto {
    pub site: String,
    pub accounts: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowSaveInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub id: Option<String>,
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    #[cfg_attr(feature = "specta", specta(optional, type = Option<String>))]
    pub group_id: Option<Option<String>>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub note: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub homepage: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub browser_engine: Option<String>,
    pub proxy_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub timezone_mode: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub locale_mode: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub timezone: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub locale: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub linked_accounts: Option<Vec<TemporaryWindowSiteAccountsDto>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowResultDto {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub group_id: Option<String>,
    pub note: String,
    pub homepage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub browser_engine: Option<String>,
    pub proxy_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub timezone_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub locale_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub linked_accounts: Option<Vec<TemporaryWindowSiteAccountsDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub pending_proxy_extension_check: Option<bool>,
    pub created_at: String,
    pub updated_at: String,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub exit_ip: Option<String>,
    pub detected_at: Option<String>,
    pub proxy_name: Option<String>,
    pub proxy_unavailable: bool,
    pub state: String,
    pub opened_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowTrashItemDto {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub group_name: Option<String>,
    pub note: String,
    pub homepage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub browser_engine: Option<String>,
    pub proxy_id: String,
    pub timezone_mode: String,
    pub locale_mode: String,
    pub linked_accounts: Vec<TemporaryWindowSiteAccountsDto>,
    pub pending_proxy_extension_check: bool,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: String,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub exit_ip: Option<String>,
    pub detected_at: Option<String>,
    pub proxy_name: Option<String>,
    pub proxy_exists: bool,
    pub proxy_unavailable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowHomepagePresetDto {
    pub id: String,
    pub label: String,
    pub url: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowHomepagePresetAddInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub label: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowClearDataInput {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub clear_linked_accounts: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowRestoreInput {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TemporaryWindowEmptyTrashResultDto {
    pub ok: bool,
    pub purged_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileScanParamsInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub user_data_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileProxyExtensionDto {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileCandidateDto {
    pub directory: String,
    pub display_name: String,
    pub email: Option<String>,
    pub gaia_name: Option<String>,
    pub total_bytes: f64,
    pub without_cache_bytes: f64,
    pub cache_bytes: f64,
    pub has_cookies: bool,
    pub has_sync: bool,
    pub sync_state: String,
    pub proxy_extensions: Vec<ChromeProfileProxyExtensionDto>,
    pub already_imported_count: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileScanResultDto {
    pub user_data_dir: Option<String>,
    pub exists: bool,
    pub has_local_state: bool,
    pub has_os_crypt: bool,
    pub has_dpapi_key: bool,
    pub has_app_bound_encryption: bool,
    pub chrome_running: bool,
    pub lock_reason: Option<String>,
    pub available_bytes: Option<f64>,
    pub profiles: Vec<ChromeProfileCandidateDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileImportItemInput {
    pub directory: String,
    pub name: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub group_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub note: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub homepage: Option<String>,
    pub proxy_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub timezone_mode: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub locale_mode: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub timezone: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub locale: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub linked_accounts: Option<Vec<TemporaryWindowSiteAccountsDto>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileImportParamsInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub user_data_dir: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub skip_cache: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub clear_sessions: Option<bool>,
    pub items: Vec<ChromeProfileImportItemInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileImportImportedDto {
    pub directory: String,
    pub window_id: String,
    pub name: String,
    pub proxy_extensions: Vec<ChromeProfileProxyExtensionDto>,
    pub has_sync: bool,
    pub sync_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileImportFailureDto {
    pub directory: String,
    pub name: String,
    pub error: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ChromeProfileImportResultDto {
    pub user_data_dir: String,
    pub has_app_bound_encryption: bool,
    pub total: u32,
    pub succeeded_count: u32,
    pub failed_count: u32,
    pub imported: Vec<ChromeProfileImportImportedDto>,
    pub failed: Vec<ChromeProfileImportFailureDto>,
}

// -----------------------------------------------------------------------------
// P3b 登录、自动对话、选择器自检、自动重登、会话集/历史与 iCloud 隐私邮箱 DTO
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct LoginStartInput {
    pub account_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub force: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub close_on_success: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub check_promo_on_success: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct LoginTaskDto {
    pub account_id: String,
    pub force: bool,
    pub status: String,
    pub message: String,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub conflict_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub token_status: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SelectorCheckInput {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub deep: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct AccountReloginInput {
    pub ids: Vec<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub force: Option<bool>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub headless: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ConversationSetDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub sort_order: Option<i32>,
    pub topic: String,
    pub min_rounds: u32,
    pub max_rounds: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ConversationSetInput {
    pub topic: String,
    pub min_rounds: u32,
    pub max_rounds: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ConversationUpsertInput {
    pub name: String,
    pub set: ConversationSetInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct HistoryRoundDto {
    pub question: Option<String>,
    pub answer: Option<String>,
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct HistoryEntryDto {
    pub time: Option<String>,
    pub ok: Option<bool>,
    pub set_name: Option<String>,
    pub topic: Option<String>,
    pub total_rounds: u32,
    pub target_rounds: Option<u32>,
    pub stop_reason: Option<String>,
    pub error: Option<String>,
    pub need_reauth: bool,
    pub rounds: Vec<HistoryRoundDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct HistoryAccountDto {
    pub account_id: String,
    pub entry_count: u32,
    pub deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub last_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub last_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub gpt_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct HistoryQueryInput {
    pub account_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudGlobalConfigDto {
    pub mode: String,
    pub batch_size: u32,
    pub interval_minutes: u32,
    #[serde(default)]
    pub max_email_count: Option<u32>,
}

impl Default for IcloudGlobalConfigDto {
    fn default() -> Self {
        Self {
            mode: "until_limit".into(),
            batch_size: 5,
            interval_minutes: 61,
            max_email_count: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudConfigOverridesDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub batch_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub interval_minutes: Option<u32>,
    /// None = 沿用全局；Some(0) = 单独设为不限制；Some(n) = 单独设为上限 n。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub max_email_count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudConfigDto {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub batch_size: Option<u32>,
    pub interval_minutes: u32,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub max_email_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub overrides: Option<IcloudConfigOverridesDto>,
    pub label: String,
    pub note: String,
    pub network_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub site: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudEmailDto {
    pub id: String,
    pub email: String,
    pub label: String,
    pub cloud_note: String,
    pub local_note: String,
    pub usage: String,
    pub remote_state: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudHistoryEntryDto {
    pub at: String,
    pub action: String,
    pub outcome: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudStateDto {
    pub config: IcloudConfigDto,
    pub status: String,
    pub busy: bool,
    pub browser_open: bool,
    pub bound: bool,
    pub next_run_at: Option<String>,
    pub cooldown_until: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_message: String,
    pub pending_email: Option<String>,
    pub emails: Vec<IcloudEmailDto>,
    pub history: Vec<IcloudHistoryEntryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudAccountStateDto {
    pub account_id: String,
    pub display_name: String,
    pub sort_order: i32,
    pub profile_rel: String,
    pub config: IcloudConfigDto,
    pub status: String,
    pub busy: bool,
    pub browser_open: bool,
    pub bound: bool,
    pub next_run_at: Option<String>,
    pub cooldown_until: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_message: String,
    pub pending_email: Option<String>,
    pub emails: Vec<IcloudEmailDto>,
    pub history: Vec<IcloudHistoryEntryDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudOverviewDto {
    pub accounts: Vec<IcloudAccountStateDto>,
    #[serde(default)]
    pub global_config: IcloudGlobalConfigDto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudSaveGlobalConfigInput {
    pub config: JsonValue,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub apply_to_all_accounts: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudAccountCreateInput {
    pub display_name: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub site: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub proxy_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudAccountRenameInput {
    pub account_id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudAccountRemoveInput {
    pub account_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub purge_profile: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudAccountTargetInput {
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudSaveConfigInput {
    pub account_id: String,
    pub config: JsonValue,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudDeleteInput {
    pub emails: Vec<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub sync_unmatched: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudPlanDeleteInput {
    pub emails: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudPlanDeleteGroupDto {
    pub account_id: String,
    pub display_name: String,
    pub emails: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudPlanDeletePreviewDto {
    pub total: u32,
    pub groups: Vec<IcloudPlanDeleteGroupDto>,
    pub unmatched: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudUpdateLocalItem {
    pub account_id: String,
    pub id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct IcloudLocalUpdateInput {
    pub items: Vec<IcloudUpdateLocalItem>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub usage: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub local_note: Option<String>,
}

// -----------------------------------------------------------------------------
// P4 编排闭环 DTO（队列 / 槽位 / 调度 / Operations / Profile / Activity / Update）
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SlotUsageDto {
    pub used: u32,
    pub limit: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct QueueWaitingDto {
    pub queued: u32,
    pub work_slot: u32,
    pub account: u32,
    pub chrome: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct QueueBrowserRunsSummaryDto {
    pub active: u32,
    pub by_purpose: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct QueueSnapshotDto {
    pub queued_total: u32,
    pub waiting: QueueWaitingDto,
    pub running: u32,
    pub closing: u32,
    pub work_slots: SlotUsageDto,
    pub chrome_slots: SlotUsageDto,
    pub by_source: BTreeMap<String, u32>,
    pub by_work_kind: BTreeMap<String, u32>,
    pub admission_paused: bool,
    pub browser_runs: QueueBrowserRunsSummaryDto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SchedulerActionResultDto {
    pub running: bool,
    pub enabled: bool,
    pub accounts: BTreeMap<String, SchedulerAccountSummaryDto>,
    pub last_results: BTreeMap<String, JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct OperationListInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub limit: Option<u32>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub include_terminal: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileInfoDto {
    /// Profile 类型：`chatgpt` / `temporary-window` / `icloud` / `do`。
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub archived: Option<bool>,
    pub linked: bool,
    pub account_ids: Vec<String>,
    pub account_labels: Vec<String>,
    pub non_standard_reference: bool,
    pub busy: bool,
    pub bytes: f64,
    pub files: u32,
    pub cache_bytes: f64,
    pub cache_files: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileTotalsDto {
    pub profiles: u32,
    pub linked: u32,
    pub orphans: u32,
    pub bytes: f64,
    pub cache_bytes: f64,
    pub orphan_bytes: f64,
    pub archive_count: u32,
    pub archive_bytes: f64,
    pub trash_count: u32,
    pub trash_bytes: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileScanResultDto {
    pub profiles: Vec<ProfileInfoDto>,
    pub orphans: Vec<ProfileInfoDto>,
    pub archives: Vec<ProfileInfoDto>,
    pub totals: ProfileTotalsDto,
    /// 按类型的汇总，顺序固定为 chatgpt、temporary-window、icloud、do。
    pub kinds: Vec<ProfileKindSummaryDto>,
    /// 数据库备份目录的占用（只读展示）。
    pub backups: Option<ProfileBackupsDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileKindSummaryDto {
    pub kind: String,
    pub label: String,
    /// 数据目录下的根目录名，例如 `icloud-profiles`。
    pub root: String,
    pub count: u32,
    pub linked: u32,
    pub orphans: u32,
    pub busy: u32,
    pub bytes: f64,
    pub cache_bytes: f64,
    /// 该类型的回收站（ChatGPT 的 profile-trash、临时窗口回收站）。
    pub trash_count: u32,
    pub trash_bytes: f64,
    /// 该类型扫描失败时的原因；其余类型不受影响。
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileBackupsDto {
    pub path: String,
    /// `.db` 备份文件个数（不含 -shm / -wal 附属文件）。
    pub count: u32,
    pub bytes: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileKindNameInput {
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileCleanInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub kind: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub scope: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileCleanSkippedDto {
    pub kind: String,
    pub name: String,
    /// 整类跳过（根目录异常、读不到归属等），不是某个 Profile 正在使用。
    #[serde(default)]
    pub whole_kind: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProfileCleanResultDto {
    pub profiles_cleaned: u32,
    pub freed_bytes: f64,
    pub freed_files: u32,
    pub skipped: Vec<ProfileCleanSkippedDto>,
    pub scope: String,
    pub kind: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ActivityBlockerDto {
    pub kind: String,
    pub resource_id: String,
    pub detail: JsonValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ActivityDto {
    pub draining: bool,
    pub scheduler: CoreSchedulerStateDto,
    pub open_pages: BTreeMap<String, OpenPageEntryDto>,
    pub operations: Vec<OperationDto>,
    pub blockers: Vec<ActivityBlockerDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct PrepareUpdateResultDto {
    pub ready: bool,
    pub committed: bool,
    pub draining: bool,
    pub scheduler: CoreSchedulerStateDto,
    pub open_pages: BTreeMap<String, OpenPageEntryDto>,
    pub operations: Vec<OperationDto>,
    pub blockers: Vec<ActivityBlockerDto>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_value_serializes_safe_integers_without_float_suffix() {
        let input = json!({
            "enabled": true,
            "batchSize": 5,
            "intervalMinutes": 61,
            "zero": 0,
            "negative": -42,
            "ratio": 0.5,
            "maxSafe": 9_007_199_254_740_991_u64,
            "nested": [1, 2.5, null, "ok"]
        });
        let dto: JsonValue = serde_json::from_value(input).unwrap();
        let roundtripped = serde_json::to_value(&dto).unwrap();

        assert_eq!(roundtripped["batchSize"].as_u64(), Some(5));
        assert_eq!(roundtripped["intervalMinutes"].as_u64(), Some(61));
        assert_eq!(roundtripped["zero"].as_u64(), Some(0));
        assert_eq!(roundtripped["negative"].as_i64(), Some(-42));
        assert_eq!(roundtripped["ratio"].as_f64(), Some(0.5));
        assert_eq!(roundtripped["ratio"].as_u64(), None);
        assert_eq!(
            roundtripped["maxSafe"].as_u64(),
            Some(9_007_199_254_740_991_u64)
        );
        assert_eq!(roundtripped["nested"][0].as_u64(), Some(1));
        assert_eq!(roundtripped["nested"][1].as_f64(), Some(2.5));
        assert!(roundtripped["nested"][2].is_null());
        assert_eq!(roundtripped["nested"][3].as_str(), Some("ok"));

        // 负零应序列化为整数 0，与 JS JSON.stringify(-0) 一致
        let neg_zero = serde_json::to_value(JsonValue::Number(-0.0)).unwrap();
        assert_eq!(neg_zero.as_u64(), Some(0));
    }
}
