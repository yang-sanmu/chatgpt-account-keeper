use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolSettings {
    pub default_tag: String,
    pub default_size: String,
    pub default_count: u32,
    pub clash_script_path: String,
    pub api_network_mode: String,
    pub script_name_prefix: String,
    pub include_hy2_in_script: bool,
    pub create_dedicated_group: bool,
    pub dedicated_group_name: String,
    pub updated_at: String,
}

impl Default for DoPoolSettings {
    fn default() -> Self {
        Self {
            default_tag: "vpn-pool".into(),
            default_size: "s-1vcpu-512mb-10gb".into(),
            default_count: 10,
            clash_script_path: String::new(),
            api_network_mode: "account_proxy".into(),
            script_name_prefix: "[自建] DO".into(),
            include_hy2_in_script: false,
            create_dedicated_group: false,
            dedicated_group_name: "DO 节点池".into(),
            updated_at: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolPreset {
    pub id: String,
    pub name: String,
    pub is_active: bool,
    pub base_image: String,
    pub vless_port: u16,
    pub hy2_port: u16,
    pub sni_domain: String,
    pub source_vps_id: Option<String>,
    pub reality_public_key: String,
    pub reality_short_id: String,
    pub cert_fingerprint: String,
    pub key_fingerprint: String,
    pub has_secrets: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolPresetCreateLocal {
    pub name: String,
    pub base_image: String,
    pub vless_port: u16,
    pub hy2_port: u16,
    pub sni_domain: String,
    pub activate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolPresetCloneVps {
    pub vps_id: String,
    pub name: Option<String>,
    pub base_image: Option<String>,
    pub activate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolPresetImportManual {
    pub name: String,
    pub base_image: String,
    pub vless_port: u16,
    pub hy2_port: u16,
    pub sni_domain: String,
    pub uuid: String,
    pub private_key: String,
    pub public_key: Option<String>,
    pub short_id: String,
    pub hy2_pass: String,
    pub cert_b64: String,
    pub key_b64: String,
    pub activate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoAccountBalance {
    pub account_balance: Option<String>,
    pub month_to_date_balance: Option<String>,
    pub month_to_date_usage: Option<String>,
    pub generated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoCatalogRegion {
    pub slug: String,
    pub name: String,
    pub available: bool,
    #[serde(default)]
    pub sizes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoCatalogSize {
    pub slug: String,
    pub memory_mb: u32,
    pub vcpus: u32,
    pub disk_gb: u32,
    pub transfer_tb: f64,
    pub price_monthly: f64,
    pub price_hourly: f64,
    #[serde(default)]
    pub regions: Vec<String>,
    pub available: bool,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoAccountCatalog {
    #[serde(default)]
    pub regions: Vec<DoCatalogRegion>,
    #[serde(default)]
    pub sizes: Vec<DoCatalogSize>,
    pub synced_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolFetchCatalogInput {
    pub account_id: Option<String>,
    pub api_token: Option<String>,
    pub proxy_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoAccountSave {
    pub id: Option<String>,
    pub name: String,
    pub api_token: Option<String>,
    pub clear_api_token: bool,
    pub enabled: bool,
    pub lifecycle_status: String,
    pub region: String,
    pub size: String,
    pub snapshot_mode: String,
    pub pinned_snapshot_id: String,
    pub default_count: Option<u32>,
    pub browser_engine: String,
    pub proxy_id: Option<String>,
    pub timezone_mode: String,
    pub locale_mode: String,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoAccountView {
    pub id: String,
    pub name: String,
    pub sort_order: i32,
    pub enabled: bool,
    pub lifecycle_status: String,
    pub has_api_token: bool,
    pub token_hint: Option<String>,
    pub email: Option<String>,
    pub do_account_status: Option<String>,
    pub droplet_limit: Option<u32>,
    pub balance: Option<DoAccountBalance>,
    pub catalog: Option<DoAccountCatalog>,
    pub region: String,
    pub size: String,
    pub snapshot_mode: String,
    pub pinned_snapshot_id: String,
    pub default_count: Option<u32>,
    pub profile_rel: String,
    pub profile_exists: bool,
    pub browser_engine: String,
    pub browser_state: String,
    pub browser_opened_at: Option<String>,
    pub proxy_id: Option<String>,
    pub proxy_name: Option<String>,
    pub proxy_unavailable: bool,
    pub timezone_mode: String,
    pub locale_mode: String,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub exit_ip: Option<String>,
    pub detected_at: Option<String>,
    pub note: String,
    pub last_synced_at: Option<String>,
    pub last_error: Option<String>,
    pub snapshot_count: u32,
    pub active_droplet_count: u32,
    pub temp_mother_count: u32,
    pub snapshot_stale: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoSnapshotView {
    pub account_id: String,
    pub account_name: String,
    pub snapshot_id: String,
    pub name: String,
    pub regions: Vec<String>,
    pub size_gb: f64,
    pub min_disk_size: u32,
    pub preset_id: Option<String>,
    pub preset_key_fingerprint: Option<String>,
    pub matches_active_preset: bool,
    pub created_at: Option<String>,
    pub synced_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoDropletView {
    pub account_id: String,
    pub account_name: String,
    pub droplet_id: String,
    pub name: String,
    pub region: String,
    pub size_slug: String,
    pub status: String,
    pub public_ipv4: Option<String>,
    pub tags: Vec<String>,
    pub batch_tag: Option<String>,
    pub is_temp_mother: bool,
    pub preset_id: Option<String>,
    pub use_cloud_init: bool,
    pub imported_vless_node_id: Option<String>,
    pub imported_hy2_node_id: Option<String>,
    pub created_at: Option<String>,
    pub synced_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolRun {
    pub id: String,
    pub action: String,
    pub status: String,
    pub summary: Option<String>,
    pub log: String,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolAutoDownState {
    pub fixed_times_enabled: bool,
    pub fixed_times: Vec<String>,
    pub countdown_active: bool,
    pub countdown_duration_minutes: Option<u32>,
    pub countdown_target_at: Option<String>,
    pub include_temp_mothers: bool,
    pub remove_imported_proxies: bool,
    pub next_fixed_at: Option<String>,
    pub next_fixed_slot: Option<String>,
    pub next_run_at: Option<String>,
    pub next_run_kind: Option<String>,
    pub waiting_busy_retry: bool,
    pub last_triggered_at: Option<String>,
    pub last_trigger_kind: Option<String>,
    pub last_trigger_label: Option<String>,
    pub last_status: Option<String>,
    pub last_summary: Option<String>,
    pub last_run_id: Option<String>,
    pub updated_at: String,
}

impl Default for DoPoolAutoDownState {
    fn default() -> Self {
        Self {
            fixed_times_enabled: false,
            fixed_times: Vec::new(),
            countdown_active: false,
            countdown_duration_minutes: None,
            countdown_target_at: None,
            include_temp_mothers: true,
            remove_imported_proxies: true,
            next_fixed_at: None,
            next_fixed_slot: None,
            next_run_at: None,
            next_run_kind: None,
            waiting_busy_retry: false,
            last_triggered_at: None,
            last_trigger_kind: None,
            last_trigger_label: None,
            last_status: None,
            last_summary: None,
            last_run_id: None,
            updated_at: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolAutoDownScheduleInput {
    pub fixed_times_enabled: bool,
    pub fixed_times: Vec<String>,
    pub include_temp_mothers: bool,
    pub remove_imported_proxies: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolAutoDownCountdownInput {
    pub duration_minutes: u32,
    pub include_temp_mothers: Option<bool>,
    pub remove_imported_proxies: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolState {
    pub settings: DoPoolSettings,
    pub presets: Vec<DoPoolPreset>,
    pub accounts: Vec<DoAccountView>,
    pub snapshots: Vec<DoSnapshotView>,
    pub droplets: Vec<DoDropletView>,
    pub runs: Vec<DoPoolRun>,
    pub active_actions: Vec<String>,
    pub default_clash_script_path: Option<String>,
    pub auto_down: DoPoolAutoDownState,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoDropletRef {
    pub account_id: String,
    pub droplet_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolSyncInput {
    pub account_ids: Vec<String>,
    pub tag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolBuildSnapshotsInput {
    pub account_ids: Vec<String>,
    pub force: bool,
    pub region_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolUpInput {
    pub account_ids: Vec<String>,
    pub count_mode: String, // "per_account" | "total" | "uniform"
    pub count_per_account: u32,
    pub total_count: u32,
    pub tag: Option<String>,
    #[serde(default)]
    pub region_override: Option<String>,
    #[serde(default)]
    pub size_override: Option<String>,
    pub use_cloud_init_override: Option<bool>,
    pub auto_import_proxies: bool,
    pub import_hy2: bool,
    pub auto_sync_clash: bool,
    pub clash_sync_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolDownInput {
    pub mode: String, // "by_tag" | "by_droplets"
    pub account_ids: Vec<String>,
    pub tag: Option<String>,
    pub droplets: Vec<DoDropletRef>,
    pub include_temp_mothers: bool,
    pub remove_imported_proxies: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolRecreateDropletInput {
    pub account_id: String,
    pub droplet_id: String,
    pub sync_imported_proxy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolImportProxiesInput {
    pub droplets: Vec<DoDropletRef>,
    pub vless: bool,
    pub hy2: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolImportProxiesResult {
    pub added: u32,
    pub updated: u32,
    pub skipped: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolImportJsonInput {
    pub json_text: String,
    pub import_preset: bool,
    pub preset_name: Option<String>,
    pub overwrite_existing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolImportJsonResult {
    pub added_accounts: u32,
    pub updated_accounts: u32,
    pub skipped_accounts: u32,
    pub preset_imported: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolRenderInput {
    pub account_ids: Vec<String>,
    pub batch_tag: Option<String>,
    pub include_hy2: bool,
    pub name_prefix: Option<String>,
    pub create_dedicated_group: bool,
    pub dedicated_group_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolFile {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolArtifacts {
    pub ip_count: u32,
    pub ips_plain: String,
    pub ips_clash_array: String,
    pub nodes_csv: String,
    pub clash_script: String,
    pub shadowrocket_links: String,
    pub masked_accounts_json: String,
    pub delivery_json: String,
    pub files: Vec<DoPoolFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolJsonExportInput {
    pub mode: String, // "masked" | "delivery" | "full_migration"
    pub confirmed: bool,
    pub account_ids: Vec<String>,
    pub batch_tag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolClashSyncInput {
    pub render: DoPoolRenderInput,
    pub mode: String, // "full" | "ips_only"
    pub script_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolClashSyncPreview {
    pub path: String,
    pub mode: String,
    pub exists: bool,
    pub source_sha256: String,
    pub content_sha256: String,
    pub ip_count: u32,
    pub matched_array_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoAccountBrowserOpenInput {
    pub account_id: String,
    pub target: String, // "console" | "droplets" | "api" | "billing" | "close_account"
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoAccountRemoveInput {
    pub id: String,
    pub purge_profile: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoSnapshotDeleteInput {
    pub account_id: String,
    pub snapshot_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoPoolExportBundleInput {
    pub render: DoPoolRenderInput,
    pub folder: String,
    pub include_full_accounts_json: bool,
    pub confirmed: bool,
}

// 内部密文结构，绝不加入 IPC / Specta 类型图。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DoPresetSecrets {
    pub uuid: String,
    pub private_key: String,
    pub hy2_pass: String,
    pub cert_b64: String,
    pub key_b64: String,
}

#[derive(Clone)]
pub(crate) struct DoPresetResolved {
    pub preset: DoPoolPreset,
    pub secrets: DoPresetSecrets,
}

pub(crate) fn mask_do_token(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.len() <= 10 {
        return "****".into();
    }
    let prefix_len = if trimmed.starts_with("dop_v1_") { 7 } else { 4 };
    let tail: String = trimmed
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let prefix: String = trimmed.chars().take(prefix_len).collect();
    format!("{prefix}****{tail}")
}
