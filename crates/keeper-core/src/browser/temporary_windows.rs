//! 临时窗口管理器（对齐 `src/temporaryWindows.js`）：
//! - CRUD + 运行中仅允许修改名称/备注/关联账号；
//! - 支持 Chrome / Edge 内核选择（创建后不可变更内核）；
//! - 经所选节点探测出口 IP / 时区 / 语言；
//! - 回收站软删 / 恢复 / 彻底删除 / 清空回收站（含目录移动回滚与 `purging` 标志）；
//! - 自定义主页预设增删查；
//! - 本机 Chrome Profile 扫描与导入。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::browser::chrome_profile_import::{
    has_enabled_proxy_extensions_in_profile, import_chrome_profiles_sync,
    scan_chrome_user_data_sync, CommittedImportInput, ImportedChromeSourceRef,
};
use crate::browser::environment::{normalize_locale, normalize_timezone, DEFAULT_BROWSER_LOCALE};
use crate::browser::executable::BrowserEngine;
use crate::browser::launcher::{
    BrowserLauncher, LaunchProxyOptions, LaunchSpec, ManualBrowserHandle,
};
use crate::browser::runs::BrowserRunRegistry;
use crate::cdp::WaitUntil;
use crate::dto::{
    ChromeProfileImportParamsInput, ChromeProfileImportResultDto, ChromeProfileScanResultDto,
    TemporaryWindowEmptyTrashResultDto, TemporaryWindowGroupDto, TemporaryWindowHomepagePresetDto,
    TemporaryWindowResultDto, TemporaryWindowSaveInput, TemporaryWindowSiteAccountsDto,
    TemporaryWindowTrashItemDto,
};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::network::geo::lookup_through_proxy;
use crate::network::{ProxyManager, StoredProxyNode};
use crate::storage::repository::{now_iso, KeeperRepository};

const INITIAL_PAGE_NAV_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CUSTOM_HOMEPAGE_PRESETS: usize = 50;
const MAX_TEMP_WINDOW_GROUPS: usize = 50;

const BUILTIN_HOMEPAGE_URLS: &[&str] = &[
    "https://chatgpt.com/",
    "https://www.google.com/",
    "https://claude.ai/",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredImportedChromeSource {
    pub user_data_dir: String,
    pub directory: String,
    pub imported_at: String,
}

/// 持久化在 `temporary_windows.config_json` 与 `temporary_windows_trash.config_json` 中的完整配置记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredTemporaryWindow {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default = "default_engine_str")]
    pub browser_engine: String,
    pub proxy_id: String,
    #[serde(default = "default_mode_auto")]
    pub timezone_mode: String,
    #[serde(default = "default_mode_auto")]
    pub locale_mode: String,
    #[serde(default)]
    pub linked_accounts: Vec<TemporaryWindowSiteAccountsDto>,
    #[serde(default)]
    pub pending_proxy_extension_check: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub exit_ip: Option<String>,
    #[serde(default)]
    pub detected_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_chrome_source: Option<StoredImportedChromeSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purging: Option<bool>,
}

fn default_engine_str() -> String {
    "chrome".into()
}

fn default_mode_auto() -> String {
    "auto".into()
}

#[derive(Debug, Clone)]
pub struct StoredTemporaryWindowTrash {
    pub id: String,
    pub deleted_at: String,
    pub proxy_name_snapshot: Option<String>,
    pub config: StoredTemporaryWindow,
}

#[derive(Debug, Clone)]
struct NormalizedTempWindow {
    name: String,
    group_id: Option<String>,
    note: String,
    homepage: String,
    browser_engine: String,
    proxy_id: String,
    timezone_mode: String,
    locale_mode: String,
    timezone: Option<String>,
    locale: Option<String>,
    linked_accounts: Vec<TemporaryWindowSiteAccountsDto>,
}

struct ActiveTempSession {
    opened_at: String,
    run_id: String,
    cancel: CancellationToken,
}

pub struct TemporaryWindowManager {
    repo: Arc<Mutex<KeeperRepository>>,
    proxies: Arc<ProxyManager>,
    runs: Arc<BrowserRunRegistry>,
    launcher: Arc<BrowserLauncher>,
    events_tx: broadcast::Sender<CoreEvent>,
    data_root: PathBuf,
    profile_root: PathBuf,
    trash_root: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Arc<ActiveTempSession>>>>,
    pending: Arc<Mutex<HashSet<String>>>,
    import_active: Arc<AtomicBool>,
    emptying_trash: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    shutdown_cancel: CancellationToken,
    active_ops_tx: watch::Sender<usize>,
}

