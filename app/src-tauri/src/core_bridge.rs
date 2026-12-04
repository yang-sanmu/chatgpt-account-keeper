//! 单进程壳层桥接：托管 `Arc<KeeperCore>`、`tauri-specta` 类型安全命令与进程内事件分发。
//!
//! 严禁在单进程模式下启动或连接旧 Node Agent，防止双进程并发写同一 SQLite 库。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use keeper_core::dto::{
    AccountPatch, AccountView, AppSettingsDto, AppSettingsPatch, CoreBootstrapDto,
    CreateAccountInput, CreateGroupInput, GroupDto, GroupPatch, JsonValue, RemoveAccountResult,
    RemoveGroupResult,
};
use keeper_core::error::{codes, ApiError};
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
    pub settings: tokio::sync::Mutex<DesktopSettings>,
    pub app_version: String,
    core: RwLock<Option<Arc<KeeperCore>>>,
    startup_error: RwLock<Option<ApiError>>,
    event_seq: AtomicU64,
}

impl CoreState {
    pub fn new(paths: AppPaths, settings: DesktopSettings, app_version: String) -> Self {
        Self {
            paths,
            settings: tokio::sync::Mutex::new(settings),
            app_version,
            core: RwLock::new(None),
            startup_error: RwLock::new(None),
            event_seq: AtomicU64::new(0),
        }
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

        match KeeperCore::open(&self.paths, Some(self.app_version.clone())) {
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
                KeeperCore::open(&self.paths, Some(self.app_version.clone()))
                    .map_err(ApiError::from)?
            } else {
                KeeperCore::reset_key_and_open(&self.paths, Some(self.app_version.clone()))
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
    let conn = state.connected_snapshot(&core);
    state.emit_connection(&app, &conn);
    state.emit_bootstrap(&app)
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
    if force != Some(true) {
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
        format!("方法 {method} 将在后续单进程阶段（P2~P4）迁移，当前 P1 仅启用账号、分组与设置单进程链路"),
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
}
