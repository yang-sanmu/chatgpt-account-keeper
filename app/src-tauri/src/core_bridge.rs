//! 单进程壳层桥接：托管 `Arc<KeeperCore>`、`tauri-specta` 类型安全命令、直连托盘同步、更新安装与有序停机。
//!
//! 全量单进程架构：零 Node 子进程、零 Named Pipe/UDS IPC 桥接、零 `agent_call` 兜底通道。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use keeper_core::browser::icloud::validate_delete_emails;
use keeper_core::browser::{
    is_terminal_login_status, IcloudDeleteProgress, LoginOptions, ICLOUD_RESOURCE_ID,
    ICLOUD_RESOURCE_PREFIX,
};
use keeper_core::do_pool::{
    DoAccountBrowserOpenInput, DoAccountCatalog, DoAccountRemoveInput, DoAccountSave,
    DoPoolArtifacts, DoPoolAutoDownCountdownInput, DoPoolAutoDownScheduleInput,
    DoPoolAutoDownState, DoPoolBuildSnapshotsInput, DoPoolClashSyncInput, DoPoolClashSyncPreview,
    DoPoolDownInput, DoPoolExportBundleInput, DoPoolFetchCatalogInput, DoPoolImportJsonInput,
    DoPoolImportJsonResult, DoPoolImportProxiesInput, DoPoolJsonExportInput, DoPoolPreset,
    DoPoolPresetCloneVps, DoPoolPresetCreateLocal, DoPoolPresetImportManual,
    DoPoolRecreateDropletInput, DoPoolRenderInput, DoPoolSettings, DoPoolState, DoPoolSyncInput,
    DoPoolUpInput, DoSnapshotDeleteInput,
};
use keeper_core::dto::{
    AccountCredentialsInput, AccountInspectInput, AccountPatch, AccountPlanQueryInput,
    AccountPromoQueryInput, AccountRefreshStatusInput, AccountReloginInput, AccountStatusResultDto,
    AccountTokensResultDto, AccountView, ActivityBlockerDto, ActivityDto, AddSubscriptionsInput,
    AppSettingsDto, AppSettingsPatch, BrowserRunCloseResultDto, BrowserRunListResultDto,
    ChromeProfileImportParamsInput, ChromeProfileScanParamsInput, ConversationSetDto,
    ConversationUpsertInput, CoreBootstrapDto, CoreProxyStateDto, CoreSchedulerStateDto,
    CreateAccountInput, CreateGroupInput, EnvironmentResetInput, EnvironmentStateResultDto,
    EnvironmentUpdateInput, GroupDto, GroupPatch, HistoryAccountDto, HistoryEntryDto,
    HistoryQueryInput, IcloudAccountCreateInput, IcloudAccountRemoveInput,
    IcloudAccountRenameInput, IcloudAccountStateDto, IcloudAccountTargetInput, IcloudDeleteInput,
    IcloudLocalUpdateInput, IcloudOverviewDto, IcloudPlanDeleteInput, IcloudPlanDeletePreviewDto,
    IcloudSaveConfigInput, IcloudSaveGlobalConfigInput, ImportCustomProxyInput, JsonValue,
    LoginStartInput, LoginTaskDto,
    MailSettingsDto, MailSettingsPatch, MailTestInput, OpenPageEntryDto, OperationDto,
    OperationListInput, ProfileCleanInput, ProfileKindNameInput, QueueSnapshotDto,
    RefreshSubscriptionsInput, RemoveAccountInput, RemoveAccountResult, RemoveGroupResult,
    SchedulerActionResultDto, SelectorCheckInput, SetNodeDirectOutboundInput,
    TemporaryWindowClearDataInput, TemporaryWindowGroupCreateInput, TemporaryWindowGroupDto,
    TemporaryWindowGroupRenameInput, TemporaryWindowHomepagePresetAddInput,
    TemporaryWindowHomepagePresetDto, TemporaryWindowMoveGroupInput, TemporaryWindowRestoreInput,
    TemporaryWindowResultDto, TemporaryWindowSaveInput, TemporaryWindowTrashItemDto,
    UpdateSubscriptionInput,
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
use keeper_core::runtime::{OperationDeclareOptions, OperationUpdate, TrackedOutcome};
use keeper_core::storage::repository::now_iso;
use keeper_core::vps::{
    VpsArtifacts, VpsConfig, VpsImport, VpsList, VpsNode, VpsPoolPreview, VpsRender, VpsRun,
    VpsSave, VpsStart,
};
use keeper_core::KeeperCore;
use specta_typescript::Typescript;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_specta::{collect_commands, Builder};

use crate::settings::{self, DesktopSettings};
use crate::tray::{self, TrayHandles};
use crate::update::InstallStage;

/// 前端订阅的 Tauri 事件通道。
pub mod events {
    pub const AGENT_EVENT: &str = "keeper://agent-event";
    pub const CONNECTION: &str = "keeper://connection";
    pub const BOOTSTRAP: &str = "keeper://bootstrap";
    pub const UPDATE: &str = "keeper://update";
    pub const EXIT: &str = "keeper://exit";
}

/// 核心连接状态快照（单进程模式下表示 `KeeperCore` 就绪/受阻状态）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSnapshot {
    pub connected: bool,
    pub status: String,
    pub detail: String,
    pub agent_version: Option<String>,
    pub instance_id: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ExitProgressPayload {
    stage: &'static str,
    message: String,
    elapsed_seconds: u64,
    can_force: bool,
}

fn is_icloud_browser_run_id(account_id: Option<&str>) -> bool {
    account_id.is_some_and(|id| id == ICLOUD_RESOURCE_ID || id.starts_with(ICLOUD_RESOURCE_PREFIX))
}

const LIFECYCLE_IDLE: u8 = 0;
const LIFECYCLE_UPDATING_CANCELLABLE: u8 = 1;
const LIFECYCLE_UPDATING_COMMITTED: u8 = 2;
const LIFECYCLE_EXITING: u8 = 3;

/// 单进程桌面状态（托管 `Arc<KeeperCore>` 与托盘/更新/退出状态）。
pub struct CoreState {
    pub paths: AppPaths,
    pub resource_root: Option<PathBuf>,
    pub settings: tokio::sync::Mutex<DesktopSettings>,
    pub app_version: String,
    core: RwLock<Option<Arc<KeeperCore>>>,
    startup_error: RwLock<Option<ApiError>>,
    tray_handles: RwLock<Option<Arc<TrayHandles>>>,
    event_seq: AtomicU64,
    event_forwarder_instance: Mutex<Option<String>>,
    lifecycle: AtomicU8,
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
            tray_handles: RwLock::new(None),
            event_seq: AtomicU64::new(0),
            event_forwarder_instance: Mutex::new(None),
            lifecycle: AtomicU8::new(LIFECYCLE_IDLE),
        }
    }

    pub fn set_tray_handles(&self, handles: Arc<TrayHandles>) {
        if let Ok(mut guard) = self.tray_handles.write() {
            *guard = Some(handles);
        }
    }

    fn sync_tray_scheduler(&self, app: &AppHandle, running: bool) {
        if let Ok(guard) = self.tray_handles.read() {
            if let Some(ref handles) = *guard {
                let _ = tray::apply_scheduler_state(app, handles, running);
            }
        }
    }

    /// 为当前 `KeeperCore` 实例启动唯一的核内事件转发协程，同时由 Rust 直接同步托盘调度菜单状态。
    ///
    /// 注意：协程只持 `Weak<KeeperCore>`，绝不在 `rx.recv().await` 上持强引用，
    /// 确保停机与自更新释放 `self.core` 后立即 Drop `KeeperCore` 与 SQLite 文件句柄。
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
        let weak_core: Weak<KeeperCore> = Arc::downgrade(core);
        tauri::async_runtime::spawn(async move {
            if let Some(core_ref) = weak_core.upgrade() {
                core_ref.start_background_services();
                core_ref.start_do_pool_auto_down_scheduler();
                state.sync_tray_scheduler(&app, core_ref.scheduler_state().running);
            } else {
                return;
            }
            loop {
                match rx.recv().await {
                    Ok(evt) => {
                        let Some(core_ref) = weak_core.upgrade() else {
                            break;
                        };
                        if evt.name == "scheduler.changed" {
                            if let Some(running) =
                                evt.payload.get("running").and_then(|v| v.as_bool())
                            {
                                state.sync_tray_scheduler(&app, running);
                            }
                        }
                        let run_account_id = (evt.name == "browserRun.changed")
                            .then(|| evt.payload.get("accountId").and_then(|v| v.as_str()))
                            .flatten();
                        let is_tmp_run = run_account_id.is_some_and(|id| id.starts_with("tmp_"));
                        state.emit_event(&app, &core_ref, evt.name, &evt.payload);
                        if is_tmp_run {
                            core_ref.temporary_windows().emit_changed();
                        }
                        if let Some(id) =
                            run_account_id.filter(|id| is_icloud_browser_run_id(Some(id)))
                        {
                            state.emit_event(
                                &app,
                                &core_ref,
                                "icloud.accountChanged",
                                serde_json::json!({ "accountId": id }),
                            );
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
        self.sync_tray_scheduler(app, snapshot.scheduler.running);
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
        if let Some(core) = self.current_core() {
            let _ = core.drain_and_shutdown(false, "user-exit-all").await;
            if let Ok(mut guard) = self.core.write() {
                if guard
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &core))
                {
                    guard.take();
                }
            }
        }
    }

    pub async fn shutdown_for_update(&self) -> Result<(), ApiError> {
        if let Some(core) = self.current_core() {
            let drain_res = core
                .drain_and_shutdown(true, "desktop-update")
                .await
                .map_err(ApiError::from);
            if let Ok(mut guard) = self.core.write() {
                if guard
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &core))
                {
                    guard.take();
                }
            }
            drain_res?;
        }
        Ok(())
    }

    /// 更新排空或安装失败后重新打开单进程核心并恢复前台连接/快照，避免界面停留在无核心卡死态。
    pub fn reopen_core_after_failed_update(self: &Arc<Self>, app: &AppHandle) {
        match self.try_open_core() {
            Ok(core) => {
                self.ensure_event_forwarder(app, &core);
                let conn = self.connected_snapshot(&core);
                self.emit_connection(app, &conn);
                let _ = self.emit_bootstrap(app);
            }
            Err(error) => {
                let snapshot = ConnectionSnapshot {
                    connected: false,
                    status: "更新失败后核心恢复受阻".into(),
                    detail: error.message,
                    agent_version: None,
                    instance_id: None,
                };
                self.emit_connection(app, &snapshot);
            }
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
    pub data_directory_from_env: bool,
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
// 账号 / 分组 / 设置命令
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
pub async fn core_create_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: CreateAccountInput,
) -> Result<AccountView, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let created = core.create_account(&input).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "account.changed", &created);
    Ok(created)
}