impl TemporaryWindowManager {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        proxies: Arc<ProxyManager>,
        runs: Arc<BrowserRunRegistry>,
        launcher: Arc<BrowserLauncher>,
        events_tx: broadcast::Sender<CoreEvent>,
        data_root: PathBuf,
    ) -> Self {
        let profile_root = data_root.join("temporary-windows");
        let trash_root = data_root.join("temporary-windows-trash");
        Self {
            repo,
            proxies,
            runs,
            launcher,
            events_tx,
            data_root,
            profile_root,
            trash_root,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashSet::new())),
            import_active: Arc::new(AtomicBool::new(false)),
            emptying_trash: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            shutdown_cancel: CancellationToken::new(),
            active_ops_tx: watch::channel(0).0,
        }
    }

    fn begin_active_op(&self) -> ActiveOpGuard {
        self.active_ops_tx.send_modify(|n| *n += 1);
        ActiveOpGuard {
            tx: self.active_ops_tx.clone(),
        }
    }

    fn check_not_stopping(&self) -> Result<(), CoreError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(codes::AGENT_DRAINING, "应用正在退出", false));
        }
        Ok(())
    }

    pub fn set_draining(&self, draining: bool) {
        self.stopping.store(draining, Ordering::SeqCst);
    }

    fn read_proxy_nodes(&self) -> Result<Vec<StoredProxyNode>, CoreError> {
        let repo = self
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        Ok(repo.read_proxy_store()?.nodes)
    }

    fn require_usable_node(&self, proxy_id: &str) -> Result<StoredProxyNode, CoreError> {
        let nodes = self.read_proxy_nodes()?;
        nodes
            .into_iter()
            .find(|n| n.id == proxy_id && n.enabled && !n.missing)
            .ok_or_else(|| CoreError::proxy_unavailable("所选出口节点不可用，请启用节点或重新选择"))
    }

    fn build_view_with_snapshot(
        stored: &StoredTemporaryWindow,
        node_map: &HashMap<&str, &StoredProxyNode>,
        sessions: &HashMap<String, String>,
        active_runs: &HashMap<String, String>,
        pending: &HashSet<String>,
    ) -> TemporaryWindowResultDto {
        let node = node_map.get(stored.proxy_id.as_str()).copied();
        let opened_at = sessions.get(&stored.id).cloned();
        let active_run_state = active_runs.get(&stored.id).map(String::as_str);
        let is_pending = pending.contains(&stored.id);

        let state = if is_pending {
            "busy"
        } else if active_run_state == Some("close_failed") {
            "close_failed"
        } else if opened_at.is_some() || active_run_state.is_some() {
            "open"
        } else {
            "closed"
        };

        TemporaryWindowResultDto {
            id: stored.id.clone(),
            name: stored.name.clone(),
            group_id: stored.group_id.clone(),
            note: stored.note.clone(),
            homepage: stored.homepage.clone(),
            browser_engine: Some(if stored.browser_engine == "edge" {
                "edge".into()
            } else {
                "chrome".into()
            }),
            proxy_id: stored.proxy_id.clone(),
            timezone_mode: Some(if stored.timezone_mode == "fixed" {
                "fixed".into()
            } else {
                "auto".into()
            }),
            locale_mode: Some(if stored.locale_mode == "fixed" {
                "fixed".into()
            } else {
                "auto".into()
            }),
            linked_accounts: Some(stored.linked_accounts.clone()),
            pending_proxy_extension_check: Some(stored.pending_proxy_extension_check),
            created_at: stored.created_at.clone(),
            updated_at: stored.updated_at.clone(),
            timezone: stored.timezone.clone(),
            locale: stored.locale.clone(),
            exit_ip: stored.exit_ip.clone(),
            detected_at: stored.detected_at.clone(),
            proxy_name: node.map(|n| n.name.clone()),
            proxy_unavailable: node.is_none_or(|n| !n.enabled || n.missing),
            state: state.into(),
            opened_at,
        }
    }

    fn build_view(
        &self,
        stored: &StoredTemporaryWindow,
        nodes: &[StoredProxyNode],
    ) -> TemporaryWindowResultDto {
        let node_map: HashMap<&str, &StoredProxyNode> =
            nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let sessions: HashMap<String, String> = self
            .sessions
            .lock()
            .ok()
            .and_then(|m| {
                m.get(&stored.id).map(|s| {
                    [(stored.id.clone(), s.opened_at.clone())]
                        .into_iter()
                        .collect()
                })
            })
            .unwrap_or_default();
        let active_runs: HashMap<String, String> = self
            .runs
            .list()
            .active
            .into_iter()
            .filter(|r| r.account_id == stored.id)
            .map(|r| (r.account_id, r.state))
            .collect();
        let pending: HashSet<String> = self
            .pending
            .lock()
            .ok()
            .filter(|p| p.contains(&stored.id))
            .map(|_| [stored.id.clone()].into_iter().collect())
            .unwrap_or_default();
        Self::build_view_with_snapshot(stored, &node_map, &sessions, &active_runs, &pending)
    }

    fn build_trash_view(
        entry: &StoredTemporaryWindowTrash,
        node_map: &HashMap<&str, &StoredProxyNode>,
        group_map: &HashMap<&str, &str>,
    ) -> TemporaryWindowTrashItemDto {
        let s = &entry.config;
        let node = node_map.get(s.proxy_id.as_str()).copied();
        let resolved_group = s.group_id.as_deref().and_then(|gid| {
            group_map
                .get(gid)
                .map(|&name| (gid.to_string(), name.to_string()))
        });
        let (group_id, group_name) = match resolved_group {
            Some((gid, gname)) => (Some(gid), Some(gname)),
            None => (None, None),
        };
        TemporaryWindowTrashItemDto {
            id: s.id.clone(),
            name: s.name.clone(),
            group_id,
            group_name,
            note: s.note.clone(),
            homepage: s.homepage.clone(),
            browser_engine: Some(if s.browser_engine == "edge" {
                "edge".into()
            } else {
                "chrome".into()
            }),
            proxy_id: s.proxy_id.clone(),
            timezone_mode: if s.timezone_mode == "fixed" {
                "fixed".into()
            } else {
                "auto".into()
            },
            locale_mode: if s.locale_mode == "fixed" {
                "fixed".into()
            } else {
                "auto".into()
            },
            linked_accounts: s.linked_accounts.clone(),
            pending_proxy_extension_check: s.pending_proxy_extension_check,
            created_at: s.created_at.clone(),
            updated_at: s.updated_at.clone(),
            deleted_at: entry.deleted_at.clone(),
            timezone: s.timezone.clone(),
            locale: s.locale.clone(),
            exit_ip: s.exit_ip.clone(),
            detected_at: s.detected_at.clone(),
            proxy_name: node
                .map(|n| n.name.clone())
                .or_else(|| entry.proxy_name_snapshot.clone()),
            proxy_exists: node.is_some_and(|n| !n.missing),
            proxy_unavailable: node.is_none_or(|n| !n.enabled || n.missing),
        }
    }

    pub fn list(&self) -> Result<Vec<TemporaryWindowResultDto>, CoreError> {
        let (rows, nodes) = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let rows = repo.list_temporary_windows()?;
            let nodes = repo.read_proxy_store()?.nodes;
            (rows, nodes)
        };
        // 批量构造索引与运行时快照，避免 O(W * (N + R)) 扫描与逐条抢锁
        let node_map: HashMap<&str, &StoredProxyNode> =
            nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let sessions: HashMap<String, String> = self
            .sessions
            .lock()
            .ok()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.opened_at.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let mut active_runs: HashMap<String, String> = HashMap::new();
        for r in self.runs.list().active {
            // close_failed 优先级高于其它活跃态，防止被同账号后一条覆盖
            let replace = active_runs
                .get(&r.account_id)
                .is_none_or(|prev| prev != "close_failed");
            if replace {
                active_runs.insert(r.account_id, r.state);
            }
        }
        let pending: HashSet<String> = self
            .pending
            .lock()
            .ok()
            .map(|p| p.clone())
            .unwrap_or_default();

        Ok(rows
            .iter()
            .map(|r| {
                Self::build_view_with_snapshot(r, &node_map, &sessions, &active_runs, &pending)
            })
            .collect())
    }

    pub fn list_groups(&self) -> Result<Vec<TemporaryWindowGroupDto>, CoreError> {
        let repo = self
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        repo.list_temporary_window_groups()
    }

    pub fn create_group(&self, name_raw: &str) -> Result<TemporaryWindowGroupDto, CoreError> {
        self.check_not_stopping()?;
        let name = validate_group_name(name_raw)?;
        let created = {
            let mut repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let existing = repo.list_temporary_window_groups()?;
            if existing.len() >= MAX_TEMP_WINDOW_GROUPS {
                return Err(CoreError::validation(format!(
                    "最多创建 {MAX_TEMP_WINDOW_GROUPS} 个临时窗口分组"
                )));
            }
            let lower = name.to_lowercase();
            if existing.iter().any(|g| g.name.to_lowercase() == lower) {
                return Err(CoreError::validation("分组名称已存在"));
            }
            repo.create_temporary_window_group(
                &format!("twg_{}", Uuid::new_v4()),
                &name,
                &now_iso(),
            )?
        };
        self.emit_groups_changed();
        Ok(created)
    }

    pub fn rename_group(
        &self,
        id: &str,
        name_raw: &str,
    ) -> Result<TemporaryWindowGroupDto, CoreError> {
        self.check_not_stopping()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("无效的分组标识"));
        }
        let name = validate_group_name(name_raw)?;
        let (updated, has_trash_ref) = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let existing = repo.list_temporary_window_groups()?;
            if !existing.iter().any(|g| g.id == id) {
                return Err(CoreError::not_found("分组不存在"));
            }
            let lower = name.to_lowercase();
            if existing
                .iter()
                .any(|g| g.id != id && g.name.to_lowercase() == lower)
            {
                return Err(CoreError::validation("分组名称已存在"));
            }
            let updated = repo
                .rename_temporary_window_group(id, &name, &now_iso())?
                .ok_or_else(|| CoreError::not_found("分组不存在"))?;
            let trash_ref = repo
                .list_temporary_window_trash()?
                .iter()
                .any(|item| item.config.group_id.as_deref() == Some(id));
            (updated, trash_ref)
        };
        self.emit_groups_changed();
        if has_trash_ref {
            self.emit_trash_changed();
        }
        Ok(updated)
    }

    pub fn remove_group(&self, id: &str) -> Result<Vec<TemporaryWindowGroupDto>, CoreError> {
        self.check_not_stopping()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("无效的分组标识"));
        }
        let (groups, has_active_ref, has_trash_ref) = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let active_ref = repo.has_temporary_windows_in_group(id)?;
            let trash_ref = repo
                .list_temporary_window_trash()?
                .iter()
                .any(|item| item.config.group_id.as_deref() == Some(id));
            let removed = repo.remove_temporary_window_group(id)?;
            if !removed {
                return Err(CoreError::not_found("分组不存在"));
            }
            (repo.list_temporary_window_groups()?, active_ref, trash_ref)
        };
        self.emit_groups_changed();
        if has_active_ref {
            self.emit_changed();
        }
        if has_trash_ref {
            self.emit_trash_changed();
        }
        Ok(groups)
    }

    pub fn move_to_group(
        &self,
        ids: &[String],
        group_id: Option<&str>,
    ) -> Result<Vec<TemporaryWindowResultDto>, CoreError> {
        self.check_not_stopping()?;
        let mut deduped: Vec<String> = Vec::with_capacity(ids.len());
        let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
        for raw in ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                deduped.push(trimmed.to_string());
            }
        }
        if deduped.is_empty() {
            return Err(CoreError::validation("请选择要移动的临时窗口"));
        }
        let target_group_id = group_id.map(str::trim).filter(|s| !s.is_empty());
        {
            let mut repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            if let Some(gid) = target_group_id {
                if !repo.temporary_window_group_exists(gid)? {
                    return Err(CoreError::not_found("目标分组不存在"));
                }
            }
            let updated = repo.move_temporary_windows_to_group(&deduped, target_group_id)?;
            if updated == 0 {
                return Err(CoreError::not_found("未找到要移动的临时窗口"));
            }
        }
        let next = self.list()?;
        if !self.stopping.load(Ordering::SeqCst) {
            if let Ok(payload) = serde_json::to_value(&next) {
                let _ = self
                    .events_tx
                    .send(CoreEvent::new("temporaryWindows.changed", payload));
            }
        }
        Ok(next)
    }

    pub fn list_trash(&self) -> Result<Vec<TemporaryWindowTrashItemDto>, CoreError> {
        let (rows, nodes, groups) = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let rows = repo.list_temporary_window_trash()?;
            let nodes = repo.read_proxy_store()?.nodes;
            let groups = repo.list_temporary_window_groups()?;
            (rows, nodes, groups)
        };
        let node_map: HashMap<&str, &StoredProxyNode> =
            nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let group_map: HashMap<&str, &str> = groups
            .iter()
            .map(|g| (g.id.as_str(), g.name.as_str()))
            .collect();
        Ok(rows
            .iter()
            .map(|r| Self::build_trash_view(r, &node_map, &group_map))
            .collect())
    }

    pub fn list_homepage_presets(
        &self,
    ) -> Result<Vec<TemporaryWindowHomepagePresetDto>, CoreError> {
        let repo = self
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        repo.list_homepage_presets()
    }

    pub fn emit_changed(&self) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(list) = self.list() {
            if let Ok(payload) = serde_json::to_value(&list) {
                let _ = self
                    .events_tx
                    .send(CoreEvent::new("temporaryWindows.changed", payload));
            }
        }
    }

    pub fn emit_groups_changed(&self) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(list) = self.list_groups() {
            if let Ok(payload) = serde_json::to_value(&list) {
                let _ = self
                    .events_tx
                    .send(CoreEvent::new("temporaryWindowGroups.changed", payload));
            }
        }
    }

    pub fn emit_trash_changed(&self) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(list) = self.list_trash() {
            if let Ok(payload) = serde_json::to_value(&list) {
                let _ = self
                    .events_tx
                    .send(CoreEvent::new("temporaryWindowsTrash.changed", payload));
            }
        }
    }

    fn emit_presets_changed(&self) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(list) = self.list_homepage_presets() {
            if let Ok(payload) = serde_json::to_value(&list) {
                let _ = self.events_tx.send(CoreEvent::new(
                    "temporaryWindowsHomepagePresets.changed",
                    payload,
                ));
            }
        }
    }

    fn is_active(&self, id: &str) -> bool {
        let has_sess = self
            .sessions
            .lock()
            .map(|m| m.contains_key(id))
            .unwrap_or(false);
        let is_pend = self.pending.lock().map(|p| p.contains(id)).unwrap_or(false);
        let has_run = self.runs.list().active.iter().any(|r| r.account_id == id);
        has_sess || is_pend || has_run
    }

    /// Profile 管理用：该临时窗口是否正在使用自己的 Profile。
    /// `id` 为 `None` 时询问是否有导入、还原等操作正在移动 `temporary-windows/` 下的目录：
    /// 这类操作会短暂出现「目录已就位、记录未提交」的状态，此时不能把目录当孤儿删除。
    pub fn profile_busy(&self, id: Option<&str>) -> bool {
        match id {
            Some(id) => self.is_active(id),
            None => {
                self.import_active.load(Ordering::SeqCst)
                    || self.pending.lock().map(|p| !p.is_empty()).unwrap_or(true)
            }
        }
    }

    fn assert_idle(&self, id: &str) -> Result<(), CoreError> {
        if self.is_active(id) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "请先关闭此临时窗口并等待任务结束",
                true,
            ));
        }
        Ok(())
    }

    fn acquire_pending(&self, id: &str) -> Result<PendingGuard, CoreError> {
        let active_op = self.begin_active_op();
        self.check_not_stopping()?;
        let mut guard = self
            .pending
            .lock()
            .map_err(|_| CoreError::internal("临时窗口锁已损坏"))?;
        if !guard.insert(id.to_string()) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "此临时窗口正在处理另一项操作",
                true,
            ));
        }
        drop(guard);
        self.emit_changed();
        Ok(PendingGuard {
            id: id.to_string(),
            pending: Arc::clone(&self.pending),
            _active_op: active_op,
        })
    }

    pub fn save(
        &self,
        input: &TemporaryWindowSaveInput,
    ) -> Result<TemporaryWindowResultDto, CoreError> {
        self.check_not_stopping()?;
        let current = match input.id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                let found = repo
                    .get_temporary_window(id)?
                    .ok_or_else(|| CoreError::not_found("临时窗口不存在"))?;
                Some(found)
            }
            None => None,
        };

        let config = normalize_temp_window_input(input, current.as_ref())?;
        let mut live_metadata_only = false;

        if let Some(ref cur) = current {
            let active_run = self
                .runs
                .list()
                .active
                .into_iter()
                .find(|r| r.account_id == cur.id);
            let is_pending = self
                .pending
                .lock()
                .map(|p| p.contains(&cur.id))
                .unwrap_or(false);
            if is_pending
                || active_run
                    .as_ref()
                    .is_some_and(|r| r.state == "close_failed")
            {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "请先关闭此临时窗口并等待任务结束",
                    true,
                ));
            }
            let is_open = self
                .sessions
                .lock()
                .map(|m| m.contains_key(&cur.id))
                .unwrap_or(false)
                || active_run.is_some();
            if is_open {
                if runtime_config_changed(cur, &config) {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "窗口运行中仅可修改名称、分组、备注与关联账号，修改节点、主页或时区语言请先关闭窗口",
                        true,
                    ));
                }
                live_metadata_only = true;
            }
        }

        if !live_metadata_only {
            self.require_usable_node(&config.proxy_id)?;
        }

        let now = now_iso();
        let next = if live_metadata_only {
            let cur = current.unwrap();
            StoredTemporaryWindow {
                name: config.name,
                group_id: config.group_id,
                note: config.note,
                linked_accounts: config.linked_accounts,
                updated_at: now,
                ..cur
            }
        } else {
            let changed_proxy = current
                .as_ref()
                .is_none_or(|c| c.proxy_id != config.proxy_id);
            let keep_auto_tz = current.as_ref().is_some_and(|c| {
                config.timezone_mode == "auto" && !changed_proxy && c.timezone_mode == "auto"
            });
            let keep_auto_loc = current.as_ref().is_some_and(|c| {
                config.locale_mode == "auto" && !changed_proxy && c.locale_mode == "auto"
            });
            let switched_to_auto = current.as_ref().is_some_and(|c| {
                (config.timezone_mode == "auto" && c.timezone_mode != "auto")
                    || (config.locale_mode == "auto" && c.locale_mode != "auto")
            });
            let any_auto = config.timezone_mode == "auto" || config.locale_mode == "auto";
            let keep_meta = current.is_some() && !changed_proxy && any_auto && !switched_to_auto;

            StoredTemporaryWindow {
                id: current
                    .as_ref()
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| format!("tmp_{}", Uuid::new_v4())),
                name: config.name,
                group_id: config.group_id,
                note: config.note,
                homepage: config.homepage,
                browser_engine: config.browser_engine,
                proxy_id: config.proxy_id,
                timezone_mode: config.timezone_mode.clone(),
                locale_mode: config.locale_mode.clone(),
                linked_accounts: config.linked_accounts,
                pending_proxy_extension_check: current
                    .as_ref()
                    .is_some_and(|c| c.pending_proxy_extension_check),
                created_at: current
                    .as_ref()
                    .map(|c| c.created_at.clone())
                    .unwrap_or_else(|| now.clone()),
                updated_at: now,
                timezone: if config.timezone_mode == "fixed" {
                    config.timezone
                } else if keep_auto_tz {
                    current.as_ref().and_then(|c| c.timezone.clone())
                } else {
                    None
                },
                locale: if config.locale_mode == "fixed" {
                    config.locale
                } else if keep_auto_loc {
                    current.as_ref().and_then(|c| c.locale.clone())
                } else {
                    None
                },
                exit_ip: if keep_meta {
                    current.as_ref().and_then(|c| c.exit_ip.clone())
                } else {
                    None
                },
                detected_at: if keep_meta {
                    current.as_ref().and_then(|c| c.detected_at.clone())
                } else {
                    None
                },
                imported_chrome_source: current
                    .as_ref()
                    .and_then(|c| c.imported_chrome_source.clone()),
                purging: None,
            }
        };

        let nodes = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            if let Some(ref gid) = next.group_id {
                if !repo.temporary_window_group_exists(gid)? {
                    return Err(CoreError::not_found("所选分组不存在"));
                }
            }
            repo.save_temporary_window(&next)?;
            repo.read_proxy_store()?.nodes
        };
        self.emit_changed();
        Ok(self.build_view(&next, &nodes))
    }

    pub fn add_homepage_preset(
        &self,
        label: Option<&str>,
        url_raw: &str,
    ) -> Result<Vec<TemporaryWindowHomepagePresetDto>, CoreError> {
        self.check_not_stopping()?;
        let url = normalize_homepage_url(Some(url_raw), true)?;
        let parsed = Url::parse(&url).map_err(|_| CoreError::validation("主页地址无效"))?;
        let raw_label = label.unwrap_or("").trim();
        let resolved_label = if !raw_label.is_empty() {
            raw_label.to_string()
        } else {
            parsed
                .host_str()
                .unwrap_or("")
                .trim_start_matches("www.")
                .chars()
                .take(40)
                .collect()
        };
        if resolved_label.is_empty() || resolved_label.chars().count() > 40 {
            return Err(CoreError::validation("预设名称须为 1–40 个字符"));
        }

        let presets = {
            let mut repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let existing = repo.list_homepage_presets()?;
            if existing.len() >= MAX_CUSTOM_HOMEPAGE_PRESETS {
                return Err(CoreError::validation(format!(
                    "最多保存 {MAX_CUSTOM_HOMEPAGE_PRESETS} 个自定义主页预设"
                )));
            }
            let url_lower = url.to_ascii_lowercase();
            let dup = BUILTIN_HOMEPAGE_URLS
                .iter()
                .any(|u| u.eq_ignore_ascii_case(&url_lower))
                || existing
                    .iter()
                    .any(|p| p.url.eq_ignore_ascii_case(&url_lower));
            if dup {
                return Err(CoreError::validation("该网址已存在于预选项中"));
            }
            repo.add_homepage_preset(
                &format!("hp_{}", Uuid::new_v4()),
                &resolved_label,
                &url,
                &now_iso(),
            )?
        };
        self.emit_presets_changed();
        Ok(presets)
    }

    pub fn remove_homepage_preset(
        &self,
        id: &str,
    ) -> Result<Vec<TemporaryWindowHomepagePresetDto>, CoreError> {
        self.check_not_stopping()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("无效的主页预设标识"));
        }
        let presets = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let (removed, presets) = repo.remove_homepage_preset(id)?;
            if !removed {
                return Err(CoreError::not_found("主页预设不存在"));
            }
            presets
        };
        self.emit_presets_changed();
        Ok(presets)
    }

    async fn detect_region_inner(&self, id: &str) -> Result<StoredTemporaryWindow, CoreError> {
        let value = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            repo.get_temporary_window(id)?
                .ok_or_else(|| CoreError::not_found("临时窗口不存在"))?
        };
        self.require_usable_node(&value.proxy_id)?;
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let store = repo.read_proxy_store()?;
            if let Some(conflict) = self.proxies.get_node_udp_conflict(&value.proxy_id, &store) {
                return Err(CoreError::proxy_unavailable(conflict.message));
            }
        }
        let fixed_tz = value.timezone_mode == "fixed";
        let fixed_loc = value.locale_mode == "fixed";
        if (fixed_tz && value.timezone.is_none()) || (fixed_loc && value.locale.is_none()) {
            return Err(CoreError::validation(
                "固定时区或语言配置缺失，请先编辑保存",
            ));
        }
        if fixed_tz && fixed_loc {
            return Ok(value);
        }

        self.proxies.ensure_running().await?;
        self.check_not_stopping()?;
        self.require_usable_node(&value.proxy_id)?;
        let Some(proxy_url) = self.proxies.proxy_for_node(Some(&value.proxy_id))? else {
            return Err(CoreError::proxy_unavailable("无法连接所选出口节点"));
        };

        let detected = tokio::select! {
            res = lookup_through_proxy(&proxy_url, fixed_tz) => res,
            _ = self.shutdown_cancel.cancelled() => {
                return Err(CoreError::new(codes::AGENT_DRAINING, "应用正在退出", false));
            }
        };
        self.check_not_stopping()?;

        let ok = if fixed_tz {
            detected
                .as_ref()
                .and_then(|d| d.locale.as_deref())
                .is_some()
        } else {
            detected
                .as_ref()
                .and_then(|d| d.timezone.as_deref())
                .is_some()
        };
        if !ok {
            let cleared = StoredTemporaryWindow {
                timezone: if fixed_tz { value.timezone } else { None },
                locale: if fixed_loc { value.locale } else { None },
                exit_ip: None,
                detected_at: None,
                ..value
            };
            if let Ok(repo) = self.repo.lock() {
                let _ = repo.save_temporary_window_preserving_group(&cleared);
            }
            return Err(CoreError::proxy_unavailable(format!(
                "出口 IP {}探测失败，请检查节点连接后重试",
                if fixed_tz { "语言" } else { "时区" }
            )));
        }

        let region = detected.unwrap();
        let mut next = StoredTemporaryWindow {
            timezone: if fixed_tz {
                value.timezone
            } else {
                region.timezone
            },
            locale: if fixed_loc {
                value.locale
            } else {
                Some(region.locale.unwrap_or_else(|| "en-US".into()))
            },
            exit_ip: region.ip,
            detected_at: Some(now_iso()),
            ..value
        };
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            next.group_id = repo.save_temporary_window_preserving_group(&next)?;
        }
        self.emit_changed();
        Ok(next)
    }

    pub async fn detect_region(&self, id: &str) -> Result<TemporaryWindowResultDto, CoreError> {
        self.check_not_stopping()?;
        self.assert_idle(id)?;
        let _guard = self.acquire_pending(id)?;
        let res = self.detect_region_inner(id).await;
        drop(_guard);
        self.emit_changed();
        let updated = res?;
        let nodes = self.read_proxy_nodes()?;
        Ok(self.build_view(&updated, &nodes))
    }

    pub async fn open(
        self: &Arc<Self>,
        id: &str,
        operation_id: Option<String>,
    ) -> Result<bool, CoreError> {
        self.check_not_stopping()?;
        self.assert_idle(id)?;
        let _guard = self.acquire_pending(id)?;

        let result: Result<(), CoreError> = async {
            let mut value = self.detect_region_inner(id).await?;
            self.check_not_stopping()?;
            self.require_usable_node(&value.proxy_id)?;
            let profile_dir = self.validate_dir_path(&self.profile_root, id, "临时窗口")?;
            self.check_not_stopping()?;

            let mut pending_proxy_check = value.pending_proxy_extension_check;
            if pending_proxy_check && !has_enabled_proxy_extensions_in_profile(&profile_dir) {
                pending_proxy_check = false;
                value.pending_proxy_extension_check = false;
                value.updated_at = now_iso();
                if let Ok(repo) = self.repo.lock() {
                    let _ = repo.save_temporary_window_preserving_group(&value);
                }
                self.emit_changed();
            }

            let engine = BrowserEngine::parse_optional(Some(&value.browser_engine))?;
            let cancel = self.shutdown_cancel.child_token();

            let proxy = self
                .launcher
                .resolve_proxy_for_node(
                    Some(&value.proxy_id),
                    Vec::new(),
                    "所选出口节点不可用，请启用节点或重新选择",
                    &cancel,
                )
                .await?;
            let locale = value
                .locale
                .clone()
                .unwrap_or_else(|| DEFAULT_BROWSER_LOCALE.into());

            let spec = LaunchSpec {
                account_id: id.to_string(),
                operation_id,
                purpose: "temporary-window".into(),
                effective_source: Some("manual".into()),
                user_data_dir: profile_dir,
                headless: false,
                engine,
                environment_mode: "fixed".into(),
                locale: Some(locale),
                timezone_id: value.timezone.clone(),
                proxy: LaunchProxyOptions {
                    server: proxy.server,
                    bypass: Vec::new(),
                    no_proxy_server: proxy.no_proxy_server,
                },
                environment_snapshot: None,
                enable_network: false,
            };

            let handle = self.launcher.launch_manual(spec, &cancel).await?;
            if self.stopping.load(Ordering::SeqCst) {
                handle.close("app-shutdown").await;
                return Err(CoreError::new(codes::AGENT_DRAINING, "应用正在退出", false));
            }
            let run_id = handle.run_id.clone();

            let target_url = if pending_proxy_check {
                "chrome://extensions/".to_string()
            } else if !value.homepage.is_empty() {
                value.homepage.clone()
            } else if engine == BrowserEngine::Edge {
                "edge://newtab/".to_string()
            } else {
                "chrome://newtab/".to_string()
            };

            // 初始页导航失败不报错、不关窗，保留已打开的浏览器窗口
            let _ = handle
                .manual
                .navigate(
                    &handle.primary_target_id,
                    &target_url,
                    WaitUntil::DomContentLoaded,
                    INITIAL_PAGE_NAV_TIMEOUT,
                    &cancel,
                )
                .await;
            let _ = handle.manual.activate(&handle.primary_target_id).await;

            let session = Arc::new(ActiveTempSession {
                opened_at: now_iso(),
                run_id: run_id.clone(),
                cancel: cancel.clone(),
            });
            if let Ok(mut map) = self.sessions.lock() {
                map.insert(id.to_string(), Arc::clone(&session));
            }

            // 后台监听窗口关闭事件，自动通过 BrowserRunRegistry 回收进程树并更新状态
            let mgr = Arc::clone(self);
            let win_id = id.to_string();
            let sess_ref = Arc::clone(&session);
            tokio::spawn(async move {
                mgr.watch_temp_window(win_id, handle, sess_ref).await;
            });

            Ok(())
        }
        .await;

        drop(_guard);
        self.emit_changed();
        result.map(|()| true)
    }

    async fn watch_temp_window(
        self: Arc<Self>,
        id: String,
        handle: ManualBrowserHandle,
        session: Arc<ActiveTempSession>,
    ) {
        tokio::select! {
            _ = handle.manual.wait_closed() => {}
            _ = session.cancel.cancelled() => {}
        }
        handle.close("temporary-window-close").await;
        if let Ok(mut map) = self.sessions.lock() {
            if map.get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &session)) {
                map.remove(&id);
            }
        }
        self.recheck_proxy_extension_flag(&id);
        self.emit_changed();
    }

    fn recheck_proxy_extension_flag(&self, id: &str) {
        let stored = self
            .repo
            .lock()
            .ok()
            .and_then(|r| r.get_temporary_window(id).ok().flatten());
        let Some(mut stored) = stored else {
            return;
        };
        if !stored.pending_proxy_extension_check {
            return;
        }
        if let Ok(profile_dir) = self.validate_dir_path(&self.profile_root, id, "临时窗口") {
            if !has_enabled_proxy_extensions_in_profile(&profile_dir) {
                stored.pending_proxy_extension_check = false;
                stored.updated_at = now_iso();
                if let Ok(repo) = self.repo.lock() {
                    let _ = repo.save_temporary_window_preserving_group(&stored);
                }
            }
        }
    }

    pub async fn close(&self, id: &str) -> Result<bool, CoreError> {
        self.check_not_stopping()?;
        {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            if repo.get_temporary_window(id)?.is_none() {
                return Err(CoreError::not_found("临时窗口不存在"));
            }
        }
        let _guard = self.acquire_pending(id)?;
        let res = self.close_session_inner(id).await;
        drop(_guard);
        self.emit_changed();
        res.map(|()| true)
    }

    async fn close_session_inner(&self, id: &str) -> Result<(), CoreError> {
        let session_opt = self.sessions.lock().ok().and_then(|m| m.get(id).cloned());
        if let Some(ref s) = session_opt {
            s.cancel.cancel();
        }
        let active_run = self
            .runs
            .list()
            .active
            .into_iter()
            .find(|r| r.account_id == id);
        if let Some(run) = active_run {
            if run.state == "close_failed" {
                self.runs.recheck_failed(&run.browser_run_id).await;
            } else {
                let _ = self
                    .runs
                    .close(&run.browser_run_id, "temporary-window-close")
                    .await;
            }
        } else if let Some(ref s) = session_opt {
            let _ = self.runs.close(&s.run_id, "temporary-window-close").await;
        }

        if self.runs.list().active.iter().any(|r| r.account_id == id) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "浏览器尚未完全关闭，请重试关闭后再编辑或删除",
                true,
            ));
        }
        if let Ok(mut map) = self.sessions.lock() {
            map.remove(id);
        }
        self.recheck_proxy_extension_flag(id);
        Ok(())
    }

    pub async fn remove(&self, id: &str) -> Result<bool, CoreError> {
        self.check_not_stopping()?;
        self.assert_idle(id)?;
        if self.emptying_trash.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "正在清空回收站，请稍后重试",
                true,
            ));
        }
        let _guard = self.acquire_pending(id)?;

        let res: Result<(), CoreError> = async {
            if self.emptying_trash.load(Ordering::SeqCst) {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "正在清空回收站，请稍后重试",
                    true,
                ));
            }
            let (current, proxy_name) = {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                let current = repo
                    .get_temporary_window(id)?
                    .ok_or_else(|| CoreError::not_found("临时窗口不存在"))?;
                let nodes = repo.read_proxy_store()?.nodes;
                let proxy_name = nodes
                    .into_iter()
                    .find(|n| n.id == current.proxy_id)
                    .map(|n| n.name);
                (current, proxy_name)
            };

            let src = self.validate_dir_path(&self.profile_root, id, "临时窗口")?;
            let dst = self.validate_dir_path(&self.trash_root, id, "临时窗口回收站")?;
            // 等正在进行的缓存清理结束再移走目录：两者同时操作，Windows 上移动会失败。
            let _profile_lease = self
                .launcher
                .profile_leases()
                .acquire_for_removal(&src)
                .await?;
            let has_profile = path_exists_no_follow(&src)?;
            if has_profile {
                if path_exists_no_follow(&dst)? {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "回收站已存在同标识目录，请先处理回收站中的旧条目",
                        true,
                    ));
                }
                let trash_root = self.trash_root.clone();
                let src_c = src.clone();
                let dst_c = dst.clone();
                tokio::task::spawn_blocking(move || {
                    fs::create_dir_all(&trash_root)?;
                    fs::rename(&src_c, &dst_c)
                })
                .await
                .map_err(|e| CoreError::internal(format!("移动目录任务失败：{e}")))?
                .map_err(|e| CoreError::internal(format!("移动临时窗口目录到回收站失败：{e}")))?;
            }

            let db_res = {
                let mut repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.move_temporary_window_to_trash(id, &now_iso(), proxy_name.as_deref(), &current)
            };
            if let Err(err) = db_res {
                if has_profile
                    && !path_exists_no_follow(&src).unwrap_or(false)
                    && path_exists_no_follow(&dst).unwrap_or(false)
                {
                    let _ = fs::rename(&dst, &src);
                }
                return Err(err);
            }
            Ok(())
        }
        .await;

        drop(_guard);
        self.emit_changed();
        self.emit_trash_changed();
        res.map(|()| true)
    }

    pub async fn restore(
        &self,
        id: &str,
        proxy_id_override: Option<&str>,
    ) -> Result<TemporaryWindowResultDto, CoreError> {
        self.check_not_stopping()?;
        if self.emptying_trash.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "正在清空回收站，请稍后重试",
                true,
            ));
        }
        let _guard = self.acquire_pending(id)?;

        let restored_res: Result<StoredTemporaryWindow, CoreError> = async {
            let (entry, exists_in_active, nodes) = {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                let entry = repo
                    .get_temporary_window_trash(id)?
                    .ok_or_else(|| CoreError::not_found("回收站中不存在此临时窗口"))?;
                let exists = repo.get_temporary_window(id)?.is_some();
                let nodes = repo.read_proxy_store()?.nodes;
                (entry, exists, nodes)
            };
            if entry.config.purging == Some(true) {
                return Err(CoreError::validation(
                    "该临时窗口已开始彻底删除且部分数据可能已清除，无法恢复，请重新点击彻底删除完成清理",
                ));
            }
            if exists_in_active {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "该临时窗口已存在于列表中，无法重复恢复",
                    false,
                ));
            }

            let cur = entry.config;
            let target_proxy_id = match proxy_id_override.map(str::trim).filter(|s| !s.is_empty()) {
                Some(pid) => {
                    self.require_usable_node(pid)?;
                    pid.to_string()
                }
                None => {
                    if !nodes.iter().any(|n| n.id == cur.proxy_id && !n.missing) {
                        return Err(CoreError::proxy_unavailable(
                            "原出口节点已删除或失效，请重新选择可用出口节点后再恢复",
                        ));
                    }
                    cur.proxy_id.clone()
                }
            };

            let changed_proxy = target_proxy_id != cur.proxy_id;
            let keep_auto_tz = cur.timezone_mode == "auto" && !changed_proxy;
            let keep_auto_loc = cur.locale_mode == "auto" && !changed_proxy;
            let any_auto = cur.timezone_mode == "auto" || cur.locale_mode == "auto";
            let keep_meta = !changed_proxy && any_auto;

            let mut next = StoredTemporaryWindow {
                group_id: cur.group_id.filter(|g| !g.is_empty()),
                proxy_id: target_proxy_id,
                updated_at: now_iso(),
                timezone: if cur.timezone_mode == "fixed" || keep_auto_tz {
                    cur.timezone
                } else {
                    None
                },
                locale: if cur.locale_mode == "fixed" || keep_auto_loc {
                    cur.locale
                } else {
                    None
                },
                exit_ip: if keep_meta { cur.exit_ip } else { None },
                detected_at: if keep_meta { cur.detected_at } else { None },
                purging: None,
                ..cur
            };

            let src = self.validate_dir_path(&self.trash_root, id, "临时窗口回收站")?;
            let dst = self.validate_dir_path(&self.profile_root, id, "临时窗口")?;
            let has_profile = path_exists_no_follow(&src)?;
            if has_profile {
                if path_exists_no_follow(&dst)? {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "目标 Profile 目录已存在，为避免覆盖已中止恢复",
                        false,
                    ));
                }
                let profile_root = self.profile_root.clone();
                let src_c = src.clone();
                let dst_c = dst.clone();
                tokio::task::spawn_blocking(move || {
                    fs::create_dir_all(&profile_root)?;
                    fs::rename(&src_c, &dst_c)
                })
                .await
                .map_err(|e| CoreError::internal(format!("恢复目录任务失败：{e}")))?
                .map_err(|e| CoreError::internal(format!("恢复临时窗口目录失败：{e}")))?;
            }

            let db_res = {
                let mut repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                // 在提交锁内复核原分组是否仍在，避免恢复目录期间分组被删导致外键冲突
                if let Some(ref gid) = next.group_id {
                    if !repo.temporary_window_group_exists(gid)? {
                        next.group_id = None;
                    }
                }
                repo.restore_temporary_window_from_trash(id, &next)
            };
            if let Err(err) = db_res {
                if has_profile && !path_exists_no_follow(&src).unwrap_or(false) && path_exists_no_follow(&dst).unwrap_or(false) {
                    let _ = fs::rename(&dst, &src);
                }
                return Err(err);
            }
            Ok(next)
        }
        .await;

        drop(_guard);
        self.emit_changed();
        self.emit_trash_changed();
        let next = restored_res?;
        let nodes = self.read_proxy_nodes()?;
        Ok(self.build_view(&next, &nodes))
    }

    pub async fn purge_trash(&self, id: &str) -> Result<bool, CoreError> {
        self.check_not_stopping()?;
        if self.emptying_trash.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "正在清空回收站，请稍后重试",
                true,
            ));
        }
        let _guard = self.acquire_pending(id)?;
        let res: Result<(), CoreError> = async {
            {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                if repo.get_temporary_window_trash(id)?.is_none() {
                    return Err(CoreError::not_found("回收站中不存在此临时窗口"));
                }
                repo.mark_temporary_window_trash_purging(id)?;
            }
            let target = self.validate_dir_path(&self.trash_root, id, "临时窗口回收站")?;
            remove_dir_with_retries(target).await?;
            {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.remove_temporary_window_trash(id)?;
            }
            Ok(())
        }
        .await;
        drop(_guard);
        self.emit_trash_changed();
        res.map(|()| true)
    }

    pub async fn empty_trash(&self) -> Result<TemporaryWindowEmptyTrashResultDto, CoreError> {
        let _active_op = self.begin_active_op();
        self.check_not_stopping()?;
        if self
            .emptying_trash
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "正在清空回收站，请稍后重试",
                true,
            ));
        }
        let _flag_guard = AtomicFlagReset(Arc::clone(&self.emptying_trash));

        let res: Result<u32, CoreError> = async {
            let snapshot = {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.list_temporary_window_trash()?
            };
            {
                let pending = self
                    .pending
                    .lock()
                    .map_err(|_| CoreError::internal("临时窗口锁已损坏"))?;
                if snapshot.iter().any(|e| pending.contains(&e.id)) {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "回收站中有条目正在处理中，请稍后重试",
                        true,
                    ));
                }
            }
            let mut purged_count = 0u32;
            for entry in snapshot {
                self.check_not_stopping()?;
                {
                    let repo = self
                        .repo
                        .lock()
                        .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                    repo.mark_temporary_window_trash_purging(&entry.id)?;
                }
                let target =
                    self.validate_dir_path(&self.trash_root, &entry.id, "临时窗口回收站")?;
                remove_dir_with_retries(target).await?;
                let removed = {
                    let repo = self
                        .repo
                        .lock()
                        .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                    repo.remove_temporary_window_trash(&entry.id)?
                };
                if removed {
                    purged_count += 1;
                }
            }
            Ok(purged_count)
        }
        .await;

        drop(_flag_guard);
        self.emit_trash_changed();
        Ok(TemporaryWindowEmptyTrashResultDto {
            ok: true,
            purged_count: res?,
        })
    }

    pub async fn clear_data(
        &self,
        id: &str,
        clear_linked_accounts: bool,
    ) -> Result<bool, CoreError> {
        self.check_not_stopping()?;
        self.assert_idle(id)?;
        let _guard = self.acquire_pending(id)?;
        let res: Result<(), CoreError> = async {
            let mut current = {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.get_temporary_window(id)?
                    .ok_or_else(|| CoreError::not_found("临时窗口不存在"))?
            };
            let target = self.validate_dir_path(&self.profile_root, id, "临时窗口")?;
            let _profile_lease = self
                .launcher
                .profile_leases()
                .acquire_for_removal(&target)
                .await?;
            remove_dir_with_retries(target).await?;
            if clear_linked_accounts || current.pending_proxy_extension_check {
                if clear_linked_accounts {
                    current.linked_accounts.clear();
                }
                current.pending_proxy_extension_check = false;
                current.updated_at = now_iso();
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.save_temporary_window_preserving_group(&current)?;
            }
            Ok(())
        }
        .await;
        drop(_guard);
        self.emit_changed();
        res.map(|()| true)
    }

    pub async fn scan_chrome_profiles(
        &self,
        user_data_dir: Option<String>,
    ) -> Result<ChromeProfileScanResultDto, CoreError> {
        self.check_not_stopping()?;
        let existing_sources: Vec<ImportedChromeSourceRef> = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            repo.list_temporary_windows()?
                .into_iter()
                .filter_map(|w| w.imported_chrome_source)
                .map(|src| ImportedChromeSourceRef {
                    user_data_dir: src.user_data_dir,
                    directory: src.directory,
                })
                .collect()
        };
        let data_root = self.data_root.clone();
        tokio::task::spawn_blocking(move || {
            scan_chrome_user_data_sync(user_data_dir.as_deref(), &data_root, &existing_sources)
        })
        .await
        .map_err(|e| CoreError::internal(format!("扫描 Chrome Profile 失败：{e}")))
    }

    pub async fn import_chrome_profiles<FProgress>(
        self: &Arc<Self>,
        params: ChromeProfileImportParamsInput,
        operation_id: String,
        on_progress: FProgress,
    ) -> Result<ChromeProfileImportResultDto, CoreError>
    where
        FProgress: Fn(&str, String, f64) + Send + Sync + 'static,
    {
        let _active_op = self.begin_active_op();
        self.check_not_stopping()?;
        if self
            .import_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "当前已有 Chrome Profile 导入任务正在进行，请等待完成后重试",
                true,
            ));
        }
        let _flag_guard = AtomicFlagReset(Arc::clone(&self.import_active));

        let mgr = Arc::clone(self);
        let skip_cache = params.skip_cache.unwrap_or(true);
        let clear_sessions = params.clear_sessions.unwrap_or(true);
        let user_data_dir = params.user_data_dir;
        let items = params.items;
        let data_root = self.data_root.clone();
        let profile_root = self.profile_root.clone();
        let stopping = Arc::clone(&self.stopping);

        let res = tokio::task::spawn_blocking(move || {
            import_chrome_profiles_sync(
                user_data_dir.as_deref(),
                skip_cache,
                clear_sessions,
                &items,
                &data_root,
                &profile_root,
                &operation_id,
                stopping,
                |item| {
                    let save_input = TemporaryWindowSaveInput {
                        id: None,
                        name: item.name.clone(),
                        group_id: item.group_id.clone().map(|g| {
                            let t = g.trim().to_string();
                            if t.is_empty() {
                                None
                            } else {
                                Some(t)
                            }
                        }),
                        note: item.note.clone(),
                        homepage: item.homepage.clone(),
                        browser_engine: Some("chrome".into()),
                        proxy_id: item.proxy_id.clone(),
                        timezone_mode: item.timezone_mode.clone(),
                        locale_mode: item.locale_mode.clone(),
                        timezone: item.timezone.clone(),
                        locale: item.locale.clone(),
                        linked_accounts: item.linked_accounts.clone(),
                    };
                    let normalized = normalize_temp_window_input(&save_input, None)?;
                    if let Some(ref gid) = normalized.group_id {
                        let repo = mgr
                            .repo
                            .lock()
                            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                        if !repo.temporary_window_group_exists(gid)? {
                            return Err(CoreError::not_found("所选分组不存在"));
                        }
                    }
                    mgr.require_usable_node(&normalized.proxy_id)?;
                    Ok((normalized.name.clone(), normalized))
                },
                |committed: CommittedImportInput<NormalizedTempWindow>| {
                    let norm = committed.normalized;
                    let mut record = StoredTemporaryWindow {
                        id: committed.window_id,
                        name: norm.name,
                        group_id: norm.group_id,
                        note: norm.note,
                        homepage: norm.homepage,
                        browser_engine: norm.browser_engine,
                        proxy_id: norm.proxy_id,
                        timezone_mode: norm.timezone_mode.clone(),
                        locale_mode: norm.locale_mode.clone(),
                        linked_accounts: norm.linked_accounts,
                        pending_proxy_extension_check: committed.pending_proxy_extension_check,
                        created_at: committed.imported_at.clone(),
                        updated_at: committed.imported_at.clone(),
                        timezone: if norm.timezone_mode == "fixed" {
                            norm.timezone
                        } else {
                            None
                        },
                        locale: if norm.locale_mode == "fixed" {
                            norm.locale
                        } else {
                            None
                        },
                        exit_ip: None,
                        detected_at: None,
                        imported_chrome_source: Some(StoredImportedChromeSource {
                            user_data_dir: committed.source_user_data_dir,
                            directory: committed.source_directory,
                            imported_at: committed.imported_at,
                        }),
                        purging: None,
                    };
                    {
                        let repo = mgr
                            .repo
                            .lock()
                            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                        // 若导入复制期间目标分组被删除，回落至未分组而非丢弃已复制的 Profile
                        if let Some(ref gid) = record.group_id {
                            if !repo.temporary_window_group_exists(gid)? {
                                record.group_id = None;
                            }
                        }
                        repo.save_temporary_window(&record)?;
                    }
                    mgr.emit_changed();
                    Ok(())
                },
                |stage, msg, progress| on_progress(stage, msg, progress),
            )
        })
        .await
        .map_err(|e| CoreError::internal(format!("导入任务失败：{e}")))?;

        drop(_flag_guard);
        res
    }

    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.shutdown_cancel.cancel();
        let ids: Vec<String> = self
            .sessions
            .lock()
            .ok()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        for id in ids {
            let _ = self.close_session_inner(&id).await;
        }
        let mut active_rx = self.active_ops_tx.subscribe();
        let _ = active_rx.wait_for(|&count| count == 0).await;
    }

    fn validate_dir_path(&self, root: &Path, id: &str, label: &str) -> Result<PathBuf, CoreError> {
        if !is_valid_temp_window_id(id) {
            return Err(CoreError::validation("无效的临时窗口标识"));
        }
        let target = root.join(id);
        for candidate in [root, target.as_path()] {
            match fs::symlink_metadata(candidate) {
                Ok(meta) => {
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return Err(CoreError::validation(format!(
                            "{label}目录不能是文件或链接"
                        )));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(CoreError::internal(format!("检查{label}目录失败：{err}")));
                }
            }
        }
        Ok(target)
    }
}

