//! 单进程壳层桥接：托管 `Arc<KeeperCore>`、`tauri-specta` 类型安全命令与进程内事件分发。
//!
//! 严禁在单进程模式下启动或连接旧 Node Agent，防止双进程并发写同一 SQLite 库。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use keeper_core::browser::{is_terminal_login_status, IcloudDeleteProgress, LoginOptions};
use keeper_core::dto::{
    AccountCredentialsInput, AccountInspectInput, AccountPatch, AccountPlanQueryInput,
    AccountPromoQueryInput, AccountRefreshStatusInput, AccountReloginInput, AccountStatusResultDto,
    AccountTokensResultDto, AccountView, AddSubscriptionsInput, AppSettingsDto, AppSettingsPatch,
    BrowserRunCloseResultDto, BrowserRunListResultDto, ChromeProfileImportParamsInput,
    ChromeProfileScanParamsInput, ConversationSetDto, ConversationUpsertInput, CoreBootstrapDto,
    CoreProxyStateDto, CreateAccountInput, CreateGroupInput, EnvironmentResetInput,
    EnvironmentStateResultDto, EnvironmentUpdateInput, GroupDto, GroupPatch, HistoryAccountDto,
    HistoryEntryDto, HistoryQueryInput, IcloudDeleteInput, IcloudLocalUpdateInput, IcloudStateDto,
    ImportCustomProxyInput, JsonValue, LoginStartInput, LoginTaskDto, MailSettingsDto,
    MailSettingsPatch, MailTestInput, OpenPageEntryDto, OperationDto, RefreshSubscriptionsInput,
    RemoveAccountResult, RemoveGroupResult, SelectorCheckInput, SetNodeDirectOutboundInput,
    TemporaryWindowClearDataInput, TemporaryWindowHomepagePresetAddInput,
    TemporaryWindowHomepagePresetDto, TemporaryWindowRestoreInput, TemporaryWindowResultDto,
    TemporaryWindowSaveInput, TemporaryWindowTrashItemDto, UpdateSubscriptionInput,
};
use keeper_core::error::{codes, ApiError};
use keeper_core::mail::MailTestResultDto;
use keeper_core::network::{
    get_strict_network_capabilities, CustomConfigDetailsDto, CustomConfigPreviewResultDto,
    CustomProxyDetailsDto, NetworkConfig, NetworkConfigResultDto, SaveCustomConfigInput,
    StrictNetworkCapabilitiesDto, TestAllNodesInput,
};
use keeper_core::paths::{
    assert_not_inside_installation, validate_data_root, write_bootstrap, AppPaths,
};
use keeper_core::storage::repository::now_iso;
use keeper_core::KeeperCore;
use specta_typescript::Typescript;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_specta::{collect_commands, Builder};

use crate::ipc::connection::ConnectionSnapshot;
use crate::settings::{self, DesktopSettings};
use crate::state::events;
use crate::tray::{self, TrayHandles};
use crate::update::InstallStage;

/// 单进程桌面状态（替代旧的 IPC Connection + Node Agent Launcher）。
pub struct CoreState {
    pub paths: AppPaths,
    pub resource_root: Option<PathBuf>,
    pub settings: tokio::sync::Mutex<DesktopSettings>,
    pub app_version: String,
    core: RwLock<Option<Arc<KeeperCore>>>,
    startup_error: RwLock<Option<ApiError>>,
    event_seq: AtomicU64,
    event_forwarder_instance: Mutex<Option<String>>,
    exiting: AtomicBool,
}

impl CoreState {
    pub fn new(paths: AppPaths, settings: DesktopSettings, app_version: String) -> Self {
        Self::with_resource_root(paths, None, settings, app_version)
    }

    pub fn with_resource_root(
        paths: AppPaths,
        resource_root: Option<PathBuf>,
        settings: DesktopSettings,
        app_version: String,
    ) -> Self {
        Self {
            paths,
            resource_root,
            settings: tokio::sync::Mutex::new(settings),
            app_version,
            core: RwLock::new(None),
            startup_error: RwLock::new(None),
            event_seq: AtomicU64::new(0),
            event_forwarder_instance: Mutex::new(None),
            exiting: AtomicBool::new(false),
        }
    }

