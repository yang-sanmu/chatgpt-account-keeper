//! `keeper-core` 对外 DTO（唯一定义源，按需启用 `feature = "specta"` 供壳层导出 TS 绑定）。

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::ApiError;
use crate::network::{
    LegacySubscriptionSummaryDto, MihomoInfoDto, NetworkConfigResultDto, ProxyNodeDto,
    ProxyStatusDto, ProxySubscriptionItemDto,
};

/// 与 JavaScript/JSON 数值精度完全对齐的通用 JSON 值（不暴露 64 位整型枚举给 TypeScript）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RemoveAccountResult {
    pub ok: bool,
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
    pub open_pages: BTreeMap<String, JsonValue>,
    pub groups: Vec<GroupDto>,
    pub proxies: CoreProxyStateDto,
    pub conversations: BTreeMap<String, JsonValue>,
    pub scheduler: CoreSchedulerStateDto,
    pub settings: AppSettingsDto,
    pub operations: Vec<OperationDto>,
    pub active_operations: Vec<OperationDto>,
    pub history_accounts: Vec<JsonValue>,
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