struct ActiveOpGuard {
    tx: watch::Sender<usize>,
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        self.tx.send_modify(|n| *n = n.saturating_sub(1));
    }
}

struct AtomicFlagReset(Arc<AtomicBool>);

impl Drop for AtomicFlagReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct PendingGuard {
    id: String,
    pending: Arc<Mutex<HashSet<String>>>,
    _active_op: ActiveOpGuard,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.remove(&self.id);
        }
    }
}

pub fn is_valid_temp_window_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("tmp_") else {
        return false;
    };
    rest.len() == 36
        && rest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

pub fn normalize_homepage_url(raw: Option<&str>, required: bool) -> Result<String, CoreError> {
    let msg = "默认主页须为有效的 HTTP/HTTPS 网址，且不能包含用户名或密码";
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        if required {
            return Err(CoreError::validation(msg));
        }
        return Ok(String::new());
    };
    let parsed = Url::parse(trimmed).map_err(|_| CoreError::validation(msg))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.as_str().len() > 4096
    {
        return Err(CoreError::validation(msg));
    }
    Ok(parsed.into())
}

fn normalize_linked_accounts(
    raw: Option<&[TemporaryWindowSiteAccountsDto]>,
    current: Option<&StoredTemporaryWindow>,
) -> Result<Vec<TemporaryWindowSiteAccountsDto>, CoreError> {
    let items: Vec<TemporaryWindowSiteAccountsDto> = match raw {
        Some(slice) => slice.to_vec(),
        None => current
            .map(|c| c.linked_accounts.clone())
            .unwrap_or_default(),
    };
    if items.len() > 50 {
        return Err(CoreError::validation("单个窗口最多关联 50 个网站"));
    }
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, (String, Vec<String>, HashSet<String>)> = HashMap::new();
    for entry in items {
        let site = entry.site.trim().to_string();
        if site.is_empty() || site.chars().count() > 64 {
            return Err(CoreError::validation("网站名称须为 1–64 个字符"));
        }
        let site_key = site.to_lowercase();
        if !groups.contains_key(&site_key) {
            order.push(site_key.clone());
            groups.insert(site_key.clone(), (site.clone(), Vec::new(), HashSet::new()));
        }
        let (canonical_site, accs, seen) = groups.get_mut(&site_key).unwrap();
        for raw_acc in entry.accounts {
            let acc = raw_acc.trim().to_string();
            if acc.is_empty() || acc.chars().count() > 128 {
                return Err(CoreError::validation(format!(
                    "网站「{canonical_site}」的账号标识须为 1–128 个字符"
                )));
            }
            let acc_key = acc.to_lowercase();
            if seen.insert(acc_key) {
                accs.push(acc);
            }
        }
        if accs.is_empty() {
            return Err(CoreError::validation(format!(
                "网站「{canonical_site}」至少需要填写 1 个关联账号"
            )));
        }
        if accs.len() > 50 {
            return Err(CoreError::validation(format!(
                "网站「{canonical_site}」最多关联 50 个账号"
            )));
        }
    }
    if order.len() > 50 {
        return Err(CoreError::validation("单个窗口最多关联 50 个网站"));
    }
    Ok(order
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .map(|(site, accounts, _)| TemporaryWindowSiteAccountsDto { site, accounts })
        .collect())
}