    /// 为当前 `KeeperCore` 实例启动唯一的核内事件转发协程，将 `BrowserRun`、打开网页采样与临时窗口状态推送至前端。
    pub fn ensure_event_forwarder(self: &Arc<Self>, app: &AppHandle, core: &Arc<KeeperCore>) {
        let instance_id = core.instance_id().to_string();
        if let Ok(mut guard) = self.event_forwarder_instance.lock() {
            if guard.as_deref() == Some(instance_id.as_str()) {
                return;
            }
            *guard = Some(instance_id);
        }
        let mut rx = core.subscribe_events();
        let app = app.clone();
        let state = Arc::clone(self);
        let core_ref = Arc::clone(core);
        tauri::async_runtime::spawn(async move {
            core_ref.start_background_services();
            loop {
                match rx.recv().await {
                    Ok(evt) => {
                        let run_account_id = (evt.name == "browserRun.changed")
                            .then(|| evt.payload.get("accountId").and_then(|v| v.as_str()))
                            .flatten();
                        let is_tmp_run = run_account_id.is_some_and(|id| id.starts_with("tmp_"));
                        let is_icloud_run = run_account_id == Some("icloud_primary");
                        state.emit_event(&app, &core_ref, evt.name, &evt.payload);
                        if is_tmp_run {
                            core_ref.temporary_windows().emit_changed();
                        }
                        if is_icloud_run {
                            let icloud_state = core_ref.icloud().state();
                            state.emit_event(&app, &core_ref, "icloud.changed", &icloud_state);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    pub fn current_core(&self) -> Option<Arc<KeeperCore>> {
        self.core.read().ok().and_then(|guard| guard.clone())
    }

    pub fn startup_error(&self) -> Option<ApiError> {
        self.startup_error
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// 尝试打开 `KeeperCore`（若已打开直接复用）。遇到坏钥/缺钥等错误时 fail-closed 记入 `startup_error`。
    pub fn try_open_core(&self) -> Result<Arc<KeeperCore>, ApiError> {
        if let Some(existing) = self.current_core() {
            return Ok(existing);
        }
        let mut core_guard = self
            .core
            .write()
            .map_err(|_| ApiError::internal("核心状态锁已损坏"))?;
        if let Some(existing) = core_guard.as_ref() {
            return Ok(Arc::clone(existing));
        }

        match KeeperCore::open_with_resource_root(
            &self.paths,
            self.resource_root.clone(),
            Some(self.app_version.clone()),
        ) {
            Ok(core) => {
                let arc = Arc::new(core);
                *core_guard = Some(Arc::clone(&arc));
                if let Ok(mut err_guard) = self.startup_error.write() {
                    *err_guard = None;
                }
                Ok(arc)
            }
            Err(error) => {
                let api_err = ApiError::from(error);
                if let Ok(mut err_guard) = self.startup_error.write() {
                    *err_guard = Some(api_err.clone());
                }
                Err(api_err)
            }
        }
    }

    /// 经明确二次确认后重置主密钥并清空数据库 4 类密文列，随后重新打开 `KeeperCore`。
    ///
    /// 安全复核（R5）：
    /// 1. 仅在核心尚未打开且当前阻断属于可重置密钥异常（`KEY_MISSING` / `KEY_CORRUPTED` / `KEY_UNREADABLE`）时允许执行；
    /// 2. 重置前复查磁盘 `ipc.key`：若已恢复为合法 32 字节密钥（例如用户已从备份放回或另一窗口完成恢复），直接走正常打开流程，绝不覆盖合法密钥或清空凭据。
    pub fn reset_key_and_open(&self) -> Result<Arc<KeeperCore>, ApiError> {
        let mut core_guard = self
            .core
            .write()
            .map_err(|_| ApiError::internal("核心状态锁已损坏"))?;
        if core_guard.is_some() {
            return Err(ApiError::validation("核心已正常运行，无需重置主密钥"));
        }

        let current_error_code = self
            .startup_error
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(|error| error.code.clone()));
        let is_resettable_key_error = matches!(
            current_error_code.as_deref(),
            Some(codes::KEY_MISSING | codes::KEY_CORRUPTED | codes::KEY_UNREADABLE)
        );
        if !is_resettable_key_error {
            return Err(ApiError::validation(
                "当前阻断并非主密钥异常，禁止重置主密钥与凭据",
            ));
        }

        let core =
            if keeper_core::storage::sealing::try_read_valid_master_key(&self.paths.ipc_key_file)
                .is_some()
            {
                KeeperCore::open_with_resource_root(
                    &self.paths,
                    self.resource_root.clone(),
                    Some(self.app_version.clone()),
                )
                .map_err(ApiError::from)?
            } else {
                KeeperCore::reset_key_and_open_with_resource_root(
                    &self.paths,
                    self.resource_root.clone(),
                    Some(self.app_version.clone()),
                )
                .map_err(ApiError::from)?
            };

        let arc = Arc::new(core);
        *core_guard = Some(Arc::clone(&arc));
        if let Ok(mut err_guard) = self.startup_error.write() {
            *err_guard = None;
        }
        Ok(arc)
    }

    pub fn require_core(&self) -> Result<Arc<KeeperCore>, ApiError> {
        if let Some(existing) = self.current_core() {
            return Ok(existing);
        }
        if let Some(err) = self.startup_error() {
            return Err(err);
        }
        Err(ApiError::new(
            codes::INTERNAL,
            "核心尚未初始化，请先完成首次数据目录向导",
            false,
        ))
    }

    pub fn connected_snapshot(&self, core: &KeeperCore) -> ConnectionSnapshot {
        ConnectionSnapshot {
            connected: true,
            status: "单进程核心已就绪".into(),
            detail: format!("进程内 keeper-core · 实例 {}", core.instance_id()),
            agent_version: Some(self.app_version.clone()),
            instance_id: Some(core.instance_id().to_string()),
        }
    }

    pub fn emit_connection(&self, app: &AppHandle, snapshot: &ConnectionSnapshot) {
        let _ = app.emit(events::CONNECTION, snapshot);
    }

    pub fn emit_bootstrap(&self, app: &AppHandle) -> Result<CoreBootstrapDto, ApiError> {
        let core = self.require_core()?;
        let snapshot = core.bootstrap().map_err(ApiError::from)?;
        let _ = app.emit(events::BOOTSTRAP, &snapshot);
        Ok(snapshot)
    }

    pub fn emit_event(
        &self,
        app: &AppHandle,
        core: &KeeperCore,
        name: &str,
        payload: impl serde::Serialize,
    ) {
        let seq = self.event_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let envelope = serde_json::json!({
            "name": name,
            "seq": seq,
            "instanceId": core.instance_id(),
            "occurredAt": now_iso(),
            "payload": payload,
        });
        let _ = app.emit(events::AGENT_EVENT, envelope);
    }

    pub async fn shutdown_async(&self) {
        if let Some(core) = self.core.write().ok().and_then(|mut guard| guard.take()) {
            let _ = core.shutdown_async().await;
        }
    }

    pub fn shutdown(&self) {
        if let Some(core) = self.core.write().ok().and_then(|mut guard| guard.take()) {
            let _ = core.shutdown();
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StartupInfo {
    pub version: String,
    pub data_directory: String,
    pub cache_directory: String,
    pub state_directory: String,
    pub agent_log_file: String,
    pub ipc_key_file: String,
    pub endpoint: String,
    pub is_development: bool,
    pub initialized: bool,
    pub bootstrap_warning: Option<String>,
    pub core_error: Option<ApiError>,
    pub settings: DesktopSettings,
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DataRootCheck {
    pub ok: bool,
    pub path: String,
    pub reason: Option<String>,
    pub initialized: bool,
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub state: String,
    pub message: String,
    pub version: Option<String>,
    pub notes: Option<String>,
    pub stage: Option<InstallStage>,
    pub percent: Option<u8>,
    pub can_cancel: bool,
}

impl UpdateStatus {
    fn simple(state: &str, message: impl Into<String>) -> Self {
        Self {
            state: state.into(),
            message: message.into(),
            version: None,
            notes: None,
            stage: None,
            percent: None,
            can_cancel: false,
        }
    }
}

// -----------------------------------------------------------------------------
// P1 强类型单进程业务命令（经 tauri-specta 导出 TS 绑定）
// -----------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub fn core_bootstrap(state: State<'_, Arc<CoreState>>) -> Result<CoreBootstrapDto, ApiError> {
    let core = state.require_core()?;
    core.bootstrap().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_list_accounts(state: State<'_, Arc<CoreState>>) -> Result<Vec<AccountView>, ApiError> {
    let core = state.require_core()?;
    core.list_accounts().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_create_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: CreateAccountInput,
) -> Result<AccountView, ApiError> {
    let core = state.require_core()?;
    let created = core.create_account(&input).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "account.changed", &created);
    Ok(created)
}

#[tauri::command]
#[specta::specta]
pub fn core_update_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
    patch: AccountPatch,
) -> Result<AccountView, ApiError> {
    let core = state.require_core()?;
    let updated = core.update_account(&id, &patch).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "account.changed", &updated);
    Ok(updated)
}

#[tauri::command]
#[specta::specta]
pub fn core_remove_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<RemoveAccountResult, ApiError> {
    let core = state.require_core()?;
    let result = core.remove_account(&id).map_err(ApiError::from)?;
    state.emit_event(
        &app,
        &core,
        "account.removed",
        serde_json::json!({ "id": id, "profile": null }),
    );
    Ok(result)
}

#[tauri::command]
#[specta::specta]
pub fn core_list_groups(state: State<'_, Arc<CoreState>>) -> Result<Vec<GroupDto>, ApiError> {
    let core = state.require_core()?;
    core.list_groups().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_create_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: CreateGroupInput,
) -> Result<GroupDto, ApiError> {
    let core = state.require_core()?;
    let created = core.create_group(&input).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "group.changed", &created);
    if created.proxy_id.is_some() {
        spawn_proxy_reconcile(
            app.clone(),
            Arc::clone(&state),
            Arc::clone(&core),
            Some(created.id.clone()),
        );
    }
    Ok(created)
}

#[tauri::command]
#[specta::specta]
pub fn core_update_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
    patch: GroupPatch,
) -> Result<GroupDto, ApiError> {
    let core = state.require_core()?;
    let outcome = core.update_group(&id, &patch).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "group.changed", &outcome.group);
    for account in &outcome.affected_accounts {
        state.emit_event(&app, &core, "account.changed", account);
    }
    if patch.proxy_id.is_some() {
        let probe_group_id = outcome
            .group
            .proxy_id
            .as_ref()
            .map(|_| outcome.group.id.clone());
        spawn_proxy_reconcile(
            app.clone(),
            Arc::clone(&state),
            Arc::clone(&core),
            probe_group_id,
        );
    }
    Ok(outcome.group)
}

#[tauri::command]
#[specta::specta]
pub fn core_remove_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<RemoveGroupResult, ApiError> {
    let core = state.require_core()?;
    let outcome = core.remove_group(&id).map_err(ApiError::from)?;
    state.emit_event(
        &app,
        &core,
        "group.changed",
        serde_json::json!({ "id": id, "removed": true }),
    );
    for account in &outcome.affected_accounts {
        state.emit_event(&app, &core, "account.changed", account);
    }
    spawn_proxy_reconcile(app.clone(), Arc::clone(&state), Arc::clone(&core), None);
    Ok(outcome.result)
}

#[tauri::command]
#[specta::specta]
pub fn core_get_settings(state: State<'_, Arc<CoreState>>) -> Result<AppSettingsDto, ApiError> {
    let core = state.require_core()?;
    core.get_settings().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_update_settings(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    patch: AppSettingsPatch,
) -> Result<AppSettingsDto, ApiError> {
    let core = state.require_core()?;
    let updated = core.update_settings(&patch).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "settings.changed", &updated);
    Ok(updated)
}

#[tauri::command]
#[specta::specta]
pub fn core_reset_key_and_secrets(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    confirm: bool,
) -> Result<CoreBootstrapDto, ApiError> {
    if !confirm {
        return Err(ApiError::validation(
            "重置主密钥必须经过用户明确二次确认（confirm = true）",
        ));
    }
    let core = state.reset_key_and_open()?;
    state.ensure_event_forwarder(&app, &core);
    let conn = state.connected_snapshot(&core);
    state.emit_connection(&app, &conn);
    state.emit_bootstrap(&app)
}

// -----------------------------------------------------------------------------
// P2 强类型单进程业务命令（网络 / 代理与订阅 / 接码邮箱 / 账号凭据与套餐查询）
// -----------------------------------------------------------------------------

fn to_json_value<T: serde::Serialize>(val: &T) -> Option<JsonValue> {
    serde_json::to_value(val)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
}

fn spawn_proxy_reconcile(
    app: AppHandle,
    state: Arc<CoreState>,
    core: Arc<KeeperCore>,
    region_group_id: Option<String>,
) {
    tauri::async_runtime::spawn(async move {
        let _ = core.proxies().reconcile().await;
        if let Ok(proxy_state) = core.proxies().get_state() {
            state.emit_event(&app, &core, "proxyState.changed", &proxy_state);
        }
        if let Some(group_id) = region_group_id {
            if let Ok(Some(group)) = core.get_group(&group_id) {
                if group.proxy_id.is_some()
                    && !group.tz_manual
                    && (group.timezone.is_none() || group.locale.is_none())
                {
                    let _ = core.proxies().resolve_region_for_group(&group).await;
                    if let Ok(Some(updated)) = core.get_group(&group_id) {
                        if updated.timezone != group.timezone || updated.locale != group.locale {
                            state.emit_event(&app, &core, "group.changed", &updated);
                        }
                    }
                }
            }
        }
    });
}

async fn run_proxy_operation<T, F, Fut>(
    app: &AppHandle,
    state: &CoreState,
    core: &KeeperCore,
    kind: &str,
    resource_id: Option<String>,
    work: F,
) -> Result<OperationDto, ApiError>
where
    T: serde::Serialize,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, keeper_core::error::CoreError>>,
{
    let started_at = now_iso();
    let mut op = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: kind.into(),
        resource_id,
        state: "running".into(),
        stage: Some("running".into()),
        message: None,
        progress: Some(0.0),
        blocks_update: false,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&op);
    state.emit_event(app, core, "operation.changed", &op);

    match work().await {
        Ok(value) => {
            let finished = now_iso();
            op.state = "succeeded".into();
            op.stage = None;
            op.progress = Some(1.0);
            op.updated_at = finished.clone();
            op.finished_at = Some(finished);
            op.result = to_json_value(&value);
        }
        Err(err) => {
            let api_err = ApiError::from(err);
            let finished = now_iso();
            op.state = "failed".into();
            op.stage = None;
            op.message = Some(api_err.message.clone());
            op.updated_at = finished.clone();
            op.finished_at = Some(finished);
            op.error = Some(api_err);
        }
    }
    let _ = core.save_operation(&op);
    state.emit_event(app, core, "operation.changed", &op);
    if let Ok(proxy_state) = core.proxies().get_state() {
        state.emit_event(app, core, "proxyState.changed", &proxy_state);
    }
    if op.state == "succeeded" {
        match kind {
            "proxy-import"
            | "proxy-subscription-edit"
            | "proxy-refresh"
            | "proxy-subscription-remove" => {
                emit_proxy_reference_accounts(app, state, core, None);
                core.temporary_windows().emit_changed();
                core.temporary_windows().emit_trash_changed();
            }
            "proxy-custom-save"
            | "proxy-custom-rename"
            | "proxy-node-rename"
            | "proxy-custom-remove"
            | "proxy-node-toggle" => {
                emit_proxy_reference_accounts(app, state, core, op.resource_id.as_deref());
                core.temporary_windows().emit_changed();
                core.temporary_windows().emit_trash_changed();
            }
            _ => {}
        }
    }
    Ok(op)
}

fn emit_proxy_reference_accounts(
    app: &AppHandle,
    state: &CoreState,
    core: &KeeperCore,
    proxy_id: Option<&str>,
) {
    let Ok(groups) = core.list_groups() else {
        return;
    };
    let matching_group_ids: std::collections::HashSet<&str> = groups
        .iter()
        .filter(|group| match proxy_id {
            Some(pid) => group.proxy_id.as_deref() == Some(pid),
            None => group.proxy_id.is_some(),
        })
        .map(|group| group.id.as_str())
        .collect();
    if matching_group_ids.is_empty() {
        return;
    }
    let Ok(accounts) = core.list_accounts() else {
        return;
    };
    for account in accounts {
        if account
            .group_id
            .as_deref()
            .is_some_and(|gid| matching_group_ids.contains(gid))
        {
            state.emit_event(app, core, "account.changed", &account);
        }
    }
}

#[tauri::command]
#[specta::specta]
pub fn core_network_get_capabilities() -> StrictNetworkCapabilitiesDto {
    get_strict_network_capabilities()
}

#[tauri::command]
#[specta::specta]
pub async fn core_network_get_config(
    state: State<'_, Arc<CoreState>>,
) -> Result<NetworkConfigResultDto, ApiError> {
    let core = state.require_core()?;
    core.proxies()
        .get_network_config_fresh(true)
        .await
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_network_update_config(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    config: NetworkConfig,
) -> Result<NetworkConfigResultDto, ApiError> {
    let core = state.require_core()?;
    let updated = core
        .proxies()
        .set_network_config(config)
        .await
        .map_err(ApiError::from)?;
    if let Ok(proxy_state) = core.proxies().get_state() {
        state.emit_event(&app, &core, "proxyState.changed", &proxy_state);
    }
    Ok(updated)
}

#[tauri::command]
#[specta::specta]
pub fn core_proxies_get_state(
    state: State<'_, Arc<CoreState>>,
) -> Result<CoreProxyStateDto, ApiError> {
    let core = state.require_core()?;
    core.proxies().get_state().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_import_subscription(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    url: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(&app, &state, &core, "proxy-import", None, || {
        core.proxies().import_subscription(&url)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_add_subscriptions(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AddSubscriptionsInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(&app, &state, &core, "proxy-import", None, || {
        core.proxies().add_subscriptions(input.urls, input.names)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_update_subscription(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: UpdateSubscriptionInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let id = input.id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-subscription-edit",
        Some(id.clone()),
        || {
            core.proxies()
                .update_subscription(&id, input.name, input.url)
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_refresh_subscriptions(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: RefreshSubscriptionsInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let res_id = input.ids.as_ref().and_then(|v| v.first().cloned());
    run_proxy_operation(&app, &state, &core, "proxy-refresh", res_id, || {
        core.proxies().refresh_subscriptions(input.ids)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_remove_subscription(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-subscription-remove",
        Some(id.clone()),
        || core.proxies().remove_subscription(&id),
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_refresh_subscription(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(&app, &state, &core, "proxy-refresh", None, || {
        core.proxies().refresh_subscription()
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_import_custom(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: ImportCustomProxyInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(&app, &state, &core, "proxy-custom-import", None, || {
        core.proxies()
            .import_custom(&input.input, input.protocol.as_deref())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub fn core_proxies_preview_custom_config(
    state: State<'_, Arc<CoreState>>,
    input: String,
) -> Result<CustomConfigPreviewResultDto, ApiError> {
    let core = state.require_core()?;
    core.proxies()
        .preview_custom_config(&input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_proxies_get_custom(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<CustomProxyDetailsDto, ApiError> {
    let core = state.require_core()?;
    core.proxies().get_custom(&id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_proxies_get_custom_config(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<CustomConfigDetailsDto, ApiError> {
    let core = state.require_core()?;
    core.proxies()
        .get_custom_config(&id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_save_custom(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    params: CustomProxyDetailsDto,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let res_id = params.id.clone();
    run_proxy_operation(&app, &state, &core, "proxy-custom-save", res_id, || async {
        let ok = core.proxies().save_custom(params).await?;
        Ok(serde_json::json!({ "ok": ok }))
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_save_custom_config(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: SaveCustomConfigInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let res_id = input.id.clone();
    run_proxy_operation(&app, &state, &core, "proxy-custom-save", res_id, || {
        core.proxies().save_custom_config(input)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_rename_custom(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
    name: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-rename",
        Some(id.clone()),
        || async {
            let ok = core.proxies().rename_custom(&id, &name)?;
            Ok(serde_json::json!({ "ok": ok }))
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_rename_node(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
    name: Option<String>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-node-rename",
        Some(id.clone()),
        || async { core.proxies().rename_node(&id, name.as_deref()) },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_remove_custom(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-remove",
        Some(id.clone()),
        || async {
            let ok = core.proxies().remove_custom(&id)?;
            Ok(serde_json::json!({ "ok": ok }))
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_set_runtime_directory(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    directory: Option<String>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(&app, &state, &core, "proxy-runtime-dir", None, || {
        core.proxies()
            .set_clash_verge_directory(directory.as_deref())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_set_node_enabled(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
    enabled: bool,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-node-toggle",
        Some(id.clone()),
        || core.proxies().set_node_enabled(&id, enabled),
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_set_node_direct_outbound(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: SetNodeDirectOutboundInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let mut ids = input.ids.unwrap_or_default();
    if let Some(single) = input.id {
        ids.push(single);
    }
    let res_id = (ids.len() == 1).then(|| ids[0].clone());
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-node-direct-outbound",
        res_id,
        || {
            core.proxies()
                .set_node_direct_outbound(ids, input.direct_outbound)
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_test_node(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-test",
        Some(id.clone()),
        || async {
            let measured = core.proxies().test_node(&id).await?;
            state.emit_event(&app, &core, "proxyNode.tested", &measured);
            Ok(measured)
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_proxies_test_all(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TestAllNodesInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let started_at = now_iso();
    let initial = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "proxy-test-all".into(),
        resource_id: None,
        state: "running".into(),
        stage: Some("testing".into()),
        message: Some("正在测速".into()),
        progress: Some(0.0),
        blocks_update: false,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    tokio::spawn(async move {
        let app_for_progress = app.clone();
        let state_for_progress = Arc::clone(&bg_state);
        let core_for_progress = Arc::clone(&bg_core);
        let op_id = bg_op.id.clone();
        let started = bg_op.started_at.clone();

        let res = bg_core
            .proxies()
            .test_all_nodes(input, |progress| {
                state_for_progress.emit_event(
                    &app_for_progress,
                    &core_for_progress,
                    "proxyNode.tested",
                    &progress.result,
                );
                let tick = OperationDto {
                    id: op_id.clone(),
                    kind: "proxy-test-all".into(),
                    resource_id: None,
                    state: "running".into(),
                    stage: Some("testing".into()),
                    message: Some(format!(
                        "已测试 {}/{}：{}",
                        progress.done, progress.total, progress.node_name
                    )),
                    progress: Some(f64::from(progress.done) / f64::from(progress.total.max(1))),
                    blocks_update: false,
                    started_at: started.clone(),
                    updated_at: now_iso(),
                    finished_at: None,
                    result: None,
                    error: None,
                };
                state_for_progress.emit_event(
                    &app_for_progress,
                    &core_for_progress,
                    "operation.changed",
                    &tick,
                );
            })
            .await;

        let finished = now_iso();
        match res {
            Ok(summary) => {
                bg_op.state = "succeeded".into();
                bg_op.stage = None;
                bg_op.progress = Some(1.0);
                bg_op.message = Some(format!("已完成 {} 个节点测速", summary.total));
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&summary);
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = "failed".into();
                bg_op.stage = None;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = bg_core.save_operation(&bg_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
        if let Ok(proxy_state) = bg_core.proxies().get_state() {
            bg_state.emit_event(&app, &bg_core, "proxyState.changed", &proxy_state);
        }
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub fn core_mail_get_settings(
    state: State<'_, Arc<CoreState>>,
) -> Result<MailSettingsDto, ApiError> {
    let core = state.require_core()?;
    core.get_mail_settings().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_mail_update_settings(
    state: State<'_, Arc<CoreState>>,
    patch: MailSettingsPatch,
) -> Result<MailSettingsDto, ApiError> {
    let core = state.require_core()?;
    core.update_mail_settings(&patch).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_mail_test_connection(
    state: State<'_, Arc<CoreState>>,
    input: MailTestInput,
) -> Result<MailTestResultDto, ApiError> {
    let core = state.require_core()?;
    core.test_mail_connection(&input)
        .await
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_accounts_set_credentials(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountCredentialsInput,
) -> Result<AccountView, ApiError> {
    let core = state.require_core()?;
    let updated = core
        .set_account_credentials(&input)
        .map_err(ApiError::from)?;
    state.emit_event(&app, &core, "account.changed", &updated);
    Ok(updated)
}

#[tauri::command]
#[specta::specta]
pub fn core_accounts_read_access_tokens(
    state: State<'_, Arc<CoreState>>,
    ids: Vec<String>,
) -> Result<AccountTokensResultDto, ApiError> {
    let core = state.require_core()?;
    core.read_access_tokens(&ids).map_err(ApiError::from)
}

async fn start_account_query_operation(
    app: AppHandle,
    state: Arc<CoreState>,
    ids: Vec<String>,
    proxy_id: String,
    promo_only: bool,
    single: bool,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let (unique_ids, cancel) = core
        .begin_account_query(&ids, &proxy_id, promo_only, single)
        .map_err(ApiError::from)?;

    let subject = if promo_only { "优惠" } else { "套餐" };
    let kind = if promo_only {
        "account-promo-check"
    } else if single {
        "account-plan-check-single"
    } else {
        "account-plan-check"
    };
    let resource_id = (unique_ids.len() == 1).then(|| unique_ids[0].clone());
    let started_at = now_iso();
    let initial = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: kind.into(),
        resource_id: resource_id.clone(),
        state: "running".into(),
        stage: Some("queued".into()),
        message: Some(format!("等待查询 {} 个账号的{subject}", unique_ids.len())),
        progress: Some(0.0),
        blocks_update: true,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    struct QuerySlotGuard(Arc<KeeperCore>);
    impl Drop for QuerySlotGuard {
        fn drop(&mut self) {
            self.0.finish_account_query();
        }
    }

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    tokio::spawn(async move {
        let _query_slot = QuerySlotGuard(Arc::clone(&bg_core));
        let app_prog = app.clone();
        let state_prog = Arc::clone(&bg_state);
        let core_prog = Arc::clone(&bg_core);
        let op_id = bg_op.id.clone();
        let op_kind = bg_op.kind.clone();
        let op_res_id = resource_id.clone();
        let op_started = bg_op.started_at.clone();

        let app_status = app.clone();
        let state_status = Arc::clone(&bg_state);
        let core_status = Arc::clone(&bg_core);

        let res = bg_core
            .execute_account_query(
                &unique_ids,
                &proxy_id,
                promo_only,
                cancel.clone(),
                move |done, total, succeeded, failed| {
                    let tick = OperationDto {
                        id: op_id.clone(),
                        kind: op_kind.clone(),
                        resource_id: op_res_id.clone(),
                        state: "running".into(),
                        stage: Some("checking".into()),
                        message: Some(format!(
                            "已查询 {done}/{total} 个账号，成功 {succeeded} 个，失败 {failed} 个"
                        )),
                        progress: Some(f64::from(done) / f64::from(total.max(1))),
                        blocks_update: true,
                        started_at: op_started.clone(),
                        updated_at: now_iso(),
                        finished_at: None,
                        result: None,
                        error: None,
                    };
                    state_prog.emit_event(&app_prog, &core_prog, "operation.changed", &tick);
                },
                move |patch| {
                    state_status.emit_event(
                        &app_status,
                        &core_status,
                        "accountStatus.changed",
                        &patch,
                    );
                },
            )
            .await;

        drop(_query_slot);
        let finished = now_iso();
        match res {
            Ok(summary) => {
                bg_op.state = "succeeded".into();
                bg_op.stage = None;
                bg_op.progress = Some(1.0);
                bg_op.blocks_update = false;
                bg_op.message = Some(format!(
                    "已查询 {}/{} 个账号，成功 {} 个，失败 {} 个",
                    summary.total,
                    summary.total,
                    summary.succeeded,
                    summary.failures.len()
                ));
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&summary);
            }
            Err(err) if cancel.is_cancelled() => {
                bg_op.state = "cancelled".into();
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(err.message);
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = "failed".into();
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = bg_core.save_operation(&bg_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_check_plans(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountPlanQueryInput,
) -> Result<OperationDto, ApiError> {
    start_account_query_operation(
        app,
        Arc::clone(&state),
        input.ids,
        input.proxy_id,
        false,
        input.single == Some(true),
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_check_promos(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountPromoQueryInput,
) -> Result<OperationDto, ApiError> {
    start_account_query_operation(
        app,
        Arc::clone(&state),
        input.ids,
        input.proxy_id,
        true,
        false,
    )
    .await
}

// -----------------------------------------------------------------------------
// P3a BrowserRun / 打开网页 / 状态与优惠巡检 / 浏览器环境 / 临时窗口与 Profile 导入
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn spawn_async_operation<T, F, Fut>(
    app: AppHandle,
    state: Arc<CoreState>,
    core: Arc<KeeperCore>,
    kind: &str,
    resource_id: Option<String>,
    blocks_update: bool,
    initial_message: Option<String>,
    work: F,
) -> OperationDto
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, keeper_core::error::CoreError>> + Send + 'static,
{
    let started_at = now_iso();
    let initial = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: kind.into(),
        resource_id,
        state: "running".into(),
        stage: Some("running".into()),
        message: initial_message,
        progress: Some(0.0),
        blocks_update,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let mut bg_op = initial.clone();
    let op_id = initial.id.clone();
    tokio::spawn(async move {
        let res = work(op_id).await;
        let finished = now_iso();
        match res {
            Ok(value) => {
                bg_op.state = "succeeded".into();
                bg_op.stage = None;
                bg_op.progress = Some(1.0);
                bg_op.blocks_update = false;
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&value);
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = if api_err.code == codes::CANCELLED {
                    "cancelled".into()
                } else {
                    "failed".into()
                };
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = core.save_operation(&bg_op);
        state.emit_event(&app, &core, "operation.changed", &bg_op);
    });

    initial
}

#[tauri::command]
#[specta::specta]
pub fn core_browser_runs_list(
    state: State<'_, Arc<CoreState>>,
) -> Result<BrowserRunListResultDto, ApiError> {
    let core = state.require_core()?;
    Ok(core.list_browser_runs())
}

#[tauri::command]
#[specta::specta]
pub async fn core_browser_runs_close(
    state: State<'_, Arc<CoreState>>,
    browser_run_id: String,
) -> Result<BrowserRunCloseResultDto, ApiError> {
    let core = state.require_core()?;
    Ok(core.close_browser_run(&browser_run_id).await)
}

#[tauri::command]
#[specta::specta]
pub fn core_browser_list_open_pages(
    state: State<'_, Arc<CoreState>>,
) -> Result<BTreeMap<String, OpenPageEntryDto>, ApiError> {
    let core = state.require_core()?;
    Ok(core.list_open_pages())
}

#[tauri::command]
#[specta::specta]
pub async fn core_browser_open_page(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    account_id: String,
    url: Option<String>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "open-page-start",
        Some(account_id),
        false,
        Some("正在启动 Chrome 窗口".into()),
        move |op_id| async move {
            core_bg
                .open_page(&aid_bg, url.as_deref(), Some(op_id))
                .await
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_browser_close_page(
    state: State<'_, Arc<CoreState>>,
    account_id: String,
) -> Result<RemoveAccountResult, ApiError> {
    let core = state.require_core()?;
    let closed = core.close_page(&account_id).await.map_err(ApiError::from)?;
    Ok(RemoveAccountResult { ok: closed })
}

#[tauri::command]
#[specta::specta]
pub fn core_accounts_get_status(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<AccountStatusResultDto, ApiError> {
    let core = state.require_core()?;
    core.get_account_status(&id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_refresh_status(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountRefreshStatusInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id = input.id.clone();
    let proxy_id = input.proxy_id.clone();
    let started_at = now_iso();
    let initial = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "account-status-refresh".into(),
        resource_id: Some(input.id),
        state: "running".into(),
        stage: Some("running".into()),
        message: Some("正在巡检账号登录状态".into()),
        progress: Some(0.0),
        blocks_update: true,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let mut bg_op = initial.clone();
    let op_id = initial.id.clone();
    tokio::spawn(async move {
        let res = core_bg
            .refresh_account_status(&id, proxy_id.as_deref(), Some(op_id), None)
            .await;
        let finished = now_iso();
        match res {
            Ok(status) => {
                if let Some(failure) =
                    keeper_core::browser::inspection::status_refresh_failure(&status)
                {
                    bg_op.state = "failed".into();
                    bg_op.stage = None;
                    bg_op.blocks_update = false;
                    bg_op.message = Some(failure);
                } else {
                    bg_op.state = "succeeded".into();
                    bg_op.stage = None;
                    bg_op.progress = Some(1.0);
                    bg_op.blocks_update = false;
                }
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&status);
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = if api_err.code == codes::CANCELLED {
                    "cancelled".into()
                } else {
                    "failed".into()
                };
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = core_bg.save_operation(&bg_op);
        bg_state.emit_event(&app, &core_bg, "operation.changed", &bg_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_inspect(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountInspectInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let total_count = input.ids.len();
    let resource_id = (total_count == 1).then(|| input.ids[0].clone());
    let started_at = now_iso();
    let initial = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "account-inspection".into(),
        resource_id: resource_id.clone(),
        state: "running".into(),
        stage: Some("checking".into()),
        message: Some(format!("准备巡检 {total_count} 个账号")),
        progress: Some(0.0),
        blocks_update: true,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    tokio::spawn(async move {
        let app_p = app.clone();
        let state_p = Arc::clone(&bg_state);
        let core_p = Arc::clone(&bg_core);
        let op_id = bg_op.id.clone();
        let op_res = resource_id.clone();
        let op_started = bg_op.started_at.clone();

        let res = bg_core
            .inspect_accounts(
                &input.ids,
                input.proxy_id.as_deref(),
                input.auto_relogin == Some(true),
                Some(bg_op.id.clone()),
                None,
                move |done, total, succeeded, failed| {
                    let tick = OperationDto {
                        id: op_id.clone(),
                        kind: "account-inspection".into(),
                        resource_id: op_res.clone(),
                        state: "running".into(),
                        stage: Some("checking".into()),
                        message: Some(format!(
                            "已巡检 {done}/{total} 个账号，在线 {succeeded} 个，异常 {failed} 个"
                        )),
                        progress: Some(f64::from(done) / f64::from(total.max(1))),
                        blocks_update: true,
                        started_at: op_started.clone(),
                        updated_at: now_iso(),
                        finished_at: None,
                        result: None,
                        error: None,
                    };
                    state_p.emit_event(&app_p, &core_p, "operation.changed", &tick);
                },
            )
            .await;

        let finished = now_iso();
        match res {
            Ok(summary) => {
                bg_op.state = "succeeded".into();
                bg_op.stage = None;
                bg_op.progress = Some(1.0);
                bg_op.blocks_update = false;
                bg_op.message = Some(format!(
                    "已巡检 {}/{} 个账号，在线 {} 个，异常 {} 个",
                    summary.total,
                    summary.total,
                    summary.succeeded,
                    summary.failures.len()
                ));
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&summary);
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = "failed".into();
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = bg_core.save_operation(&bg_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub fn core_environments_get(
    state: State<'_, Arc<CoreState>>,
    account_id: String,
) -> Result<EnvironmentStateResultDto, ApiError> {
    let core = state.require_core()?;
    core.get_account_environment(&account_id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_environments_update(
    state: State<'_, Arc<CoreState>>,
    input: EnvironmentUpdateInput,
) -> Result<EnvironmentStateResultDto, ApiError> {
    let core = state.require_core()?;
    core.update_account_environment(&input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_environments_reset(
    state: State<'_, Arc<CoreState>>,
    input: EnvironmentResetInput,
) -> Result<EnvironmentStateResultDto, ApiError> {
    let core = state.require_core()?;
    core.reset_account_environment(&input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_list(
    state: State<'_, Arc<CoreState>>,
) -> Result<Vec<TemporaryWindowResultDto>, ApiError> {
    let core = state.require_core()?;
    core.temporary_windows().list().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_save(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowSaveInput,
) -> Result<TemporaryWindowResultDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let saved = core
        .temporary_windows()
        .save(&input)
        .map_err(ApiError::from)?;
    spawn_proxy_reconcile(app, Arc::clone(&state), core, None);
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_open(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-open",
        Some(id),
        false,
        Some("正在启动临时窗口".into()),
        move |op_id| async move {
            let ok = core_bg
                .temporary_windows()
                .open(&id_bg, Some(op_id))
                .await?;
            Ok(RemoveAccountResult { ok })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_close(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-close",
        Some(id),
        false,
        Some("正在关闭临时窗口".into()),
        move |_| async move {
            let ok = core_bg.temporary_windows().close(&id_bg).await?;
            Ok(RemoveAccountResult { ok })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_remove(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    let app_reconcile = app.clone();
    let state_reconcile = Arc::clone(&state);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-remove",
        Some(id),
        true,
        Some("正在移入回收站".into()),
        move |_| async move {
            let ok = core_bg.temporary_windows().remove(&id_bg).await?;
            spawn_proxy_reconcile(app_reconcile, state_reconcile, Arc::clone(&core_bg), None);
            Ok(RemoveAccountResult { ok })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_detect_region(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-detectRegion",
        Some(id),
        false,
        Some("正在探测出口地区与时区".into()),
        move |_| async move { core_bg.temporary_windows().detect_region(&id_bg).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_clear_data(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowClearDataInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = input.id.clone();
    let clear_linked = input.clear_linked_accounts == Some(true);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-clearData",
        Some(input.id),
        true,
        Some("正在清空临时窗口数据".into()),
        move |_| async move {
            let ok = core_bg
                .temporary_windows()
                .clear_data(&id_bg, clear_linked)
                .await?;
            Ok(RemoveAccountResult { ok })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_scan_chrome_profiles(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: ChromeProfileScanParamsInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-scanChromeProfiles",
        None,
        false,
        Some("正在扫描本机 Chrome Profile".into()),
        move |_| async move {
            core_bg
                .temporary_windows()
                .scan_chrome_profiles(input.user_data_dir)
                .await
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_import_chrome_profiles(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: ChromeProfileImportParamsInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let started_at = now_iso();
    let initial = OperationDto {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "temporary-window-importChromeProfiles".into(),
        resource_id: None,
        state: "running".into(),
        stage: Some("importing".into()),
        message: Some("正在准备导入 Chrome Profile".into()),
        progress: Some(0.0),
        blocks_update: true,
        started_at: started_at.clone(),
        updated_at: started_at,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    tokio::spawn(async move {
        let app_p = app.clone();
        let state_p = Arc::clone(&bg_state);
        let core_p = Arc::clone(&bg_core);
        let op_id = bg_op.id.clone();
        let op_started = bg_op.started_at.clone();

        let res = bg_core
            .temporary_windows()
            .import_chrome_profiles(input, bg_op.id.clone(), move |stage, msg, progress| {
                let tick = OperationDto {
                    id: op_id.clone(),
                    kind: "temporary-window-importChromeProfiles".into(),
                    resource_id: None,
                    state: "running".into(),
                    stage: Some(stage.to_string()),
                    message: Some(msg),
                    progress: Some(progress),
                    blocks_update: true,
                    started_at: op_started.clone(),
                    updated_at: now_iso(),
                    finished_at: None,
                    result: None,
                    error: None,
                };
                state_p.emit_event(&app_p, &core_p, "operation.changed", &tick);
            })
            .await;

        let finished = now_iso();
        match res {
            Ok(summary) => {
                bg_op.state = "succeeded".into();
                bg_op.stage = None;
                bg_op.progress = Some(1.0);
                bg_op.blocks_update = false;
                bg_op.message = Some(if summary.failed_count > 0 {
                    format!(
                        "已完成导入：成功 {} 个，失败 {} 个",
                        summary.succeeded_count, summary.failed_count
                    )
                } else {
                    format!("成功导入 {} 个 Chrome Profile", summary.succeeded_count)
                });
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&summary);
                spawn_proxy_reconcile(
                    app.clone(),
                    Arc::clone(&bg_state),
                    Arc::clone(&bg_core),
                    None,
                );
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = "failed".into();
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = bg_core.save_operation(&bg_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_list_trash(
    state: State<'_, Arc<CoreState>>,
) -> Result<Vec<TemporaryWindowTrashItemDto>, ApiError> {
    let core = state.require_core()?;
    core.temporary_windows()
        .list_trash()
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_restore(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowRestoreInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = input.id.clone();
    let app_reconcile = app.clone();
    let state_reconcile = Arc::clone(&state);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-restore",
        Some(input.id),
        true,
        Some("正在恢复临时窗口".into()),
        move |_| async move {
            let restored = core_bg
                .temporary_windows()
                .restore(&id_bg, input.proxy_id.as_deref())
                .await?;
            spawn_proxy_reconcile(app_reconcile, state_reconcile, Arc::clone(&core_bg), None);
            Ok(restored)
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_purge_trash(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-purgeTrash",
        Some(id),
        true,
        Some("正在彻底删除临时窗口".into()),
        move |_| async move {
            let ok = core_bg.temporary_windows().purge_trash(&id_bg).await?;
            Ok(RemoveAccountResult { ok })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_temporary_windows_empty_trash(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "temporary-window-emptyTrash",
        None,
        true,
        Some("正在清空临时窗口回收站".into()),
        move |_| async move { core_bg.temporary_windows().empty_trash().await },
    ))
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_list_homepage_presets(
    state: State<'_, Arc<CoreState>>,
) -> Result<Vec<TemporaryWindowHomepagePresetDto>, ApiError> {
    let core = state.require_core()?;
    core.temporary_windows()
        .list_homepage_presets()
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_add_homepage_preset(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowHomepagePresetAddInput,
) -> Result<Vec<TemporaryWindowHomepagePresetDto>, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .add_homepage_preset(input.label.as_deref(), &input.url)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_remove_homepage_preset(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<Vec<TemporaryWindowHomepagePresetDto>, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .remove_homepage_preset(&id)
        .map_err(ApiError::from)
}

// -----------------------------------------------------------------------------
// P3b 交互式登录、自动对话、选择器自检、自动重登、会话集、历史与 iCloud 隐私邮箱命令
// -----------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn core_browser_start_login(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: LoginStartInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);

    let op_id = format!("op_{}", uuid::Uuid::new_v4().simple());
    let started = core
        .start_login(
            &input.account_id,
            LoginOptions {
                force: input.force == Some(true),
                close_on_success: input.close_on_success != Some(false),
                check_promo_on_success: input.check_promo_on_success == Some(true),
            },
            Some(op_id.clone()),
        )
        .await
        .map_err(ApiError::from)?;

    let now = now_iso();
    let initial_state = if started.task.status == "waiting" {
        "waiting_user"
    } else {
        "running"
    };
    let initial = OperationDto {
        id: op_id,
        kind: "account-login".into(),
        resource_id: Some(input.account_id.clone()),
        state: initial_state.into(),
        stage: Some(started.task.status.clone()),
        message: Some(started.task.message.clone()),
        progress: None,
        blocks_update: true,
        started_at: now.clone(),
        updated_at: now,
        finished_at: None,
        result: to_json_value(&serde_json::json!({
            "taskId": started.task_id,
            "reused": started.reused,
        })),
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    let mut updates = started.updates;
    let task_id = started.task_id;
    tokio::spawn(async move {
        loop {
            let current = updates.borrow().clone();
            bg_op.updated_at = now_iso();
            bg_op.message = Some(current.message.clone());

            if is_terminal_login_status(&current.status) {
                bg_op.blocks_update = false;
                bg_op.finished_at = current.finished_at.clone().or_else(|| Some(now_iso()));
                bg_op.result = to_json_value(&current);
                match current.status.as_str() {
                    "success" => {
                        bg_op.state = "succeeded".into();
                        bg_op.stage = Some("complete".into());
                    }
                    "timeout" => {
                        bg_op.state = "timed_out".into();
                        bg_op.stage = None;
                        bg_op.error = Some(ApiError::new(
                            current.code.unwrap_or_else(|| codes::TIMEOUT.into()),
                            current.message,
                            true,
                        ));
                    }
                    _ => {
                        bg_op.state = "failed".into();
                        bg_op.stage = None;
                        bg_op.error = Some(ApiError::new(
                            current.code.unwrap_or_else(|| codes::INTERNAL.into()),
                            current.message,
                            false,
                        ));
                    }
                }
                let _ = bg_core.save_operation(&bg_op);
                bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
                break;
            }

            bg_op.state = if current.status == "waiting" {
                "waiting_user".into()
            } else {
                "running".into()
            };
            bg_op.stage = Some(current.status.clone());
            bg_op.result = to_json_value(&serde_json::json!({ "taskId": task_id }));
            let _ = bg_core.save_operation(&bg_op);
            bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);

            if updates.changed().await.is_err() {
                break;
            }
        }
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub fn core_browser_get_task(
    state: State<'_, Arc<CoreState>>,
    task_id: String,
) -> Result<LoginTaskDto, ApiError> {
    let core = state.require_core()?;
    core.get_login_task(&task_id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_run_now(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "account-run",
        Some(id),
        true,
        Some("正在启动 Chrome 并执行自动对话".into()),
        move |op_id| async move { core_bg.run_account_now(&id_bg, Some(op_id), None).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_check_selectors(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: SelectorCheckInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);

    let now = now_iso();
    let initial = OperationDto {
        id: format!("op_{}", uuid::Uuid::new_v4().simple()),
        kind: "account-selector-check".into(),
        resource_id: Some(input.id.clone()),
        state: "running".into(),
        stage: Some("browser".into()),
        message: Some("正在启动 Chrome 并检查选择器".into()),
        progress: None,
        blocks_update: true,
        started_at: now.clone(),
        updated_at: now,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    let deep = input.deep == Some(true);
    tokio::spawn(async move {
        let res = bg_core
            .check_account_selectors(&input.id, deep, Some(bg_op.id.clone()), None)
            .await;
        let finished = now_iso();
        match res {
            Ok(report) => {
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.blocks_update = false;
                bg_op.result = to_json_value(&report);
                if report.ok {
                    bg_op.state = "succeeded".into();
                    bg_op.stage = Some("complete".into());
                    bg_op.message = Some(report.summary);
                } else {
                    bg_op.state = "failed".into();
                    bg_op.stage = None;
                    bg_op.message = Some(report.summary.clone());
                    bg_op.error = Some(ApiError::new(
                        report.code.unwrap_or_else(|| codes::INTERNAL.into()),
                        report.summary,
                        false,
                    ));
                }
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = "failed".into();
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = bg_core.save_operation(&bg_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_relogin(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountReloginInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);

    if input.ids.is_empty() {
        return Err(ApiError::validation("请至少选择一个账号"));
    }
    let resource_id = if input.ids.len() == 1 {
        Some(input.ids[0].clone())
    } else {
        None
    };

    let now = now_iso();
    let total_count = input.ids.len();
    let initial = OperationDto {
        id: format!("op_{}", uuid::Uuid::new_v4().simple()),
        kind: "account-relogin".into(),
        resource_id: resource_id.clone(),
        state: "running".into(),
        stage: Some("relogin".into()),
        message: Some(format!("正在自动重登 {total_count} 个账号")),
        progress: Some(0.0),
        blocks_update: true,
        started_at: now.clone(),
        updated_at: now,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let mut bg_op = initial.clone();
    tokio::spawn(async move {
        let app_p = app.clone();
        let state_p = Arc::clone(&bg_state);
        let core_p = Arc::clone(&bg_core);
        let op_id = bg_op.id.clone();
        let op_res = resource_id.clone();
        let op_started = bg_op.started_at.clone();

        let res = bg_core
            .relogin_accounts(
                &input.ids,
                input.proxy_id.as_deref(),
                input.force == Some(true),
                input.headless,
                Some(bg_op.id.clone()),
                None,
                move |done, total, succeeded, failed| {
                    let tick = OperationDto {
                        id: op_id.clone(),
                        kind: "account-relogin".into(),
                        resource_id: op_res.clone(),
                        state: "running".into(),
                        stage: Some("relogin".into()),
                        message: Some(format!(
                            "已重登 {done}/{total} 个账号，成功 {succeeded} 个，失败 {failed} 个"
                        )),
                        progress: Some(f64::from(done) / f64::from(total.max(1))),
                        blocks_update: true,
                        started_at: op_started.clone(),
                        updated_at: now_iso(),
                        finished_at: None,
                        result: None,
                        error: None,
                    };
                    state_p.emit_event(&app_p, &core_p, "operation.changed", &tick);
                },
            )
            .await;

        let finished = now_iso();
        match res {
            Ok(summary) => {
                bg_op.state = "succeeded".into();
                bg_op.stage = None;
                bg_op.progress = Some(1.0);
                bg_op.blocks_update = false;
                bg_op.message = Some(format!(
                    "已重登 {}/{} 个账号，成功 {} 个，失败 {} 个",
                    summary.total,
                    summary.total,
                    summary.succeeded,
                    summary.failures.len()
                ));
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.result = to_json_value(&summary);
            }
            Err(err) => {
                let api_err = ApiError::from(err);
                bg_op.state = if api_err.code == codes::CANCELLED {
                    "cancelled".into()
                } else {
                    "failed".into()
                };
                bg_op.stage = None;
                bg_op.blocks_update = false;
                bg_op.message = Some(api_err.message.clone());
                bg_op.updated_at = finished.clone();
                bg_op.finished_at = Some(finished);
                bg_op.error = Some(api_err);
            }
        }
        let _ = bg_core.save_operation(&bg_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &bg_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub fn core_conversations_list(
    state: State<'_, Arc<CoreState>>,
) -> Result<BTreeMap<String, ConversationSetDto>, ApiError> {
    let core = state.require_core()?;
    core.list_conversations().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_conversations_upsert(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: ConversationUpsertInput,
) -> Result<ConversationSetDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let saved = core
        .upsert_conversation(&input.name, &input.set)
        .map_err(ApiError::from)?;
    state.emit_event(
        &app,
        &core,
        "conversation.changed",
        serde_json::json!({ "name": input.name.trim(), "set": saved }),
    );
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub fn core_conversations_remove(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    name: String,
) -> Result<RemoveAccountResult, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let ok = core.remove_conversation(&name).map_err(ApiError::from)?;
    state.emit_event(
        &app,
        &core,
        "conversation.changed",
        serde_json::json!({ "name": name.trim(), "removed": true }),
    );
    Ok(RemoveAccountResult { ok })
}

#[tauri::command]
#[specta::specta]
pub fn core_history_query(
    state: State<'_, Arc<CoreState>>,
    input: HistoryQueryInput,
) -> Result<Vec<HistoryEntryDto>, ApiError> {
    let core = state.require_core()?;
    core.query_history(&input.account_id, input.limit)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_history_list_accounts(
    state: State<'_, Arc<CoreState>>,
) -> Result<Vec<HistoryAccountDto>, ApiError> {
    let core = state.require_core()?;
    core.list_history_accounts().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_get_state(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<IcloudStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    Ok(core.icloud().state())
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_save_config(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    config: JsonValue,
) -> Result<IcloudStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let val = serde_json::to_value(&config)
        .map_err(|e| ApiError::validation(format!("iCloud 配置格式无效：{e}")))?;
    core.icloud().save_config(&val).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_open(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "icloud-open",
        Some("icloud_primary".into()),
        true,
        Some("正在打开 iCloud 登录浏览器".into()),
        move |op_id| async move { core_bg.icloud().open(Some(op_id)).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_close(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "icloud-close",
        Some("icloud_primary".into()),
        true,
        Some("正在关闭 iCloud 浏览器".into()),
        move |_| async move { core_bg.icloud().close().await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_sync(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "icloud-sync",
        Some("icloud_primary".into()),
        true,
        Some("正在同步 iCloud 隐藏邮件列表".into()),
        move |op_id| async move { core_bg.icloud().sync(Some(op_id)).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_create(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "icloud-create",
        Some("icloud_primary".into()),
        true,
        Some("正在申请 1 个 iCloud 隐藏邮件地址".into()),
        move |op_id| async move { core_bg.icloud().create(Some(op_id)).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_run_now(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    Ok(spawn_async_operation(
        app,
        Arc::clone(&state),
        core,
        "icloud-runNow",
        Some("icloud_primary".into()),
        true,
        Some("正在立即执行一轮 iCloud 自动申请".into()),
        move |op_id| async move { core_bg.icloud().run_now(Some(op_id)).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_delete(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudDeleteInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);

    let total = input.emails.len();
    let now = now_iso();
    let initial = OperationDto {
        id: format!("op_{}", uuid::Uuid::new_v4().simple()),
        kind: "icloud-delete".into(),
        resource_id: Some("icloud_primary".into()),
        state: "running".into(),
        stage: Some("queued".into()),
        message: Some(format!("等待删除 {total} 个邮箱")),
        progress: Some(0.0),
        blocks_update: true,
        started_at: now.clone(),
        updated_at: now,
        finished_at: None,
        result: None,
        error: None,
    };
    let _ = core.save_operation(&initial);
    state.emit_event(&app, &core, "operation.changed", &initial);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let op_shared = Arc::new(Mutex::new(initial.clone()));
    let op_for_progress = Arc::clone(&op_shared);
    let app_p = app.clone();
    let state_p = Arc::clone(&bg_state);
    let core_p = Arc::clone(&bg_core);

    tokio::spawn(async move {
        let on_progress = Arc::new(move |patch: IcloudDeleteProgress| {
            let snapshot = {
                let mut op = op_for_progress.lock().unwrap();
                if let Some(st) = patch.state {
                    op.state = st;
                }
                op.stage = Some(patch.stage);
                op.progress = Some(patch.progress);
                op.message = Some(patch.message);
                op.result = to_json_value(&patch.result);
                if let Some(b) = patch.blocks_update {
                    op.blocks_update = b;
                }
                op.updated_at = now_iso();
                op.clone()
            };
            let _ = core_p.save_operation(&snapshot);
            state_p.emit_event(&app_p, &core_p, "operation.changed", &snapshot);
        });

        let op_id = op_shared.lock().unwrap().id.clone();
        let res = bg_core
            .icloud()
            .delete(&input.emails, Some(op_id), Some(on_progress))
            .await;

        let finished = now_iso();
        let final_op = {
            let mut op = op_shared.lock().unwrap();
            op.updated_at = finished.clone();
            op.finished_at = Some(finished);
            op.blocks_update = false;
            match res {
                Ok(val) => {
                    let cancelled = val.get("cancelled").and_then(|v| v.as_bool()) == Some(true);
                    if cancelled {
                        op.state = "cancelled".into();
                        op.stage = Some("cancelled".into());
                    } else {
                        op.state = "succeeded".into();
                        op.stage = Some("complete".into());
                        op.progress = Some(1.0);
                        let count = val.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                        let skipped = val.get("skipped").and_then(|v| v.as_u64()).unwrap_or(0);
                        op.message =
                            Some(format!("删除完成：已删除 {count} 个，跳过 {skipped} 个"));
                    }
                    op.result = to_json_value(&val);
                }
                Err(err) => {
                    let api_err = ApiError::from(err);
                    op.state = "failed".into();
                    op.stage = None;
                    op.message = Some(api_err.message.clone());
                    op.error = Some(api_err);
                }
            }
            op.clone()
        };
        let _ = bg_core.save_operation(&final_op);
        bg_state.emit_event(&app, &bg_core, "operation.changed", &final_op);
    });

    Ok(initial)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_cancel_delete(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<IcloudStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud().cancel_delete().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_stop(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<IcloudStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud().stop().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_update_local(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudLocalUpdateInput,
) -> Result<IcloudStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud().update_local(&input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_acknowledge(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<IcloudStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud().acknowledge().map_err(ApiError::from)
}

// -----------------------------------------------------------------------------
// 壳层命令（统一纳入 tauri-specta 导出与调用分发）
// -----------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn get_startup_info(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<StartupInfo, ApiError> {
    let settings = state.settings.lock().await.clone();
    Ok(StartupInfo {
        version: app.package_info().version.to_string(),
        data_directory: state.paths.data_directory.to_string_lossy().to_string(),
        cache_directory: state.paths.cache_directory.to_string_lossy().to_string(),
        state_directory: state.paths.state_directory.to_string_lossy().to_string(),
        agent_log_file: state.paths.agent_log_file.to_string_lossy().to_string(),
        ipc_key_file: state.paths.ipc_key_file.to_string_lossy().to_string(),
        endpoint: "in-process://keeper-core".into(),
        is_development: state.paths.is_development,
        initialized: state.paths.data_directory_initialized() || state.current_core().is_some(),
        bootstrap_warning: state.paths.bootstrap_warning.clone(),
        core_error: state.startup_error(),
        settings,
    })
}

#[tauri::command]
#[specta::specta]
pub async fn connect_agent(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    start: bool,
) -> Result<ConnectionSnapshot, ApiError> {
    if !start && !state.paths.data_directory_initialized() && state.current_core().is_none() {
        let snapshot = ConnectionSnapshot {
            connected: false,
            status: "未初始化".into(),
            detail: "尚未初始化数据目录".into(),
            agent_version: None,
            instance_id: None,
        };
        state.emit_connection(&app, &snapshot);
        return Ok(snapshot);
    }

    match state.try_open_core() {
        Ok(core) => {
            state.ensure_event_forwarder(&app, &core);
            let snapshot = state.connected_snapshot(&core);
            state.emit_connection(&app, &snapshot);
            state.emit_bootstrap(&app)?;
            Ok(snapshot)
        }
        Err(error) => {
            let snapshot = ConnectionSnapshot {
                connected: false,
                status: "核心启动受阻".into(),
                detail: error.message.clone(),
                agent_version: None,
                instance_id: None,
            };
            state.emit_connection(&app, &snapshot);
            Err(error)
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn refresh_bootstrap(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<(), ApiError> {
    state.emit_bootstrap(&app)?;
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn save_settings(
    state: State<'_, Arc<CoreState>>,
    next: DesktopSettings,
) -> Result<(), ApiError> {
    settings::save(&state.paths.settings_file, &next)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    *state.settings.lock().await = next;
    Ok(())
}

/// 隐藏主窗口至托盘：严格只执行 `window.hide()`，保留 WebView 与所有编辑草稿。
#[tauri::command]
#[specta::specta]
pub fn hide_to_tray(app: AppHandle) -> Result<(), ApiError> {
    if let Some(window) = app.get_webview_window("main") {
        window
            .hide()
            .map_err(|error| ApiError::internal(error.to_string()))?;
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn exit_all(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    force: Option<bool>,
) -> Result<(), ApiError> {
    // 幂等：普通退出仅允许首次调用负责排空并退出，避免重复点击跳过正在进行的排空清理。
    if state.exiting.swap(true, Ordering::AcqRel) && force != Some(true) {
        return Ok(());
    }
    if force != Some(true) {
        state.shutdown_async().await;
    } else {
        state.shutdown();
    }
    app.exit(0);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn check_data_root(app: AppHandle, path: String) -> DataRootCheck {
    let candidate = PathBuf::from(&path);
    let installation = app
        .path()
        .resource_dir()
        .unwrap_or_else(|_| PathBuf::from("."));

    match validate_data_root(&candidate) {
        Err(error) => DataRootCheck {
            ok: false,
            path,
            reason: Some(error.to_string()),
            initialized: false,
        },
        Ok(full) => {
            if let Err(error) = assert_not_inside_installation(&full, &installation) {
                return DataRootCheck {
                    ok: false,
                    path: full.to_string_lossy().to_string(),
                    reason: Some(error.to_string()),
                    initialized: false,
                };
            }
            let initialized = full.join("keeper.db").exists();
            DataRootCheck {
                ok: true,
                path: full.to_string_lossy().to_string(),
                reason: None,
                initialized,
            }
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn use_data_root(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    path: String,
) -> Result<(), ApiError> {
    let full = validate_data_root(&PathBuf::from(&path))
        .map_err(|error| ApiError::validation(error.to_string()))?;
    let installation = app
        .path()
        .resource_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    assert_not_inside_installation(&full, &installation)
        .map_err(|error| ApiError::validation(error.to_string()))?;
    write_bootstrap(&state.paths.bootstrap_file, &full).map_err(ApiError::from)?;
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn new_command_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[tauri::command]
#[specta::specta]
pub async fn check_update(app: AppHandle) -> Result<UpdateStatus, ApiError> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        #[cfg(target_os = "linux")]
        if std::env::var_os("APPIMAGE").is_none() {
            return Ok(UpdateStatus::simple(
                "unsupported",
                "该安装方式由系统包管理器升级（apt / dnf），应用内不检查更新",
            ));
        }

        use tauri_plugin_updater::UpdaterExt;
        let updater = app
            .updater()
            .map_err(|error| ApiError::internal(error.to_string()))?;
        match updater.check().await {
            Ok(Some(update)) => Ok(UpdateStatus {
                state: "available".into(),
                message: format!("发现新版本 {}", update.version),
                version: Some(update.version.clone()),
                notes: update.body.clone(),
                stage: None,
                percent: None,
                can_cancel: true,
            }),
            Ok(None) => Ok(UpdateStatus::simple("current", "当前已是最新版本")),
            Err(error) => Ok(UpdateStatus::simple(
                "error",
                format!("更新检查失败：{error}"),
            )),
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = &app;
        Ok(UpdateStatus::simple(
            "unsupported",
            "该平台不支持应用内更新",
        ))
    }
}

#[tauri::command]
#[specta::specta]
pub async fn install_update() -> Result<(), ApiError> {
    Err(ApiError::new(
        codes::NOT_IMPLEMENTED,
        "单进程自更新安装编排将在 P4 阶段接入",
        false,
    ))
}

#[tauri::command]
#[specta::specta]
pub fn set_scheduler_tray_state(
    app: AppHandle,
    handles: State<'_, Arc<TrayHandles>>,
    running: bool,
) -> Result<(), ApiError> {
    tray::apply_scheduler_state(&app, &handles, running)
        .map_err(|error| ApiError::internal(error.to_string()))
}

/// 兜底通道：P1 阶段尚未迁入 `keeper-core` 的其余方法显式报错，绝不偷起 Node Agent。
#[tauri::command]
#[specta::specta]
pub async fn agent_call(
    method: String,
    params: Option<JsonValue>,
    command_id: Option<String>,
) -> Result<JsonValue, ApiError> {
    let _ = (params, command_id);
    Err(ApiError::new(
        codes::NOT_IMPLEMENTED,
        format!("方法 {method} 将在后续单进程阶段（P3b~P4）迁移，当前阶段已启用账号、分组、设置、网络代理、接码邮箱、查套餐/优惠、打开网页、临时窗口、状态巡检与 BrowserRun 单进程链路"),
        false,
    ))
}

/// 构造 `tauri-specta` Builder，统一注册全部壳层与核心命令。
pub fn specta_builder() -> Builder<tauri::Wry> {
    Builder::<tauri::Wry>::new()
        .disable_serde_phases()
        .commands(collect_commands![
            core_bootstrap,
            core_list_accounts,
            core_create_account,
            core_update_account,
            core_remove_account,
            core_list_groups,
            core_create_group,
            core_update_group,
            core_remove_group,
            core_get_settings,
            core_update_settings,
            core_reset_key_and_secrets,
            core_network_get_capabilities,
            core_network_get_config,
            core_network_update_config,
            core_proxies_get_state,
            core_proxies_import_subscription,
            core_proxies_add_subscriptions,
            core_proxies_update_subscription,
            core_proxies_refresh_subscriptions,
            core_proxies_remove_subscription,
            core_proxies_refresh_subscription,
            core_proxies_import_custom,
            core_proxies_preview_custom_config,
            core_proxies_get_custom,
            core_proxies_get_custom_config,
            core_proxies_save_custom,
            core_proxies_save_custom_config,
            core_proxies_rename_custom,
            core_proxies_rename_node,
            core_proxies_remove_custom,
            core_proxies_set_runtime_directory,
            core_proxies_set_node_enabled,
            core_proxies_set_node_direct_outbound,
            core_proxies_test_node,
            core_proxies_test_all,
            core_mail_get_settings,
            core_mail_update_settings,
            core_mail_test_connection,
            core_accounts_set_credentials,
            core_accounts_read_access_tokens,
            core_accounts_check_plans,
            core_accounts_check_promos,
            core_browser_runs_list,
            core_browser_runs_close,
            core_browser_list_open_pages,
            core_browser_open_page,
            core_browser_close_page,
            core_accounts_get_status,
            core_accounts_refresh_status,
            core_accounts_inspect,
            core_environments_get,
            core_environments_update,
            core_environments_reset,
            core_temporary_windows_list,
            core_temporary_windows_save,
            core_temporary_windows_open,
            core_temporary_windows_close,
            core_temporary_windows_remove,
            core_temporary_windows_detect_region,
            core_temporary_windows_clear_data,
            core_temporary_windows_scan_chrome_profiles,
            core_temporary_windows_import_chrome_profiles,
            core_temporary_windows_list_trash,
            core_temporary_windows_restore,
            core_temporary_windows_purge_trash,
            core_temporary_windows_empty_trash,
            core_temporary_windows_list_homepage_presets,
            core_temporary_windows_add_homepage_preset,
            core_temporary_windows_remove_homepage_preset,
            core_browser_start_login,
            core_browser_get_task,
            core_accounts_run_now,
            core_accounts_check_selectors,
            core_accounts_relogin,
            core_conversations_list,
            core_conversations_upsert,
            core_conversations_remove,
            core_history_query,
            core_history_list_accounts,
            core_icloud_get_state,
            core_icloud_save_config,
            core_icloud_open,
            core_icloud_close,
            core_icloud_sync,
            core_icloud_create,
            core_icloud_run_now,
            core_icloud_delete,
            core_icloud_cancel_delete,
            core_icloud_stop,
            core_icloud_update_local,
            core_icloud_acknowledge,
            get_startup_info,
            connect_agent,
            refresh_bootstrap,
            save_settings,
            hide_to_tray,
            exit_all,
            check_data_root,
            use_data_root,
            new_command_id,
            check_update,
            install_update,
            set_scheduler_tray_state,
            agent_call,
        ])
}

/// 仅当生成的 TypeScript 内容发生变化时才落盘，避免开发期重复触发 Vite 重载。
pub fn export_bindings_if_changed(target: &Path) -> Result<(), String> {
    let temp = std::env::temp_dir().join(format!(
        "keeper-core-bindings-{}-{}.ts",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    specta_builder()
        .export(Typescript::default(), &temp)
        .map_err(|error| error.to_string())?;
    let generated = std::fs::read_to_string(&temp).map_err(|error| error.to_string())?;
    let _ = std::fs::remove_file(&temp);

    let existing = std::fs::read_to_string(target).ok();
    if existing.as_deref() != Some(generated.as_str()) {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(target, generated).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_typescript_bindings_are_up_to_date() {
        let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/ipc/coreBindings.ts");
        if std::env::var("UPDATE_SPECTA_BINDINGS").as_deref() == Ok("1") {
            export_bindings_if_changed(&target).expect("导出 tauri-specta TS 绑定失败");
            return;
        }
        let temp =
            std::env::temp_dir().join(format!("keeper-specta-check-{}.ts", uuid::Uuid::new_v4()));
        specta_builder()
            .export(Typescript::default(), &temp)
            .expect("导出 tauri-specta TS 绑定失败");
        let generated = std::fs::read_to_string(&temp).unwrap();
        let _ = std::fs::remove_file(&temp);

        let checked_in = std::fs::read_to_string(&target).unwrap_or_else(|_| {
            panic!(
                "缺少 {}，请运行 UPDATE_SPECTA_BINDINGS=1 cargo test -p keeper-app exported_typescript_bindings_are_up_to_date 生成",
                target.display()
            )
        });
        assert_eq!(
            checked_in, generated,
            "app/src/ipc/coreBindings.ts 与 Rust 命令定义漂移，请运行 UPDATE_SPECTA_BINDINGS=1 cargo test -p keeper-app exported_typescript_bindings_are_up_to_date 更新"
        );
    }

    #[test]
    fn core_state_vertical_slice_and_corrupted_key_recovery_on_isolated_roots() {
        let root = std::env::temp_dir().join(format!("keeper-bridge-p1-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("state"),
            true,
            None,
        );
        let state = CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());

        // 1. 首次打开、建组/建账号/改备注/改设置并优雅落盘关闭
        let core = state.try_open_core().unwrap();
        let group = core
            .create_group(&CreateGroupInput {
                name: "美区一组".into(),
                proxy_id: None,
                timezone: Some("America/New_York".into()),
                locale: Some("en-US".into()),
            })
            .unwrap();
        let acc = core
            .create_account(&CreateAccountInput {
                note: Some("初始备注".into()),
                group_id: Some(group.id.clone()),
                ..Default::default()
            })
            .unwrap();
        let updated = core
            .update_account(
                &acc.id,
                &AccountPatch {
                    note: Some("已编辑备注".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.note, "已编辑备注");
        let settings = core
            .update_settings(&AppSettingsPatch {
                interval_minutes: Some(95.5),
                jitter_minutes: Some(0.5),
                headless: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(settings.interval_minutes, 95.5);
        assert_eq!(settings.jitter_minutes, 0.5);
        assert!(!settings.headless);
        // R5: 核心正常运行时禁止调用重置。
        let Err(running_reset_err) = state.reset_key_and_open() else {
            panic!("核心正常运行时必须拒绝重置主密钥");
        };
        assert_eq!(running_reset_err.code, codes::VALIDATION_FAILED);
        drop(core);
        state.shutdown();
        assert!(state.current_core().is_none());

        // 2. 重启复读确认落库生效，并写入加密凭据供 R5 复核
        let original_key = std::fs::read_to_string(&paths.ipc_key_file).unwrap();
        let reopened = CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());
        let core2 = reopened.try_open_core().unwrap();
        let snap = core2.bootstrap().unwrap();
        assert_eq!(snap.accounts.len(), 1);
        assert_eq!(snap.accounts[0].note, "已编辑备注");
        assert_eq!(snap.groups.len(), 1);
        assert_eq!(snap.groups[0].name, "美区一组");
        assert_eq!(snap.settings.interval_minutes, 95.5);
        assert_eq!(snap.settings.jitter_minutes, 0.5);
        drop(core2);
        reopened.shutdown();

        {
            let key = keeper_core::storage::sealing::load_or_init_master_key(
                &paths.ipc_key_file,
                &paths.database_file,
            )
            .unwrap();
            let sealing = keeper_core::storage::sealing::SealingBox::from_master_key(&key);
            let repo = keeper_core::storage::repository::KeeperRepository::open(
                &keeper_core::storage::repository::OpenOptions::new(paths.database_file.clone()),
            )
            .unwrap();
            repo.save_imap_password(&sealing, Some("keep-imap-secret"))
                .unwrap();
            repo.checkpoint_truncate().unwrap();
        }

        // 3. R5: 缺钥阻断后若用户放回原合法 ipc.key，旧恢复页的重置确认不得换钥或清凭据，应直接正常打开。
        std::fs::remove_file(&paths.ipc_key_file).unwrap();
        let missing_state =
            CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());
        let Err(missing_err) = missing_state.try_open_core() else {
            panic!("缺钥时必须 fail-closed 阻断打开");
        };
        assert_eq!(missing_err.code, codes::KEY_MISSING);

        std::fs::write(&paths.ipc_key_file, &original_key).unwrap();
        let restored = missing_state.reset_key_and_open().unwrap();
        assert!(missing_state.startup_error().is_none());
        assert_eq!(
            std::fs::read_to_string(&paths.ipc_key_file).unwrap(),
            original_key,
            "放回合法密钥后绝不能覆盖原密钥"
        );
        drop(restored);
        missing_state.shutdown();

        {
            let key = keeper_core::storage::sealing::load_or_init_master_key(
                &paths.ipc_key_file,
                &paths.database_file,
            )
            .unwrap();
            let sealing = keeper_core::storage::sealing::SealingBox::from_master_key(&key);
            let repo = keeper_core::storage::repository::KeeperRepository::open(
                &keeper_core::storage::repository::OpenOptions::new(paths.database_file.clone()),
            )
            .unwrap();
            assert_eq!(
                repo.read_imap_password(&sealing).unwrap().as_deref(),
                Some("keep-imap-secret"),
                "放回合法密钥后绝不能清空已有加密凭据"
            );
        }

        // 4. 损坏 ipc.key 后 fail-closed 停写不覆盖；明确重置后恢复打开并保留账号/分组/设置
        std::fs::write(&paths.ipc_key_file, "broken-key!!").unwrap();
        let broken_state =
            CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());
        let Err(err) = broken_state.try_open_core() else {
            panic!("损坏主密钥时必须 fail-closed 阻断打开");
        };
        assert_eq!(err.code, codes::KEY_CORRUPTED);
        assert_eq!(
            broken_state.startup_error().map(|e| e.code),
            Some(codes::KEY_CORRUPTED.to_string())
        );
        assert_eq!(
            std::fs::read_to_string(&paths.ipc_key_file).unwrap(),
            "broken-key!!"
        );

        let recovered = broken_state.reset_key_and_open().unwrap();
        assert!(broken_state.startup_error().is_none());
        assert_eq!(recovered.list_accounts().unwrap()[0].note, "已编辑备注");
        drop(recovered);
        broken_state.shutdown();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn initialized_data_root_starts_background_services_on_tauri_async_runtime_from_sync_thread() {
        let root =
            std::env::temp_dir().join(format!("keeper-sync-setup-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("state"),
            true,
            None,
        );

        // 预先初始化数据目录
        let init_state = CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());
        let core = init_state.try_open_core().unwrap();
        drop(core);
        init_state.shutdown();

        // 在无 Tokio 上下文的普通同步线程中模拟 Tauri setup：打开已初始化目录并通过 tauri::async_runtime::spawn 启动后台服务
        let paths_sync = paths.clone();
        std::thread::spawn(move || {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "验证线程不应已有 Tokio 上下文"
            );
            let state = CoreState::new(paths_sync, DesktopSettings::default(), "0.2.21".into());
            let core = state.try_open_core().unwrap();
            let _rx = core.subscribe_events();
            let core_ref = Arc::clone(&core);
            let handle = tauri::async_runtime::spawn(async move {
                core_ref.start_background_services();
            });
            tauri::async_runtime::block_on(handle).unwrap();
            drop(core);
            state.shutdown();
        })
        .join()
        .expect("同步启动线程绝不能因缺少 Tokio reactor 而 panic");

        let _ = std::fs::remove_dir_all(&root);
    }
}