#[tauri::command]
#[specta::specta]
pub async fn core_update_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
    patch: AccountPatch,
) -> Result<AccountView, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let updated = core.update_account(&id, &patch).map_err(ApiError::from)?;
    state.emit_event(&app, &core, "account.changed", &updated);
    Ok(updated)
}

#[tauri::command]
#[specta::specta]
pub async fn core_remove_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: RemoveAccountInput,
) -> Result<RemoveAccountResult, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let id = input.id.clone();
    let action = input.profile_action.unwrap_or_else(|| "detach".into());
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    let result =
        tokio::task::spawn_blocking(move || core_bg.remove_account_with_action(&id_bg, &action))
            .await
            .map_err(|e| ApiError::internal(format!("删除账号任务异常：{e}")))?
            .map_err(ApiError::from)?;
    state.emit_event(
        &app,
        &core,
        "account.removed",
        serde_json::json!({ "id": id, "profile": result.profile }),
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
    state.ensure_event_forwarder(&app, &core);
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
    state.ensure_event_forwarder(&app, &core);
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
    state.ensure_event_forwarder(&app, &core);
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
pub async fn core_update_settings(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    patch: AppSettingsPatch,
) -> Result<AppSettingsDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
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
// 网络 / 代理与订阅 / 接码邮箱 / 账号凭据与套餐查询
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

fn spawn_proxy_operation_inner<T, F, Fut, OnDone>(
    core: &Arc<KeeperCore>,
    kind: &str,
    resource_id: Option<String>,
    work: F,
    on_done: OnDone,
) -> Result<OperationDto, ApiError>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, keeper_core::error::CoreError>> + Send + 'static,
    OnDone: FnOnce(&Arc<KeeperCore>, bool, Option<&str>) + Send + 'static,
{
    let bg_core = Arc::clone(core);
    let res_id_bg = resource_id.clone();
    core.operations()
        .try_spawn_tracked(
            kind,
            OperationDeclareOptions {
                resource_id,
                stage: Some("running".into()),
                progress: Some(0.0),
                blocks_update: true,
                ..Default::default()
            },
            move |_handle| async move {
                // [F22] 已纳入 OperationRegistry 活跃任务与 blocks_update，
                // 启动前再复核一次 draining，杜绝更新提交后写库。
                bg_core.ensure_not_draining()?;
                let outcome = work().await;
                let succeeded = outcome.is_ok();
                if succeeded {
                    bg_core.queue().bump_config_epoch();
                }
                on_done(&bg_core, succeeded, res_id_bg.as_deref());
                match outcome {
                    Ok(value) => Ok(TrackedOutcome::succeeded(to_json_value(&value))),
                    Err(err) => Err(err),
                }
            },
        )
        .map_err(ApiError::from)
}

async fn run_proxy_operation<T, F, Fut>(
    app: &AppHandle,
    state: &Arc<CoreState>,
    core: &Arc<KeeperCore>,
    kind: &str,
    resource_id: Option<String>,
    work: F,
) -> Result<OperationDto, ApiError>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, keeper_core::error::CoreError>> + Send + 'static,
{
    state.ensure_event_forwarder(app, core);
    let bg_app = app.clone();
    let bg_state = Arc::clone(state);
    let kind_owned = kind.to_string();
    let op = spawn_proxy_operation_inner(
        core,
        kind,
        resource_id,
        work,
        move |bg_core, succeeded, res_id| {
            if let Ok(proxy_state) = bg_core.proxies().get_state() {
                bg_state.emit_event(&bg_app, bg_core, "proxyState.changed", &proxy_state);
            }
            if succeeded {
                match kind_owned.as_str() {
                    "proxy-import"
                    | "proxy-subscription-edit"
                    | "proxy-refresh"
                    | "proxy-subscription-remove" => {
                        emit_proxy_reference_accounts(&bg_app, &bg_state, bg_core, None);
                        bg_core.temporary_windows().emit_changed();
                        bg_core.temporary_windows().emit_trash_changed();
                    }
                    "proxy-custom-save"
                    | "proxy-custom-rename"
                    | "proxy-node-rename"
                    | "proxy-custom-remove"
                    | "proxy-node-toggle" => {
                        emit_proxy_reference_accounts(&bg_app, &bg_state, bg_core, res_id);
                        bg_core.temporary_windows().emit_changed();
                        bg_core.temporary_windows().emit_trash_changed();
                    }
                    _ => {}
                }
            }
        },
    )?;
    Ok(core
        .operations()
        .wait_for_terminal(&op.id)
        .await
        .unwrap_or(op))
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
pub async fn core_vps_list(state: State<'_, Arc<CoreState>>) -> Result<VpsList, ApiError> {
    let core = state.require_core()?;
    core.vps_list().await.map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_save(
    state: State<'_, Arc<CoreState>>,
    input: VpsSave,
) -> Result<VpsNode, ApiError> {
    let core = state.require_core()?;
    core.vps_save(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_remove(
    state: State<'_, Arc<CoreState>>,
    id: String,
    remove_proxies: bool,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.vps_remove(id, remove_proxies).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_trust_host_key(
    state: State<'_, Arc<CoreState>>,
    id: String,
    nonce: String,
    replace: bool,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.vps_trust(id, nonce, replace).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_probe(
    state: State<'_, Arc<CoreState>>,
    input: VpsStart,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.vps_start("probe", input, None).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_deploy(
    state: State<'_, Arc<CoreState>>,
    input: VpsStart,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.vps_start("deploy", input, None)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_verify(
    state: State<'_, Arc<CoreState>>,
    input: VpsStart,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.vps_start("verify", input, None)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_diagnose(
    state: State<'_, Arc<CoreState>>,
    input: VpsStart,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.vps_start("diagnose", input, None)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_cancel_run(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.vps_cancel(id);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_list_runs(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<Vec<VpsRun>, ApiError> {
    let core = state.require_core()?;
    core.vps_runs(id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_render_artifacts(
    state: State<'_, Arc<CoreState>>,
    input: VpsRender,
) -> Result<VpsArtifacts, ApiError> {
    let core = state.require_core()?;
    core.vps_render(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_read_clone_command(
    state: State<'_, Arc<CoreState>>,
    id: String,
    confirmed: bool,
) -> Result<String, ApiError> {
    let core = state.require_core()?;
    core.vps_clone_command(id, confirmed)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_export_artifacts(
    state: State<'_, Arc<CoreState>>,
    input: VpsRender,
    folder: String,
) -> Result<String, ApiError> {
    let core = state.require_core()?;
    core.vps_export(input, folder).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_import_to_proxies(
    state: State<'_, Arc<CoreState>>,
    input: VpsImport,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.vps_start(
        "import-proxy",
        VpsStart {
            id: input.id.clone(),
            ..Default::default()
        },
        Some(input),
    )
    .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_clash_pool_preview(
    state: State<'_, Arc<CoreState>>,
    input: VpsRender,
    folder: Option<String>,
) -> Result<VpsPoolPreview, ApiError> {
    let core = state.require_core()?;
    core.vps_pool(input, folder, None).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_clash_pool_apply(
    state: State<'_, Arc<CoreState>>,
    input: VpsRender,
    folder: Option<String>,
    preview: VpsPoolPreview,
) -> Result<VpsPoolPreview, ApiError> {
    let core = state.require_core()?;
    core.vps_pool(input, folder, Some(preview))
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_vps_manual(
    state: State<'_, Arc<CoreState>>,
    config: VpsConfig,
) -> Result<String, ApiError> {
    let core = state.require_core()?;
    core.vps_manual(config).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_state(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<DoPoolState, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_state().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_save_settings(
    state: State<'_, Arc<CoreState>>,
    settings: DoPoolSettings,
) -> Result<DoPoolSettings, ApiError> {
    let core = state.require_core()?;
    core.do_pool_save_settings(settings).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_save_auto_down_schedule(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolAutoDownScheduleInput,
) -> Result<DoPoolAutoDownState, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_save_auto_down_schedule(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_start_auto_down_countdown(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolAutoDownCountdownInput,
) -> Result<DoPoolAutoDownState, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_auto_down_countdown(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_cancel_auto_down_countdown(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<DoPoolAutoDownState, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_cancel_auto_down_countdown()
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_create_preset_local(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolPresetCreateLocal,
) -> Result<DoPoolPreset, ApiError> {
    let core = state.require_core()?;
    core.do_pool_create_preset_local(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_clone_preset_from_vps(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolPresetCloneVps,
) -> Result<DoPoolPreset, ApiError> {
    let core = state.require_core()?;
    core.do_pool_clone_preset_from_vps(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_import_preset_manual(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolPresetImportManual,
) -> Result<DoPoolPreset, ApiError> {
    let core = state.require_core()?;
    core.do_pool_import_preset_manual(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_activate_preset(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<DoPoolPreset, ApiError> {
    let core = state.require_core()?;
    core.do_pool_activate_preset(id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_remove_preset(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.do_pool_remove_preset(id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_account_save(
    state: State<'_, Arc<CoreState>>,
    input: DoAccountSave,
) -> Result<DoPoolState, ApiError> {
    let core = state.require_core()?;
    core.do_account_save(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_account_remove(
    state: State<'_, Arc<CoreState>>,
    input: DoAccountRemoveInput,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.do_account_remove(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_account_purge_profile(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.do_account_purge_profile(id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_account_open_browser(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoAccountBrowserOpenInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let aid = input.account_id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "do-account-open-browser",
        Some(aid),
        false,
        Some("正在启动 DO 控制台浏览器".into()),
        move |op_id| async move {
            let ok = core_bg.do_account_open_browser(input, Some(op_id)).await?;
            Ok(RemoveAccountResult { ok, profile: None })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_account_close_browser(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    account_id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let core_bg = Arc::clone(&core);
    let aid = account_id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "do-account-close-browser",
        Some(aid),
        false,
        Some("正在关闭 DO 控制台浏览器".into()),
        move |_| async move {
            let ok = core_bg.do_account_close_browser(account_id).await?;
            Ok(RemoveAccountResult { ok, profile: None })
        },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_snapshot_delete(
    state: State<'_, Arc<CoreState>>,
    input: DoSnapshotDeleteInput,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.do_snapshot_delete(input).await.map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_import_json(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolImportJsonInput,
) -> Result<DoPoolImportJsonResult, ApiError> {
    let core = state.require_core()?;
    core.do_pool_import_json(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_fetch_catalog(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolFetchCatalogInput,
) -> Result<DoAccountCatalog, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_fetch_catalog(input)
        .await
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_sync(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolSyncInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_sync(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_build_snapshots(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolBuildSnapshotsInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_build_snapshots(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_up(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolUpInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_up(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_down(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolDownInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_down(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_recreate_droplet(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolRecreateDropletInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_recreate_droplet(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_import_proxies(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: DoPoolImportProxiesInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.do_pool_start_import_proxies(input)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_cancel_run(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<(), ApiError> {
    let core = state.require_core()?;
    core.do_pool_cancel_run(id);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_render_artifacts(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolRenderInput,
) -> Result<DoPoolArtifacts, ApiError> {
    let core = state.require_core()?;
    core.do_pool_render_artifacts(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_export_json(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolJsonExportInput,
) -> Result<String, ApiError> {
    let core = state.require_core()?;
    core.do_pool_export_json(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_export_bundle(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolExportBundleInput,
) -> Result<String, ApiError> {
    let core = state.require_core()?;
    core.do_pool_export_bundle(input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_clash_sync_preview(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolClashSyncInput,
) -> Result<DoPoolClashSyncPreview, ApiError> {
    let core = state.require_core()?;
    core.do_pool_clash_sync(input, None).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_do_pool_clash_sync_apply(
    state: State<'_, Arc<CoreState>>,
    input: DoPoolClashSyncInput,
    preview: DoPoolClashSyncPreview,
) -> Result<DoPoolClashSyncPreview, ApiError> {
    let core = state.require_core()?;
    core.do_pool_clash_sync(input, Some(preview))
        .map_err(ApiError::from)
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let updated = core
        .proxies()
        .set_network_config(config)
        .await
        .map_err(ApiError::from)?;
    core.queue().bump_config_epoch();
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
    let core_bg = Arc::clone(&core);
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-import",
        None,
        move || async move { core_bg.proxies().import_subscription(&url).await },
    )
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
    let core_bg = Arc::clone(&core);
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-import",
        None,
        move || async move {
            core_bg
                .proxies()
                .add_subscriptions(input.urls, input.names)
                .await
        },
    )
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
    let core_bg = Arc::clone(&core);
    let id = input.id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-subscription-edit",
        Some(id.clone()),
        move || async move {
            core_bg
                .proxies()
                .update_subscription(&id, input.name, input.url)
                .await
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
    let core_bg = Arc::clone(&core);
    let res_id = input.ids.as_ref().and_then(|v| v.first().cloned());
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-refresh",
        res_id,
        move || async move { core_bg.proxies().refresh_subscriptions(input.ids).await },
    )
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
    let core_bg = Arc::clone(&core);
    let id_res = id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-subscription-remove",
        Some(id_res),
        move || async move { core_bg.proxies().remove_subscription(&id).await },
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
    let core_bg = Arc::clone(&core);
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-refresh",
        None,
        move || async move { core_bg.proxies().refresh_subscription().await },
    )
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
    let core_bg = Arc::clone(&core);
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-import",
        None,
        move || async move {
            core_bg
                .proxies()
                .import_custom(&input.input, input.protocol.as_deref())
                .await
        },
    )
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
    let core_bg = Arc::clone(&core);
    let res_id = params.id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-save",
        res_id,
        move || async move {
            let ok = core_bg.proxies().save_custom(params).await?;
            Ok(serde_json::json!({ "ok": ok }))
        },
    )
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
    let core_bg = Arc::clone(&core);
    let res_id = input.id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-save",
        res_id,
        move || async move { core_bg.proxies().save_custom_config(input).await },
    )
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
    let core_bg = Arc::clone(&core);
    let id_res = id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-rename",
        Some(id_res),
        move || async move {
            let ok = core_bg.proxies().rename_custom(&id, &name)?;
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
    let core_bg = Arc::clone(&core);
    let id_res = id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-node-rename",
        Some(id_res),
        move || async move { core_bg.proxies().rename_node(&id, name.as_deref()) },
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
    let core_bg = Arc::clone(&core);
    let id_res = id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-custom-remove",
        Some(id_res),
        move || async move {
            let ok = core_bg.proxies().remove_custom(&id)?;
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
    let core_bg = Arc::clone(&core);
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-runtime-dir",
        None,
        move || async move {
            core_bg
                .proxies()
                .set_clash_verge_directory(directory.as_deref())
                .await
        },
    )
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
    let core_bg = Arc::clone(&core);
    let id_res = id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-node-toggle",
        Some(id_res),
        move || async move { core_bg.proxies().set_node_enabled(&id, enabled).await },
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
    let core_bg = Arc::clone(&core);
    let mut ids = input.ids.unwrap_or_default();
    if let Some(single) = input.id {
        ids.push(single);
    }
    let res_id = (ids.len() == 1).then(|| ids[0].clone());
    let direct_outbound = input.direct_outbound;
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-node-direct-outbound",
        res_id,
        move || async move {
            core_bg
                .proxies()
                .set_node_direct_outbound(ids, direct_outbound)
                .await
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
    let core_bg = Arc::clone(&core);
    let state_bg = Arc::clone(&state);
    let app_bg = app.clone();
    let id_res = id.clone();
    run_proxy_operation(
        &app,
        &state,
        &core,
        "proxy-test",
        Some(id_res),
        move || async move {
            let measured = core_bg.proxies().test_node(&id).await?;
            state_bg.emit_event(&app_bg, &core_bg, "proxyNode.tested", &measured);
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
    state.ensure_event_forwarder(&app, &core);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let op = core
        .operations()
        .try_spawn_tracked(
            "proxy-test-all",
            OperationDeclareOptions {
                stage: Some("testing".into()),
                message: Some("正在测速".into()),
                progress: Some(0.0),
                blocks_update: false,
                ..Default::default()
            },
            move |handle| async move {
                bg_core.ensure_not_draining()?;
                let app_for_progress = app.clone();
                let state_for_progress = Arc::clone(&bg_state);
                let core_for_progress = Arc::clone(&bg_core);
                let h_prog = handle.clone();
                let summary = bg_core
                    .proxies()
                    .test_all_nodes(input, move |progress| {
                        state_for_progress.emit_event(
                            &app_for_progress,
                            &core_for_progress,
                            "proxyNode.tested",
                            &progress.result,
                        );
                        h_prog.set_progress(
                            Some("testing".into()),
                            Some(format!(
                                "已测试 {}/{}：{}",
                                progress.done, progress.total, progress.node_name
                            )),
                            Some(f64::from(progress.done) / f64::from(progress.total.max(1))),
                        );
                    })
                    .await?;
                if let Ok(proxy_state) = bg_core.proxies().get_state() {
                    bg_state.emit_event(&app, &bg_core, "proxyState.changed", &proxy_state);
                }
                Ok(TrackedOutcome::succeeded_with_message(
                    to_json_value(&summary),
                    format!("已完成 {} 个节点测速", summary.total),
                ))
            },
        )
        .map_err(ApiError::from)?;
    Ok(op)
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
    state.ensure_event_forwarder(&app, &core);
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

    struct QuerySlotGuard(Arc<KeeperCore>);
    impl Drop for QuerySlotGuard {
        fn drop(&mut self) {
            self.0.finish_account_query();
        }
    }

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let op = core.operations().spawn_tracked(
        kind,
        OperationDeclareOptions {
            resource_id,
            stage: Some("queued".into()),
            message: Some(format!("等待查询 {} 个账号的{subject}", unique_ids.len())),
            progress: Some(0.0),
            blocks_update: true,
            ..Default::default()
        },
        move |handle| async move {
            let _query_slot = QuerySlotGuard(Arc::clone(&bg_core));
            let app_status = app.clone();
            let state_status = Arc::clone(&bg_state);
            let core_status = Arc::clone(&bg_core);
            let h_prog = handle.clone();

            let res = bg_core
                .execute_account_query(
                    &unique_ids,
                    &proxy_id,
                    promo_only,
                    cancel.clone(),
                    move |done, total, succeeded, failed| {
                        h_prog.set_progress(
                            Some("checking".into()),
                            Some(format!(
                                "已查询 {done}/{total} 个账号，成功 {succeeded} 个，失败 {failed} 个"
                            )),
                            Some(f64::from(done) / f64::from(total.max(1))),
                        );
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

            match res {
                Ok(summary) => Ok(TrackedOutcome::succeeded_with_message(
                    to_json_value(&summary),
                    format!(
                        "已查询 {}/{} 个账号，成功 {} 个，失败 {} 个",
                        summary.total,
                        summary.total,
                        summary.succeeded,
                        summary.failures.len()
                    ),
                )),
                Err(err) if cancel.is_cancelled() => Err(keeper_core::error::CoreError::new(
                    codes::CANCELLED,
                    err.message,
                    false,
                )),
                Err(err) => Err(err),
            }
        },
    );

    Ok(op)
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
// BrowserRun / 打开网页 / 状态与优惠巡检 / 浏览器环境 / 临时窗口与 Profile 导入
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn spawn_tracked_json<T, F, Fut>(
    app: &AppHandle,
    state: &Arc<CoreState>,
    core: &Arc<KeeperCore>,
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
    state.ensure_event_forwarder(app, core);
    core.operations().spawn_tracked(
        kind,
        OperationDeclareOptions {
            resource_id,
            stage: Some("running".into()),
            message: initial_message,
            progress: Some(0.0),
            blocks_update,
            ..Default::default()
        },
        move |handle| async move {
            let value = work(handle.id().to_string()).await?;
            Ok(TrackedOutcome::succeeded(to_json_value(&value)))
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn try_spawn_tracked_json<T, F, Fut>(
    app: &AppHandle,
    state: &Arc<CoreState>,
    core: &Arc<KeeperCore>,
    kind: &str,
    resource_id: Option<String>,
    blocks_update: bool,
    initial_message: Option<String>,
    work: F,
) -> Result<OperationDto, ApiError>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, keeper_core::error::CoreError>> + Send + 'static,
{
    state.ensure_event_forwarder(app, core);
    core.operations()
        .try_spawn_tracked(
            kind,
            OperationDeclareOptions {
                resource_id,
                stage: Some("running".into()),
                message: initial_message,
                progress: Some(0.0),
                blocks_update,
                ..Default::default()
            },
            move |handle| async move {
                let value = work(handle.id().to_string()).await?;
                Ok(TrackedOutcome::succeeded(to_json_value(&value)))
            },
        )
        .map_err(ApiError::from)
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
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
    Ok(RemoveAccountResult {
        ok: closed,
        profile: None,
    })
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
    core.enqueue_refresh_status(&input.id, input.proxy_id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_inspect(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountInspectInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    let total_count = input.ids.len();
    let resource_id = (total_count == 1).then(|| input.ids[0].clone());
    let bg_core = Arc::clone(&core);

    let op = core.operations().spawn_tracked(
        "account-inspection",
        OperationDeclareOptions {
            resource_id,
            stage: Some("checking".into()),
            message: Some(format!("准备巡检 {total_count} 个账号")),
            progress: Some(0.0),
            blocks_update: true,
            ..Default::default()
        },
        move |handle| async move {
            let h_prog = handle.clone();
            let summary = bg_core
                .inspect_accounts(
                    &input.ids,
                    input.proxy_id.as_deref(),
                    input.auto_relogin == Some(true),
                    Some(handle.id().to_string()),
                    None,
                    move |done, total, succeeded, failed| {
                        h_prog.set_progress(
                            Some("checking".into()),
                            Some(format!(
                                "已巡检 {done}/{total} 个账号，在线 {succeeded} 个，异常 {failed} 个"
                            )),
                            Some(f64::from(done) / f64::from(total.max(1))),
                        );
                    },
                )
                .await?;
            Ok(TrackedOutcome::succeeded_with_message(
                to_json_value(&summary),
                format!(
                    "已巡检 {}/{} 个账号，在线 {} 个，异常 {} 个",
                    summary.total,
                    summary.total,
                    summary.succeeded,
                    summary.failures.len()
                ),
            ))
        },
    );

    Ok(op)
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
    core.ensure_not_draining().map_err(ApiError::from)?;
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "temporary-window-open",
        Some(id),
        false,
        Some("正在启动临时窗口".into()),
        move |op_id| async move {
            let ok = core_bg
                .temporary_windows()
                .open(&id_bg, Some(op_id))
                .await?;
            Ok(RemoveAccountResult { ok, profile: None })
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
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "temporary-window-close",
        Some(id),
        false,
        Some("正在关闭临时窗口".into()),
        move |_| async move {
            let ok = core_bg.temporary_windows().close(&id_bg).await?;
            Ok(RemoveAccountResult { ok, profile: None })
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    let app_reconcile = app.clone();
    let state_reconcile = Arc::clone(&state);
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "temporary-window-remove",
        Some(id),
        true,
        Some("正在移入回收站".into()),
        move |_| async move {
            let ok = core_bg.temporary_windows().remove(&id_bg).await?;
            spawn_proxy_reconcile(app_reconcile, state_reconcile, Arc::clone(&core_bg), None);
            Ok(RemoveAccountResult { ok, profile: None })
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let id_bg = input.id.clone();
    let clear_linked = input.clear_linked_accounts == Some(true);
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "temporary-window-clearData",
        Some(input.id),
        true,
        Some("正在清空临时窗口数据".into()),
        move |_| async move {
            let ok = core_bg
                .temporary_windows()
                .clear_data(&id_bg, clear_linked)
                .await?;
            Ok(RemoveAccountResult { ok, profile: None })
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
    let core_bg = Arc::clone(&core);
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);

    let bg_state = Arc::clone(&state);
    let bg_core = Arc::clone(&core);
    let op = core.operations().spawn_tracked(
        "temporary-window-importChromeProfiles",
        OperationDeclareOptions {
            stage: Some("importing".into()),
            message: Some("正在准备导入 Chrome Profile".into()),
            progress: Some(0.0),
            blocks_update: true,
            ..Default::default()
        },
        move |handle| async move {
            let h_prog = handle.clone();
            let summary = bg_core
                .temporary_windows()
                .import_chrome_profiles(
                    input,
                    handle.id().to_string(),
                    move |stage, msg, progress| {
                        h_prog.set_progress(Some(stage.to_string()), Some(msg), Some(progress));
                    },
                )
                .await?;
            spawn_proxy_reconcile(
                app.clone(),
                Arc::clone(&bg_state),
                Arc::clone(&bg_core),
                None,
            );
            let msg = if summary.failed_count > 0 {
                format!(
                    "已完成导入：成功 {} 个，失败 {} 个",
                    summary.succeeded_count, summary.failed_count
                )
            } else {
                format!("成功导入 {} 个 Chrome Profile", summary.succeeded_count)
            };
            Ok(TrackedOutcome::succeeded_with_message(
                to_json_value(&summary),
                msg,
            ))
        },
    );

    Ok(op)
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let id_bg = input.id.clone();
    let app_reconcile = app.clone();
    let state_reconcile = Arc::clone(&state);
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    let id_bg = id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "temporary-window-purgeTrash",
        Some(id),
        true,
        Some("正在彻底删除临时窗口".into()),
        move |_| async move {
            let ok = core_bg.temporary_windows().purge_trash(&id_bg).await?;
            Ok(RemoveAccountResult { ok, profile: None })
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    let core_bg = Arc::clone(&core);
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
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
    core.ensure_not_draining().map_err(ApiError::from)?;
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
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .remove_homepage_preset(&id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_list_groups(
    state: State<'_, Arc<CoreState>>,
) -> Result<Vec<TemporaryWindowGroupDto>, ApiError> {
    let core = state.require_core()?;
    core.temporary_windows()
        .list_groups()
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_create_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowGroupCreateInput,
) -> Result<TemporaryWindowGroupDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .create_group(&input.name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_rename_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowGroupRenameInput,
) -> Result<TemporaryWindowGroupDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .rename_group(&input.id, &input.name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_remove_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<Vec<TemporaryWindowGroupDto>, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .remove_group(&id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_temporary_windows_move_to_group(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: TemporaryWindowMoveGroupInput,
) -> Result<Vec<TemporaryWindowResultDto>, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.temporary_windows()
        .move_to_group(&input.ids, input.group_id.as_deref())
        .map_err(ApiError::from)
}

// -----------------------------------------------------------------------------
// 交互式登录 / 自动对话 / 选择器自检 / 自动重登 / 会话集 / 历史 / iCloud 隐私邮箱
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

    let initial_state = if started.task.status == "waiting" {
        "waiting_user"
    } else {
        "running"
    };
    let mut updates = started.updates;
    let task_id = started.task_id.clone();
    let initial_res = to_json_value(&serde_json::json!({
        "taskId": started.task_id,
        "reused": started.reused,
    }));

    let op = core.operations().spawn_tracked(
        "account-login",
        OperationDeclareOptions {
            id: Some(op_id),
            resource_id: Some(input.account_id.clone()),
            stage: Some(started.task.status.clone()),
            message: Some(started.task.message.clone()),
            blocks_update: true,
            ..Default::default()
        },
        move |handle| async move {
            handle.update(OperationUpdate {
                state: Some(initial_state.into()),
                result: Some(initial_res),
                ..Default::default()
            });
            loop {
                let current = updates.borrow().clone();
                if is_terminal_login_status(&current.status) {
                    let result_val = to_json_value(&current);
                    return match current.status.as_str() {
                        "success" => Ok(TrackedOutcome {
                            state: Some("succeeded".into()),
                            stage: Some(Some("complete".into())),
                            message: Some(current.message),
                            progress: Some(1.0),
                            result: result_val,
                        }),
                        "timeout" => {
                            handle.update(OperationUpdate {
                                result: Some(result_val),
                                ..Default::default()
                            });
                            Err(keeper_core::error::CoreError::new(
                                codes::TIMEOUT,
                                current.message,
                                true,
                            ))
                        }
                        _ => {
                            handle.update(OperationUpdate {
                                result: Some(result_val),
                                ..Default::default()
                            });
                            Err(keeper_core::error::CoreError::internal(current.message))
                        }
                    };
                }

                let next_state = if current.status == "waiting" {
                    "waiting_user"
                } else {
                    "running"
                };
                handle.update(OperationUpdate {
                    state: Some(next_state.into()),
                    stage: Some(Some(current.status.clone())),
                    message: Some(Some(current.message.clone())),
                    result: Some(to_json_value(&serde_json::json!({ "taskId": task_id }))),
                    ..Default::default()
                });

                if updates.changed().await.is_err() {
                    return Err(keeper_core::error::CoreError::internal("登录任务意外中断"));
                }
            }
        },
    );

    Ok(op)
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
    core.enqueue_account_run(&id).map_err(ApiError::from)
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
    core.enqueue_selector_check(&input.id, input.deep == Some(true))
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_accounts_relogin(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: AccountReloginInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);

    if input.ids.is_empty() {
        return Err(ApiError::validation("请至少选择一个账号"));
    }
    let total_count = input.ids.len();
    let resource_id = (total_count == 1).then(|| input.ids[0].clone());
    let bg_core = Arc::clone(&core);

    let op = core.operations().spawn_tracked(
        "account-relogin",
        OperationDeclareOptions {
            resource_id,
            stage: Some("relogin".into()),
            message: Some(format!("正在自动重登 {total_count} 个账号")),
            progress: Some(0.0),
            blocks_update: true,
            ..Default::default()
        },
        move |handle| async move {
            let h_prog = handle.clone();
            let summary = bg_core
                .relogin_accounts(
                    &input.ids,
                    input.proxy_id.as_deref(),
                    input.force == Some(true),
                    input.headless,
                    Some(handle.id().to_string()),
                    None,
                    move |done, total, succeeded, failed| {
                        h_prog.set_progress(
                            Some("relogin".into()),
                            Some(format!(
                                "已重登 {done}/{total} 个账号，成功 {succeeded} 个，失败 {failed} 个"
                            )),
                            Some(f64::from(done) / f64::from(total.max(1))),
                        );
                    },
                )
                .await?;
            Ok(TrackedOutcome::succeeded_with_message(
                to_json_value(&summary),
                format!(
                    "已重登 {}/{} 个账号，成功 {} 个，失败 {} 个",
                    summary.total,
                    summary.total,
                    summary.succeeded,
                    summary.failures.len()
                ),
            ))
        },
    );

    Ok(op)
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
    Ok(RemoveAccountResult { ok, profile: None })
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
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    Ok(core.icloud().overview())
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_get_account_state(
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<IcloudAccountStateDto, ApiError> {
    state
        .require_core()?
        .icloud()
        .account_state(&input.account_id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_add_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountCreateInput,
) -> Result<IcloudAccountStateDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    let created = core
        .icloud()
        .add_account_with_options(
            &input.display_name,
            input.site.as_deref(),
            input.proxy_id.as_deref(),
        )
        .map_err(ApiError::from)?;
    if created.config.proxy_id.is_some() {
        spawn_proxy_reconcile(app, Arc::clone(&state), core, None);
    }
    Ok(created)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_rename_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountRenameInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud()
        .rename_account(&input.account_id, &input.display_name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_remove_account(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountRemoveInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    let core_bg = Arc::clone(&core);
    let account_id = input.account_id;
    let purge_profile = input.purge_profile == Some(true);
    let overview = tokio::task::spawn_blocking(move || {
        core_bg.icloud().remove_account(&account_id, purge_profile)
    })
    .await
    .map_err(|e| ApiError::internal(format!("移除 iCloud 账号任务异常：{e}")))?
    .map_err(ApiError::from)?;
    spawn_proxy_reconcile(app, Arc::clone(&state), core, None);
    Ok(overview)
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_save_config(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudSaveConfigInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    let val = serde_json::to_value(&input.config)
        .map_err(|e| ApiError::validation(format!("iCloud 配置格式无效：{e}")))?;
    let overview = core
        .icloud()
        .save_config(&input.account_id, &val)
        .map_err(ApiError::from)?;
    if val.get("proxyId").is_some() {
        spawn_proxy_reconcile(app, Arc::clone(&state), core, None);
    }
    Ok(overview)
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_save_global_config(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudSaveGlobalConfigInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    let val = serde_json::to_value(&input.config)
        .map_err(|e| ApiError::validation(format!("iCloud 全局配置格式无效：{e}")))?;
    core.icloud()
        .save_global_config(&val, input.apply_to_all_accounts == Some(true))
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_open(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    let worker = core
        .icloud()
        .get_worker(&input.account_id)
        .map_err(ApiError::from)?;
    let account_id = worker.account_id().to_string();
    let display_name = worker.display_name();
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    try_spawn_tracked_json(
        &app,
        &state,
        &core,
        "icloud-open",
        Some(account_id),
        true,
        Some(format!("正在打开 iCloud 登录浏览器（{display_name}）")),
        move |op_id| async move { core_bg.icloud().open(&aid_bg, Some(op_id)).await },
    )
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_close(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    let worker = core
        .icloud()
        .get_worker(&input.account_id)
        .map_err(ApiError::from)?;
    let account_id = worker.account_id().to_string();
    let display_name = worker.display_name();
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    Ok(spawn_tracked_json(
        &app,
        &state,
        &core,
        "icloud-close",
        Some(account_id),
        true,
        Some(format!("正在关闭 iCloud 浏览器（{display_name}）")),
        move |_| async move { core_bg.icloud().close(&aid_bg).await },
    ))
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_sync(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    let worker = core
        .icloud()
        .get_worker(&input.account_id)
        .map_err(ApiError::from)?;
    let account_id = worker.account_id().to_string();
    let display_name = worker.display_name();
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    try_spawn_tracked_json(
        &app,
        &state,
        &core,
        "icloud-sync",
        Some(account_id),
        true,
        Some(format!("正在同步 iCloud 隐藏邮件列表（{display_name}）")),
        move |op_id| async move { core_bg.icloud().sync(&aid_bg, Some(op_id)).await },
    )
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_create(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    let worker = core
        .icloud()
        .get_worker(&input.account_id)
        .map_err(ApiError::from)?;
    let account_id = worker.account_id().to_string();
    let display_name = worker.display_name();
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    try_spawn_tracked_json(
        &app,
        &state,
        &core,
        "icloud-create",
        Some(account_id),
        true,
        Some(format!(
            "正在申请 1 个 iCloud 隐藏邮件地址（{display_name}）"
        )),
        move |op_id| async move { core_bg.icloud().create(&aid_bg, Some(op_id)).await },
    )
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_run_now(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    let worker = core
        .icloud()
        .get_worker(&input.account_id)
        .map_err(ApiError::from)?;
    let account_id = worker.account_id().to_string();
    let display_name = worker.display_name();
    let core_bg = Arc::clone(&core);
    let aid_bg = account_id.clone();
    try_spawn_tracked_json(
        &app,
        &state,
        &core,
        "icloud-runNow",
        Some(account_id),
        true,
        Some(format!(
            "正在立即执行一轮 iCloud 自动申请（{display_name}）"
        )),
        move |op_id| async move { core_bg.icloud().run_now(&aid_bg, Some(op_id)).await },
    )
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_plan_delete(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudPlanDeleteInput,
) -> Result<IcloudPlanDeletePreviewDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud()
        .plan_delete(&input.emails)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_icloud_delete(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudDeleteInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);

    let addresses = validate_delete_emails(&input.emails)
        .map_err(|e| ApiError::from(keeper_core::error::CoreError::from(e)))?;
    let total = addresses.len();
    let bg_core = Arc::clone(&core);
    let op = core
        .operations()
        .try_spawn_tracked(
            "icloud-delete",
            OperationDeclareOptions {
                resource_id: Some("icloud_batch_delete".into()),
                stage: Some("queued".into()),
                message: Some(format!("等待删除 {total} 个邮箱")),
                progress: Some(0.0),
                blocks_update: true,
                ..Default::default()
            },
            move |handle| async move {
                let h_prog = handle.clone();
                let on_progress = Arc::new(move |patch: IcloudDeleteProgress| {
                    h_prog.update(OperationUpdate {
                        state: patch.state,
                        stage: Some(Some(patch.stage)),
                        progress: Some(Some(patch.progress)),
                        message: Some(Some(patch.message)),
                        result: Some(to_json_value(&patch.result)),
                        blocks_update: patch.blocks_update,
                        ..Default::default()
                    });
                });

                let val = bg_core
                    .icloud()
                    .delete(
                        &addresses,
                        input.sync_unmatched,
                        Some(handle.id().to_string()),
                        Some(on_progress),
                    )
                    .await?;
                let cancelled = val.get("cancelled").and_then(|v| v.as_bool()) == Some(true);
                let result_val = to_json_value(&val);
                if cancelled {
                    Ok(TrackedOutcome {
                        state: Some("cancelled".into()),
                        stage: Some(Some("cancelled".into())),
                        message: None,
                        progress: None,
                        result: result_val,
                    })
                } else {
                    let count = val.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                    let skipped = val.get("skipped").and_then(|v| v.as_u64()).unwrap_or(0);
                    Ok(TrackedOutcome {
                        state: Some("succeeded".into()),
                        stage: Some(Some("complete".into())),
                        message: Some(format!("删除完成：已删除 {count} 个，跳过 {skipped} 个")),
                        progress: Some(1.0),
                        result: result_val,
                    })
                }
            },
        )
        .map_err(ApiError::from)?;

    Ok(op)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_cancel_delete(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud().cancel_delete().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_stop(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud()
        .stop(&input.account_id)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_update_local(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudLocalUpdateInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud().update_local(&input).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_icloud_acknowledge(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: IcloudAccountTargetInput,
) -> Result<IcloudOverviewDto, ApiError> {
    let core = state.require_core()?;
    core.ensure_not_draining().map_err(ApiError::from)?;
    state.ensure_event_forwarder(&app, &core);
    core.icloud()
        .acknowledge(&input.account_id)
        .map_err(ApiError::from)
}

// -----------------------------------------------------------------------------
// P4 编排闭环命令（Profiles / Scheduler / Operations / Queue / Activity）
// -----------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_scan(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_scan_start().map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_clean_cache(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: ProfileCleanInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_clean_cache_start(input.kind, input.scope, input.name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_purge_owned_orphan(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    input: ProfileKindNameInput,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_purge_owned_orphan_start(&input.kind, &input.name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_archive_orphan(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    name: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_archive_orphan_start(&name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_purge_orphan(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    name: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_purge_orphan_start(&name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_restore_archive(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    name: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_restore_archive_start(&name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub async fn core_profiles_purge_archive(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    name: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.profiles_purge_archive_start(&name)
        .map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_scheduler_get_state(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<CoreSchedulerStateDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    Ok(core.scheduler_state())
}

#[tauri::command]
#[specta::specta]
pub async fn core_scheduler_start(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<SchedulerActionResultDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    core.ensure_not_draining().map_err(ApiError::from)?;
    let res = core.scheduler_start();
    state.sync_tray_scheduler(&app, res.running);
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub async fn core_scheduler_stop(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<SchedulerActionResultDto, ApiError> {
    let core = state.require_core()?;
    state.ensure_event_forwarder(&app, &core);
    let res = core.scheduler_stop();
    state.sync_tray_scheduler(&app, res.running);
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub fn core_operations_get(
    state: State<'_, Arc<CoreState>>,
    id: String,
) -> Result<OperationDto, ApiError> {
    let core = state.require_core()?;
    core.get_operation(&id).map_err(ApiError::from)
}

#[tauri::command]
#[specta::specta]
pub fn core_operations_list_active(
    state: State<'_, Arc<CoreState>>,
) -> Result<Vec<OperationDto>, ApiError> {
    let core = state.require_core()?;
    Ok(core.list_active_operations())
}

#[tauri::command]
#[specta::specta]
pub fn core_operations_list(
    state: State<'_, Arc<CoreState>>,
    input: OperationListInput,
) -> Result<Vec<OperationDto>, ApiError> {
    let core = state.require_core()?;
    Ok(core.list_operations(input.limit, input.include_terminal))
}

#[tauri::command]
#[specta::specta]
pub fn core_queue_get_snapshot(
    state: State<'_, Arc<CoreState>>,
) -> Result<QueueSnapshotDto, ApiError> {
    let core = state.require_core()?;
    Ok(core.queue_snapshot())
}

#[tauri::command]
#[specta::specta]
pub fn core_system_get_activity(state: State<'_, Arc<CoreState>>) -> Result<ActivityDto, ApiError> {
    let core = state.require_core()?;
    core.get_activity().map_err(ApiError::from)
}

// -----------------------------------------------------------------------------
// 壳层命令（启动信息 / 窗口 / 设置 / 退出 / 数据目录 / 进程内自更新）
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
        data_directory_from_env: state.paths.data_directory_from_env,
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

fn emit_exit_progress(
    app: &AppHandle,
    stage: &'static str,
    message: &str,
    started: Instant,
    can_force: bool,
) {
    let _ = app.emit(
        events::EXIT,
        ExitProgressPayload {
            stage,
            message: message.to_string(),
            elapsed_seconds: started.elapsed().as_secs(),
            can_force,
        },
    );
}

fn try_begin_normal_exit(lifecycle: &AtomicU8) -> Result<bool, ApiError> {
    loop {
        match lifecycle.load(Ordering::Acquire) {
            LIFECYCLE_IDLE | LIFECYCLE_UPDATING_CANCELLABLE => {
                let current = lifecycle.load(Ordering::Acquire);
                if matches!(current, LIFECYCLE_IDLE | LIFECYCLE_UPDATING_CANCELLABLE)
                    && lifecycle
                        .compare_exchange(
                            current,
                            LIFECYCLE_EXITING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                {
                    return Ok(true);
                }
            }
            LIFECYCLE_UPDATING_COMMITTED => {
                return Err(ApiError::new(
                    codes::RESOURCE_BUSY,
                    "正在提交并安装更新，无法中止，请等待安装完成",
                    true,
                ));
            }
            LIFECYCLE_EXITING => return Ok(false),
            _ => return Ok(false),
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn exit_all(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
    force: Option<bool>,
) -> Result<(), ApiError> {
    let started = Instant::now();
    if force == Some(true) {
        state.lifecycle.store(LIFECYCLE_EXITING, Ordering::Release);
        emit_exit_progress(
            &app,
            "forcing",
            "正在强制结束受管浏览器与代理并退出",
            started,
            false,
        );
        state.shutdown();
        app.exit(0);
        return Ok(());
    }

    // 互斥保护：更新已提交排空/安装后禁止普通退出抢跑破坏 scheduler.enabled；下载期允许取消退出；重复点击幂等。
    if !try_begin_normal_exit(&state.lifecycle)? {
        return Ok(());
    }

    emit_exit_progress(
        &app,
        "draining",
        "正在排空后台任务：取消排队项、关闭受管 Chrome 窗口",
        started,
        false,
    );

    let ticker_stop = Arc::new(AtomicBool::new(false));
    let ticker_flag = Arc::clone(&ticker_stop);
    let ticker_app = app.clone();
    let ticker = tokio::spawn(async move {
        while !ticker_flag.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if ticker_flag.load(Ordering::Relaxed) {
                break;
            }
            emit_exit_progress(
                &ticker_app,
                "waiting",
                "正在等待核心释放数据库与 Profile 句柄",
                started,
                started.elapsed() >= Duration::from_secs(3),
            );
        }
    });

    state.shutdown_async().await;
    ticker_stop.store(true, Ordering::Relaxed);
    ticker.abort();

    emit_exit_progress(&app, "done", "资源已释放，正在退出", started, false);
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

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn self_update_supported() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("APPIMAGE").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn describe_activity_blockers(blockers: &[ActivityBlockerDto]) -> String {
    if blockers.is_empty() {
        return "未报告具体原因".into();
    }
    blockers
        .iter()
        .map(|b| {
            let id = b.resource_id.trim();
            if id.is_empty() {
                b.kind.clone()
            } else {
                id.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

#[tauri::command]
#[specta::specta]
pub async fn check_update(app: AppHandle) -> Result<UpdateStatus, ApiError> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if !self_update_supported() {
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

struct UpdateFlowGuard<'a> {
    lifecycle: &'a AtomicU8,
}

impl<'a> UpdateFlowGuard<'a> {
    fn acquire(lifecycle: &'a AtomicU8) -> Option<Self> {
        lifecycle
            .compare_exchange(
                LIFECYCLE_IDLE,
                LIFECYCLE_UPDATING_CANCELLABLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()?;
        Some(Self { lifecycle })
    }

    fn commit(&self) -> Result<(), ApiError> {
        self.lifecycle
            .compare_exchange(
                LIFECYCLE_UPDATING_CANCELLABLE,
                LIFECYCLE_UPDATING_COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| ApiError::new(codes::CANCELLED, "应用正在退出，已中止本次更新安装", false))
    }
}

impl Drop for UpdateFlowGuard<'_> {
    fn drop(&mut self) {
        let _ = self.lifecycle.compare_exchange(
            LIFECYCLE_UPDATING_CANCELLABLE,
            LIFECYCLE_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = self.lifecycle.compare_exchange(
            LIFECYCLE_UPDATING_COMMITTED,
            LIFECYCLE_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// 进程内自更新安装编排：预检 → 下载 → 提交排空与检查点 → 释放核心句柄 → 安装并重启。
#[tauri::command]
#[specta::specta]
pub async fn install_update(
    app: AppHandle,
    state: State<'_, Arc<CoreState>>,
) -> Result<(), ApiError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (&app, &state);
        return Err(ApiError::internal("该平台不支持应用内更新"));
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        use tauri_plugin_updater::UpdaterExt;

        if !self_update_supported() {
            return Err(ApiError::new(
                "UPDATE_UNSUPPORTED",
                "该安装方式由系统包管理器升级（apt / dnf），不能在应用内安装更新",
                false,
            ));
        }

        let guard = UpdateFlowGuard::acquire(&state.lifecycle).ok_or_else(|| {
            ApiError::new(
                codes::RESOURCE_BUSY,
                "更新或退出流程正在进行，请稍后重试",
                true,
            )
        })?;

        let report = |stage: InstallStage, percent: Option<u8>| {
            let _ = app.emit(
                events::UPDATE,
                UpdateStatus {
                    state: "installing".into(),
                    message: stage.message().to_string(),
                    version: None,
                    notes: None,
                    stage: Some(stage),
                    percent,
                    can_cancel: stage.can_cancel(),
                },
            );
        };

        // 1) 预检：有阻塞项时直接停止，不浪费一次完整下载。
        report(InstallStage::Preflight, None);
        if let Some(core) = state.current_core() {
            let preflight = core
                .prepare_update(false, Some("desktop-update"))
                .await
                .map_err(ApiError::from)?;
            if !preflight.ready {
                return Err(ApiError::new(
                    codes::RESOURCE_BUSY,
                    format!(
                        "仍有阻塞项：{}",
                        describe_activity_blockers(&preflight.blockers)
                    ),
                    true,
                ));
            }
        }

        // 2) 下载更新包。
        report(InstallStage::Downloading, Some(0));
        let updater = app
            .updater()
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let update = updater
            .check()
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .ok_or_else(|| ApiError::internal("当前没有可安装的更新"))?;

        let total = Arc::new(AtomicU64::new(0));
        let downloaded = Arc::new(AtomicU64::new(0));
        let bytes = {
            let app = app.clone();
            let total = Arc::clone(&total);
            let downloaded = Arc::clone(&downloaded);
            update
                .download(
                    move |chunk, length| {
                        if let Some(length) = length {
                            total.store(length, Ordering::Relaxed);
                        }
                        let done =
                            downloaded.fetch_add(chunk as u64, Ordering::Relaxed) + chunk as u64;
                        let length = total.load(Ordering::Relaxed);
                        let percent = (done * 100)
                            .checked_div(length)
                            .map(|value| value.min(100) as u8);
                        let _ = app.emit(
                            events::UPDATE,
                            UpdateStatus {
                                state: "installing".into(),
                                message: InstallStage::Downloading.message().to_string(),
                                version: None,
                                notes: None,
                                stage: Some(InstallStage::Downloading),
                                percent,
                                can_cancel: true,
                            },
                        );
                    },
                    || {},
                )
                .await
                .map_err(|error| ApiError::internal(format!("下载更新失败：{error}")))?
        };

        // 3) 锁定不可取消提交态，并排空核心：保留 scheduler.enabled、完成数据库备份与 WAL checkpoint。
        guard.commit()?;
        if let Some(core) = state.current_core() {
            report(InstallStage::Draining, None);
            let drained = core
                .prepare_update(true, Some("desktop-update"))
                .await
                .map_err(ApiError::from)?;
            if !drained.ready || !drained.committed {
                return Err(ApiError::new(
                    codes::RESOURCE_BUSY,
                    format!(
                        "核心未能进入更新排空状态：{}",
                        describe_activity_blockers(&drained.blockers)
                    ),
                    true,
                ));
            }

            // 4) 释放核心：优雅收口受管进程与边车，并 Drop `Arc<KeeperCore>` 彻底释放 SQLite 文件句柄。
            report(InstallStage::StoppingAgent, None);
            drop(core);
            if let Err(err) = state.shutdown_for_update().await {
                state.reopen_core_after_failed_update(&app);
                return Err(err);
            }
        }

        // 5) 安装并按平台决定是否显式重启；若安装失败必须重新拉起核心避免界面停留在无核心死锁态。
        report(InstallStage::Installing, None);
        if let Err(error) = update.install(bytes) {
            state.reopen_core_after_failed_update(&app);
            return Err(ApiError::internal(format!("安装更新失败：{error}")));
        }
        if crate::update::needs_explicit_relaunch() {
            app.restart();
        }
        Ok(())
    }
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
            core_vps_list,
            core_vps_save,
            core_vps_remove,
            core_vps_trust_host_key,
            core_vps_probe,
            core_vps_deploy,
            core_vps_verify,
            core_vps_diagnose,
            core_vps_cancel_run,
            core_vps_list_runs,
            core_vps_render_artifacts,
            core_vps_read_clone_command,
            core_vps_export_artifacts,
            core_vps_import_to_proxies,
            core_vps_clash_pool_preview,
            core_vps_clash_pool_apply,
            core_vps_manual,
            core_do_pool_state,
            core_do_pool_save_settings,
            core_do_pool_save_auto_down_schedule,
            core_do_pool_start_auto_down_countdown,
            core_do_pool_cancel_auto_down_countdown,
            core_do_pool_create_preset_local,
            core_do_pool_clone_preset_from_vps,
            core_do_pool_import_preset_manual,
            core_do_pool_activate_preset,
            core_do_pool_remove_preset,
            core_do_account_save,
            core_do_account_remove,
            core_do_account_purge_profile,
            core_do_account_open_browser,
            core_do_account_close_browser,
            core_do_snapshot_delete,
            core_do_pool_import_json,
            core_do_pool_fetch_catalog,
            core_do_pool_sync,
            core_do_pool_build_snapshots,
            core_do_pool_up,
            core_do_pool_down,
            core_do_pool_recreate_droplet,
            core_do_pool_import_proxies,
            core_do_pool_cancel_run,
            core_do_pool_render_artifacts,
            core_do_pool_export_json,
            core_do_pool_export_bundle,
            core_do_pool_clash_sync_preview,
            core_do_pool_clash_sync_apply,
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
            core_temporary_windows_list_groups,
            core_temporary_windows_create_group,
            core_temporary_windows_rename_group,
            core_temporary_windows_remove_group,
            core_temporary_windows_move_to_group,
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
            core_icloud_get_account_state,
            core_icloud_add_account,
            core_icloud_rename_account,
            core_icloud_remove_account,
            core_icloud_save_config,
            core_icloud_save_global_config,
            core_icloud_open,
            core_icloud_close,
            core_icloud_sync,
            core_icloud_create,
            core_icloud_run_now,
            core_icloud_plan_delete,
            core_icloud_delete,
            core_icloud_cancel_delete,
            core_icloud_stop,
            core_icloud_update_local,
            core_icloud_acknowledge,
            core_profiles_scan,
            core_profiles_clean_cache,
            core_profiles_archive_orphan,
            core_profiles_purge_orphan,
            core_profiles_purge_owned_orphan,
            core_profiles_restore_archive,
            core_profiles_purge_archive,
            core_scheduler_get_state,
            core_scheduler_start,
            core_scheduler_stop,
            core_operations_get,
            core_operations_list_active,
            core_operations_list,
            core_queue_get_snapshot,
            core_system_get_activity,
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
    fn activity_blockers_summary_formats_resource_then_kind() {
        let blockers = vec![
            ActivityBlockerDto {
                kind: "open-page".into(),
                resource_id: "account-7".into(),
                detail: JsonValue::Null,
            },
            ActivityBlockerDto {
                kind: "operation".into(),
                resource_id: "".into(),
                detail: JsonValue::Null,
            },
        ];
        assert_eq!(
            describe_activity_blockers(&blockers),
            "account-7、operation"
        );
        assert_eq!(describe_activity_blockers(&[]), "未报告具体原因");
    }

    #[test]
    fn update_flow_guard_prevents_overlapping_update_and_exit() {
        let lifecycle = AtomicU8::new(LIFECYCLE_IDLE);
        {
            let g1 = UpdateFlowGuard::acquire(&lifecycle).unwrap();
            assert!(UpdateFlowGuard::acquire(&lifecycle).is_none());
            // 已提交更新后必须拒绝普通退出，避免抢跑清掉 scheduler_enabled
            g1.commit().unwrap();
            let err = try_begin_normal_exit(&lifecycle).unwrap_err();
            assert_eq!(err.code, codes::RESOURCE_BUSY);
        }
        assert_eq!(lifecycle.load(Ordering::Acquire), LIFECYCLE_IDLE);

        // 下载期（尚未 commit）允许普通退出介入，且更新随后的 commit 必须感知取消
        {
            let g2 = UpdateFlowGuard::acquire(&lifecycle).unwrap();
            assert!(try_begin_normal_exit(&lifecycle).unwrap());
            // 重复退出调用幂等返回 false
            assert!(!try_begin_normal_exit(&lifecycle).unwrap());
            let commit_err = g2.commit().unwrap_err();
            assert_eq!(commit_err.code, codes::CANCELLED);
        }
        // Drop 不得覆盖 EXITING 状态
        assert_eq!(lifecycle.load(Ordering::Acquire), LIFECYCLE_EXITING);
        assert!(UpdateFlowGuard::acquire(&lifecycle).is_none());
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

    #[tokio::test]
    async fn shutdown_for_update_propagates_non_convergence_and_core_can_reopen() {
        let root = std::env::temp_dir().join(format!(
            "keeper-bridge-update-fail-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("state"),
            true,
            None,
        );
        let state = CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());
        let core = state.try_open_core().unwrap();

        let _stuck = core.operations().spawn_tracked(
            "stuck-update-op",
            OperationDeclareOptions::default(),
            |_h| async move {
                tokio::time::sleep(Duration::from_secs(12)).await;
                Ok(TrackedOutcome::succeeded(None))
            },
        );
        drop(core);

        let err = state.shutdown_for_update().await.unwrap_err();
        assert_eq!(err.code, codes::RESOURCE_BUSY);
        assert!(state.current_core().is_none());

        // 失败后必须能够重新打开核心并继续正常服务，而非卡死在 None 状态
        let reopened = state.try_open_core().unwrap();
        assert!(reopened.bootstrap().is_ok());
        drop(reopened);
        state.shutdown();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn f22_proxy_operation_blocks_update_and_rejects_after_commit() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = std::env::temp_dir().join(format!(
            "keeper-bridge-f22-proxy-op-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("state"),
            true,
            None,
        );
        let state = CoreState::new(paths.clone(), DesktopSettings::default(), "0.2.21".into());
        let core = state.try_open_core().unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_bg = Arc::clone(&gate);
        let on_done_called = Arc::new(AtomicBool::new(false));
        let on_done_flag = Arc::clone(&on_done_called);

        let op = spawn_proxy_operation_inner(
            &core,
            "proxy-import",
            None,
            move || async move {
                gate_bg.notified().await;
                Ok(serde_json::json!({ "added": 1 }))
            },
            move |_, succeeded, _| {
                if succeeded {
                    on_done_flag.store(true, Ordering::SeqCst);
                }
            },
        )
        .unwrap();

        assert_eq!(core.operations().active_task_count(), 1);
        let preflight = core.prepare_update(false, Some("test")).await.unwrap();
        assert!(!preflight.ready, "在途代理写操作必须阻断更新预检");
        assert!(preflight
            .blockers
            .iter()
            .any(|b| b.kind == "operation" && b.resource_id == op.id));

        gate.notify_one();
        let terminal = core.operations().wait_for_terminal(&op.id).await.unwrap();
        assert_eq!(terminal.state, "succeeded");
        assert!(!terminal.blocks_update);
        assert!(on_done_called.load(Ordering::SeqCst));
        assert!(
            core.operations()
                .wait_active_tasks(Duration::from_secs(2))
                .await
        );

        let committed = core.prepare_update(true, Some("update")).await.unwrap();
        assert!(committed.committed);

        // 更新提交后新的代理写操作必须立即被拒且绝不执行写逻辑
        let work_ran = Arc::new(AtomicBool::new(false));
        let work_ran_bg = Arc::clone(&work_ran);
        let rejected = spawn_proxy_operation_inner(
            &core,
            "proxy-import",
            None,
            move || async move {
                work_ran_bg.store(true, Ordering::SeqCst);
                Ok(serde_json::json!({ "added": 1 }))
            },
            |_, _, _| {},
        )
        .unwrap_err();
        assert_eq!(rejected.code, codes::AGENT_DRAINING);
        assert!(!work_ran.load(Ordering::SeqCst));

        core.drain_and_shutdown(true, "update").await.unwrap();
        drop(core);
        state.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn icloud_browser_run_id_matches_primary_and_prefixed_accounts() {
        assert!(is_icloud_browser_run_id(Some("icloud_primary")));
        assert!(is_icloud_browser_run_id(Some("icloud_a1b2c3d4e5f6")));
        assert!(!is_icloud_browser_run_id(Some("tmp_123456")));
        assert!(!is_icloud_browser_run_id(Some("acc-1")));
        assert!(!is_icloud_browser_run_id(None));
    }

    #[test]
    fn core_state_icloud_multi_account_bridge_lifecycle() {
        let root = std::env::temp_dir().join(format!(
            "keeper-bridge-icloud-multi-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("state"),
            true,
            None,
        );
        let state = CoreState::new(paths, DesktopSettings::default(), "0.3.0".into());
        let core = state.try_open_core().unwrap();

        let boot = core.bootstrap().unwrap();
        assert_eq!(boot.icloud.as_ref().map(|o| o.accounts.len()), Some(0));

        let acc1 = core.icloud().add_account("主力 iCloud").unwrap();
        let acc2 = core.icloud().add_account("美区小号").unwrap();
        assert!(is_icloud_browser_run_id(Some(&acc1.account_id)));
        assert!(is_icloud_browser_run_id(Some(&acc2.account_id)));

        let renamed = core
            .icloud()
            .rename_account(&acc2.account_id, "日区备用")
            .unwrap();
        assert_eq!(renamed.accounts.len(), 2);
        assert_eq!(renamed.accounts[1].display_name, "日区备用");

        let saved = core
            .icloud()
            .save_config(
                &acc1.account_id,
                &serde_json::json!({
                    "enabled": true,
                    "mode": "batch",
                    "batchSize": 5,
                    "intervalMinutes": 60,
                    "label": "Work",
                    "note": "",
                    "networkMode": "direct"
                }),
            )
            .unwrap();
        assert!(saved.accounts[0].config.enabled);
        assert_eq!(saved.accounts[0].config.interval_minutes, 60);

        let plan = core
            .icloud()
            .plan_delete(&["missing@icloud.com".into()])
            .unwrap();
        assert_eq!(plan.total, 1);
        assert!(plan.groups.is_empty());
        assert_eq!(plan.unmatched, vec!["missing@icloud.com"]);

        let after_remove = core
            .icloud()
            .remove_account(&acc2.account_id, true)
            .unwrap();
        assert_eq!(after_remove.accounts.len(), 1);
        assert_eq!(after_remove.accounts[0].account_id, acc1.account_id);

        drop(core);
        state.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