fn validate_group_name(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > 40 {
        return Err(CoreError::validation("分组名称须为 1–40 个字符"));
    }
    if matches!(trimmed, "未分组" | "全部分组") {
        return Err(CoreError::validation(format!(
            "「{trimmed}」为内置保留名称，请换一个分组名"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_temp_window_input(
    input: &TemporaryWindowSaveInput,
    current: Option<&StoredTemporaryWindow>,
) -> Result<NormalizedTempWindow, CoreError> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(CoreError::validation("名称须为 1–100 个字符"));
    }
    let group_id = match &input.group_id {
        None => current.and_then(|c| c.group_id.clone()),
        Some(None) => None,
        Some(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    };
    let note = input.note.clone().unwrap_or_default();
    if note.chars().count() > 2000 {
        return Err(CoreError::validation("备注最多 2000 个字符"));
    }
    let homepage = match input.homepage.as_deref() {
        Some(raw) => normalize_homepage_url(Some(raw), false)?,
        None => current
            .map(|c| normalize_homepage_url(Some(&c.homepage), false))
            .transpose()?
            .unwrap_or_default(),
    };
    let proxy_id = input.proxy_id.trim().to_string();
    if proxy_id.is_empty() {
        return Err(CoreError::validation("请选择出口节点"));
    }
    let current_engine = current.map(|c| {
        if c.browser_engine == "edge" {
            "edge"
        } else {
            "chrome"
        }
    });
    let engine_str = match input.browser_engine.as_deref() {
        Some(raw) => raw.trim(),
        None => current_engine.unwrap_or("chrome"),
    };
    if !matches!(engine_str, "chrome" | "edge") {
        return Err(CoreError::validation("浏览器内核只能为 chrome 或 edge"));
    }
    if let Some(cur_eng) = current_engine {
        if engine_str != cur_eng {
            return Err(CoreError::validation(
                "临时窗口创建后不可更改浏览器内核，请新建窗口以使用其他浏览器",
            ));
        }
    }

    let timezone_mode = input
        .timezone_mode
        .as_deref()
        .or_else(|| current.map(|c| c.timezone_mode.as_str()))
        .unwrap_or("auto")
        .to_string();
    let locale_mode = input
        .locale_mode
        .as_deref()
        .or_else(|| current.map(|c| c.locale_mode.as_str()))
        .unwrap_or("auto")
        .to_string();
    if !matches!(timezone_mode.as_str(), "auto" | "fixed") {
        return Err(CoreError::validation("时区模式只能为自动推测或固定"));
    }
    if !matches!(locale_mode.as_str(), "auto" | "fixed") {
        return Err(CoreError::validation("语言模式只能为自动推测或固定"));
    }

    let timezone = if timezone_mode == "fixed" {
        let raw_tz = input.timezone.as_deref().or_else(|| {
            current
                .filter(|c| c.timezone_mode == "fixed")
                .and_then(|c| c.timezone.as_deref())
        });
        let tz = raw_tz.and_then(normalize_timezone).ok_or_else(|| {
            CoreError::validation(
                "请提供有效的 IANA 时区，例如 Asia/Shanghai 或 America/Los_Angeles",
            )
        })?;
        Some(tz)
    } else {
        None
    };

    let locale = if locale_mode == "fixed" {
        let raw_loc = input.locale.as_deref().or_else(|| {
            current
                .filter(|c| c.locale_mode == "fixed")
                .and_then(|c| c.locale.as_deref())
        });
        let loc = raw_loc
            .and_then(normalize_locale)
            .filter(|l| l != "und")
            .ok_or_else(|| CoreError::validation("请提供有效的语言标签，例如 zh-CN 或 en-US"))?;
        Some(loc)
    } else {
        None
    };

    let linked_accounts = normalize_linked_accounts(input.linked_accounts.as_deref(), current)?;

    Ok(NormalizedTempWindow {
        name,
        group_id,
        note,
        homepage,
        browser_engine: engine_str.to_string(),
        proxy_id,
        timezone_mode,
        locale_mode,
        timezone,
        locale,
        linked_accounts,
    })
}

fn runtime_config_changed(cur: &StoredTemporaryWindow, next: &NormalizedTempWindow) -> bool {
    cur.proxy_id != next.proxy_id
        || cur.homepage != next.homepage
        || cur.timezone_mode != next.timezone_mode
        || cur.locale_mode != next.locale_mode
        || (next.timezone_mode == "fixed" && cur.timezone != next.timezone)
        || (next.locale_mode == "fixed" && cur.locale != next.locale)
}

fn path_exists_no_follow(path: &Path) -> Result<bool, CoreError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::internal(format!("检查目录状态失败：{err}"))),
    }
}

async fn remove_dir_with_retries(target: PathBuf) -> Result<(), CoreError> {
    tokio::task::spawn_blocking(move || {
        for attempt in 0..4 {
            match fs::remove_dir_all(&target) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) if attempt < 3 => {
                    let _ = err;
                    std::thread::sleep(Duration::from_millis(120));
                }
                Err(err) => {
                    return Err(CoreError::internal(format!("清理临时窗口目录失败：{err}")));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| CoreError::internal(format!("清理目录任务失败：{e}")))?
}
