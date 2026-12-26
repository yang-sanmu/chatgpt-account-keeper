//! ChatGPT 账号 Profile 目录管理（对齐 `src/profileManager.js`）：
//! 扫描关联/孤儿/归档/回收站目录、按白名单清理可重建缓存、孤儿归档/还原/彻底删除，
//! 以及 `accounts.remove` 同盘原子式 Profile 编排（`detach` / `archive` / `purge` + 回滚 + 共享保护）。
//!
//! 其余三类 Profile（临时窗口、iCloud、DO）的扫描与清理在 `storage.rs`，复用这里的安全检查。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::browser::chrome_profile_import::detect_chrome_lock;
use crate::browser::locks::AccountLockRegistry;
use crate::browser::runs::BrowserRunRegistry;
use crate::dto::{
    JsonValue, ProfileCleanResultDto, ProfileCleanSkippedDto, ProfileInfoDto, ProfileScanResultDto,
    ProfileTotalsDto,
};
use crate::error::{codes, CoreError};
use crate::profile::leases::{MaintenanceLease, ProfileLeaseRegistry};
use crate::profile::storage::{OwnerSources, ProfileKind};

/// 可清理的缓存目录白名单。全部是 Chrome 下次启动会自动重建的内容。
///
/// 刻意不包含 Cookies、Login Data、Local Storage、IndexedDB、Session Storage、
/// Service Worker 的 CacheStorage（站点存储）与扩展：清理缓存绝不能让任何账号掉登录。
pub(crate) const CACHE_PATHS: &[&[&str]] = &[
    &["Default", "Cache"],
    &["Default", "Code Cache"],
    &["Default", "GPUCache"],
    &["Default", "DawnGraphiteCache"],
    &["Default", "DawnWebGPUCache"],
    &["GrShaderCache"],
    &["ShaderCache"],
    &["GPUPersistentCache"],
    &["component_crx_cache"],
    &["extensions_crx_cache"],
];

#[derive(Debug, Clone)]
pub struct ProfileAccountRef {
    pub id: String,
    pub label: String,
    pub profile_dir: String,
}

#[derive(Debug, Clone, Default)]
pub struct CacheCleanReport {
    pub missing: bool,
    pub freed_bytes: u64,
    pub freed_files: u32,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CacheInspectReport {
    pub missing: bool,
    pub cache_bytes: u64,
    pub cache_files: u32,
}

#[derive(Clone)]
pub struct ProfileManager {
    pub(super) workspace_root: PathBuf,
    pub(super) profiles_root: PathBuf,
    pub(super) archive_root: PathBuf,
    pub(super) trash_root: PathBuf,
    pub(super) locks: Arc<AccountLockRegistry>,
    pub(super) leases: Arc<ProfileLeaseRegistry>,
    pub(super) runs: Option<Arc<BrowserRunRegistry>>,
    pub(super) owner_sources: Option<OwnerSources>,
}

impl ProfileManager {
    pub fn new(workspace_root: PathBuf, locks: Arc<AccountLockRegistry>) -> Self {
        let workspace_root = normalize_lexical(&workspace_root);
        let profiles_root = workspace_root.join("profiles");
        let archive_root = workspace_root.join("profiles-archive");
        let trash_root = workspace_root.join("profile-trash");
        Self {
            workspace_root,
            profiles_root,
            archive_root,
            trash_root,
            locks,
            leases: ProfileLeaseRegistry::new(),
            runs: None,
            owner_sources: None,
        }
    }

    /// 接入浏览器启动互斥与运行登记：清理前据此确认目录没有被任何浏览器使用。
    pub fn with_browser_guards(
        mut self,
        leases: Arc<ProfileLeaseRegistry>,
        runs: Arc<BrowserRunRegistry>,
    ) -> Self {
        self.leases = leases;
        self.runs = Some(runs);
        self
    }

    /// 接入其余三类 Profile 的归属列表与占用判断（临时窗口、iCloud、DO）。
    pub fn with_owner_sources(mut self, sources: OwnerSources) -> Self {
        self.owner_sources = Some(sources);
        self
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn leases(&self) -> &Arc<ProfileLeaseRegistry> {
        &self.leases
    }

    /// 是否有已登记的浏览器运行正在使用该目录（覆盖全部四类 Profile）。
    pub(super) fn has_active_run(&self, target: &Path) -> bool {
        let Some(runs) = self.runs.as_ref() else {
            return false;
        };
        let key = path_key(target);
        runs.list().active.iter().any(|run| {
            run.profile_path
                .as_deref()
                .is_some_and(|p| path_key(Path::new(p)) == key)
        })
    }

    /// 占用清理租约。目录正在启动浏览器或已在清理时返回 `RESOURCE_BUSY`。
    pub(super) fn begin_maintenance(&self, target: &Path) -> Result<MaintenanceLease, CoreError> {
        self.leases.try_begin_maintenance(target).ok_or_else(|| {
            CoreError::new(
                codes::RESOURCE_BUSY,
                "该 Profile 正在启动浏览器或已在清理中",
                true,
            )
        })
    }

    /// 移动或删除整个目录前的占用。比清理租约更严：扫描探测开着文件时也不行。
    pub(super) fn begin_removal(&self, target: &Path) -> Result<MaintenanceLease, CoreError> {
        self.leases.try_acquire_for_removal(target).ok_or_else(|| {
            CoreError::new(
                codes::RESOURCE_BUSY,
                "该 Profile 正在清理缓存、扫描或启动浏览器，请稍后重试",
                true,
            )
        })
    }

    /// 目录当前是否被占用（只用于展示；真正的删除前检查在 `assert_available_except`）。
    ///
    /// 探测 Chrome 文件锁会短暂打开 `lockfile` 与 LevelDB 的 `LOCK`。若恰逢 Chrome 正在启动，
    /// 这一下可能让它拿不到锁，所以必须先占住租约；拿不到租约说明正在启动或清理，直接算占用。
    pub(super) fn path_in_use(&self, target: &Path) -> bool {
        self.browser_using(target)
    }

    /// 浏览器是否正在使用或正要使用该目录。顺序不能换：
    /// 1. 先取探测租约——拿不到说明正在启动；拿到后启动方就进不来了；
    /// 2. 再查运行登记——启动方在登记后才释放租约，所以此时要么已登记、要么还没开始；
    /// 3. 最后才打开 Chrome 的锁文件。已登记的运行可能正处于 Chrome 抢锁阶段，不能去碰。
    pub(super) fn browser_using(&self, target: &Path) -> bool {
        let Some(_probe) = self.leases.try_begin_probe(target) else {
            return true;
        };
        self.has_active_run(target) || has_browser_lock(target)
    }

    fn is_account_busy(&self, account_id: &str) -> bool {
        self.locks.is_busy(account_id) || self.locks.is_held(account_id)
    }

    fn direct_profile_path(&self, name: &str) -> Result<PathBuf, CoreError> {
        let raw = name.trim();
        if raw.is_empty()
            || raw == "."
            || raw == ".."
            || raw.contains('/')
            || raw.contains('\\')
            || raw.contains(':')
        {
            return Err(CoreError::validation("Profile 名称不合法"));
        }
        let target = normalize_lexical(&self.profiles_root.join(raw));
        if target.parent().map(path_key) != Some(path_key(&self.profiles_root)) {
            return Err(CoreError::validation("Profile 路径不在允许的目录中"));
        }
        Ok(target)
    }

    fn archive_path(&self, name: &str) -> Result<PathBuf, CoreError> {
        let raw = name.trim();
        if raw.is_empty()
            || raw == "."
            || raw == ".."
            || raw.contains('/')
            || raw.contains('\\')
            || raw.contains(':')
        {
            return Err(CoreError::validation("归档名称不合法"));
        }
        if !assert_real_directory(&self.archive_root)? {
            return Err(CoreError::not_found("归档不存在"));
        }
        let target = normalize_lexical(&self.archive_root.join(raw));
        if target.parent().map(path_key) != Some(path_key(&self.archive_root))
            || !assert_real_directory(&target)?
        {
            return Err(CoreError::not_found("归档不存在或路径不合法"));
        }
        Ok(target)
    }

    fn account_profile_path(&self, profile_dir: &str) -> Result<PathBuf, CoreError> {
        let target = resolve_under(&self.workspace_root, profile_dir);
        if !is_path_inside(&self.profiles_root, &target)
            || target.parent().map(path_key) != Some(path_key(&self.profiles_root))
        {
            return Err(CoreError::validation(
                "账号 Profile 路径不在 profiles 直接子目录中",
            ));
        }
        Ok(target)
    }

    fn assert_root_boundaries(&self) -> Result<(), CoreError> {
        let workspace_exists = assert_real_directory(&self.workspace_root)?;
        let canonical_workspace =
            if workspace_exists {
                Some(fs::canonicalize(&self.workspace_root).map_err(|e| {
                    CoreError::internal(format!("解析工作区根目录真实路径失败：{e}"))
                })?)
            } else {
                None
            };
        for root in [&self.profiles_root, &self.archive_root, &self.trash_root] {
            if assert_real_directory(root)? {
                if let Some(ref ws_canon) = canonical_workspace {
                    let root_canon = fs::canonicalize(root).map_err(|e| {
                        CoreError::internal(format!("解析 Profile 管理根目录真实路径失败：{e}"))
                    })?;
                    if !is_path_inside(ws_canon, &root_canon) {
                        return Err(CoreError::validation(
                            "Profile 管理目录越过工作区真实边界，已拒绝操作",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn assert_available(&self, target: &Path, account_ids: &[String]) -> Result<(), CoreError> {
        self.assert_available_except(target, account_ids, None)
    }

    fn assert_available_except(
        &self,
        target: &Path,
        account_ids: &[String],
        held_by_caller: Option<&str>,
    ) -> Result<(), CoreError> {
        if account_ids
            .iter()
            .any(|id| held_by_caller != Some(id.as_str()) && self.is_account_busy(id))
        {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该账号正在使用中，请先关闭窗口或等待任务结束",
                true,
            ));
        }
        if self.browser_using(target) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                "浏览器仍在占用该 Profile，请先关闭相关窗口",
                true,
            ));
        }
        Ok(())
    }

    fn account_map(
        &self,
        accounts: &[ProfileAccountRef],
    ) -> (HashMap<String, Vec<LinkedRef>>, bool) {
        let mut by_path: HashMap<String, Vec<LinkedRef>> = HashMap::new();
        let mut protect_all = false;
        let profiles_key = path_key(&self.profiles_root);

        for acc in accounts {
            let configured = resolve_under(&self.workspace_root, &acc.profile_dir);
            if path_key(&configured) == profiles_key {
                protect_all = true;
                continue;
            }
            if !is_path_inside(&self.profiles_root, &configured) {
                continue;
            }
            let Ok(rel) = configured.strip_prefix(&self.profiles_root) else {
                continue;
            };
            let Some(first) = rel.components().next() else {
                continue;
            };
            let top_name = first.as_os_str().to_string_lossy().to_string();
            let Ok(top_path) = self.direct_profile_path(&top_name) else {
                continue;
            };
            let key = path_key(&top_path);
            let non_standard = path_key(&configured) != key;
            by_path.entry(key).or_default().push(LinkedRef {
                account: acc.clone(),
                non_standard,
            });
        }
        (by_path, protect_all)
    }

    pub fn scan(&self, accounts: &[ProfileAccountRef]) -> Result<ProfileScanResultDto, CoreError> {
        self.assert_root_boundaries()?;
        let (linked_by_path, protect_all) = self.account_map(accounts);
        let mut profiles = Vec::new();

        if self.profiles_root.exists() {
            if let Ok(entries) = fs::read_dir(&self.profiles_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !matches!(assert_real_directory(&path), Ok(true)) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let Ok(full) = self.direct_profile_path(&name) else {
                        continue;
                    };
                    let linked_refs: Vec<LinkedRef> = if protect_all {
                        accounts
                            .iter()
                            .map(|a| LinkedRef {
                                account: a.clone(),
                                non_standard: true,
                            })
                            .collect()
                    } else {
                        linked_by_path
                            .get(&path_key(&full))
                            .cloned()
                            .unwrap_or_default()
                    };
                    let stats = stat_profile(&full);
                    let busy = linked_refs
                        .iter()
                        .any(|r| self.is_account_busy(&r.account.id))
                        || self.path_in_use(&full);
                    profiles.push(ProfileInfoDto {
                        kind: ProfileKind::Chatgpt.as_str().into(),
                        name,
                        archived: None,
                        linked: !linked_refs.is_empty(),
                        account_ids: linked_refs.iter().map(|r| r.account.id.clone()).collect(),
                        account_labels: linked_refs
                            .iter()
                            .map(|r| r.account.label.clone())
                            .collect(),
                        non_standard_reference: linked_refs.iter().any(|r| r.non_standard),
                        busy,
                        bytes: stats.bytes as f64,
                        files: stats.files,
                        cache_bytes: stats.cache_bytes as f64,
                        cache_files: stats.cache_files,
                    });
                }
            }
        }
        profiles.sort_by(|a, b| {
            b.bytes
                .total_cmp(&a.bytes)
                .then_with(|| a.name.cmp(&b.name))
        });

        let mut archives = Vec::new();
        if assert_real_directory(&self.archive_root)? {
            if let Ok(entries) = fs::read_dir(&self.archive_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !matches!(assert_real_directory(&path), Ok(true)) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let Ok(target) = self.archive_path(&name) else {
                        continue;
                    };
                    let stats = stat_profile(&target);
                    archives.push(ProfileInfoDto {
                        kind: ProfileKind::Chatgpt.as_str().into(),
                        name,
                        archived: Some(true),
                        linked: false,
                        account_ids: Vec::new(),
                        account_labels: Vec::new(),
                        non_standard_reference: false,
                        busy: has_browser_lock(&target),
                        bytes: stats.bytes as f64,
                        files: stats.files,
                        cache_bytes: stats.cache_bytes as f64,
                        cache_files: stats.cache_files,
                    });
                }
            }
        }
        archives.sort_by(|a, b| {
            b.bytes
                .total_cmp(&a.bytes)
                .then_with(|| a.name.cmp(&b.name))
        });

        let (trash_bytes, _) = stat_tree(&self.trash_root);
        let trash_count = if self.trash_root.exists() {
            fs::read_dir(&self.trash_root)
                .ok()
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|e| matches!(assert_real_directory(&e.path()), Ok(true)))
                        .count() as u32
                })
                .unwrap_or(0)
        } else {
            0
        };

        let orphans: Vec<ProfileInfoDto> = profiles.iter().filter(|p| !p.linked).cloned().collect();
        let sum_bytes = |list: &[ProfileInfoDto]| -> f64 { list.iter().map(|p| p.bytes).sum() };
        let sum_cache =
            |list: &[ProfileInfoDto]| -> f64 { list.iter().map(|p| p.cache_bytes).sum() };

        let totals = ProfileTotalsDto {
            profiles: profiles.len() as u32,
            linked: profiles.len().saturating_sub(orphans.len()) as u32,
            orphans: orphans.len() as u32,
            bytes: sum_bytes(&profiles),
            cache_bytes: sum_cache(&profiles),
            orphan_bytes: sum_bytes(&orphans),
            archive_count: archives.len() as u32,
            archive_bytes: sum_bytes(&archives),
            trash_count,
            trash_bytes: trash_bytes as f64,
        };

        Ok(ProfileScanResultDto {
            profiles,
            orphans,
            archives,
            totals,
            kinds: Vec::new(),
            backups: None,
        })
    }

    pub async fn scan_async(
        self: &Arc<Self>,
        accounts: Vec<ProfileAccountRef>,
    ) -> Result<ProfileScanResultDto, CoreError> {
        let mgr = Arc::clone(self);
        tokio::task::spawn_blocking(move || mgr.scan(&accounts))
            .await
            .map_err(|e| CoreError::internal(format!("Profile 扫描任务异常：{e}")))?
    }

    pub fn inspect_account_cache(
        &self,
        account: &ProfileAccountRef,
        skip_account_busy_check: bool,
    ) -> Result<CacheInspectReport, CoreError> {
        self.assert_root_boundaries()?;
        let target = self.account_profile_path(&account.profile_dir)?;
        if !assert_real_directory(&target)? {
            return Ok(CacheInspectReport {
                missing: true,
                cache_bytes: 0,
                cache_files: 0,
            });
        }
        let ids = if skip_account_busy_check {
            Vec::new()
        } else {
            vec![account.id.clone()]
        };
        self.assert_available(&target, &ids)?;

        let mut report = CacheInspectReport {
            missing: false,
            cache_bytes: 0,
            cache_files: 0,
        };
        for parts in CACHE_PATHS {
            let cache_path = join_parts(&target, parts);
            assert_cache_path_is_local(&target, &cache_path)?;
            if !cache_path.exists() {
                continue;
            }
            let (bytes, files) = stat_tree(&cache_path);
            report.cache_bytes += bytes;
            report.cache_files += files;
        }
        Ok(report)
    }

    pub fn clean_account_cache(
        &self,
        account: &ProfileAccountRef,
        skip_account_busy_check: bool,
    ) -> Result<CacheCleanReport, CoreError> {
        self.assert_root_boundaries()?;
        let target = self.account_profile_path(&account.profile_dir)?;
        if !assert_real_directory(&target)? {
            return Ok(CacheCleanReport {
                missing: true,
                ..Default::default()
            });
        }
        let ids = if skip_account_busy_check {
            Vec::new()
        } else {
            vec![account.id.clone()]
        };
        self.clean_cache_at(&target, &ids)
    }

    /// 删除白名单内的缓存目录。
    ///
    /// 先占用清理租约再检查占用：浏览器启动方在建目录前占用同一租约，
    /// 所以这里要么拿不到租约，要么能在运行登记或 Chrome 锁文件上看到占用。
    pub(super) fn clean_cache_at(
        &self,
        target: &Path,
        account_ids: &[String],
    ) -> Result<CacheCleanReport, CoreError> {
        if !assert_real_directory(target)? {
            return Ok(CacheCleanReport {
                missing: true,
                ..Default::default()
            });
        }
        let _lease = self.begin_maintenance(target)?;
        self.assert_available(target, account_ids)?;

        let mut report = CacheCleanReport::default();
        for parts in CACHE_PATHS {
            let cache_path = join_parts(target, parts);
            assert_cache_path_is_local(target, &cache_path)?;
            if !cache_path.exists() {
                continue;
            }
            let (bytes, files) = stat_tree(&cache_path);
            let meta = fs::symlink_metadata(&cache_path)
                .map_err(|e| CoreError::internal(format!("读取缓存目录元信息失败：{e}")))?;
            if is_reparse_or_symlink(&meta) {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "缓存路径包含符号链接或目录联接，为避免误删外部文件已跳过",
                    false,
                ));
            }
            remove_path_with_retry(&cache_path, meta.is_dir())?;
            report.freed_bytes += bytes;
            report.freed_files += files;
            report.removed.push(parts.join("/"));
        }
        Ok(report)
    }

    pub fn clean_caches(
        &self,
        accounts: &[ProfileAccountRef],
        scope: &str,
        name: Option<&str>,
    ) -> Result<ProfileCleanResultDto, CoreError> {
        self.assert_root_boundaries()?;
        let normalized_scope = match scope {
            "linked" | "orphan" => scope,
            _ => "all",
        };
        let (linked_by_path, protect_all) = self.account_map(accounts);
        let mut targets: Vec<(String, PathBuf, Vec<String>)> = Vec::new();

        if let Some(target_name) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let target = self.direct_profile_path(target_name)?;
            if !assert_real_directory(&target)? {
                return Err(CoreError::not_found("Profile 不存在"));
            }
            let ids = if protect_all {
                accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                linked_by_path
                    .get(&path_key(&target))
                    .map(|list| list.iter().map(|r| r.account.id.clone()).collect())
                    .unwrap_or_default()
            };
            targets.push((target_name.to_string(), target, ids));
        } else if self.profiles_root.exists() {
            if let Ok(entries) = fs::read_dir(&self.profiles_root) {
                for entry in entries.flatten() {
                    if !matches!(assert_real_directory(&entry.path()), Ok(true)) {
                        continue;
                    }
                    let entry_name = entry.file_name().to_string_lossy().to_string();
                    let Ok(target) = self.direct_profile_path(&entry_name) else {
                        continue;
                    };
                    let ids: Vec<String> = if protect_all {
                        accounts.iter().map(|a| a.id.clone()).collect()
                    } else {
                        linked_by_path
                            .get(&path_key(&target))
                            .map(|list| list.iter().map(|r| r.account.id.clone()).collect())
                            .unwrap_or_default()
                    };
                    let linked = !ids.is_empty();
                    if normalized_scope == "linked" && !linked {
                        continue;
                    }
                    if normalized_scope == "orphan" && linked {
                        continue;
                    }
                    targets.push((entry_name, target, ids));
                }
            }
        }

        let mut profiles_cleaned = 0u32;
        let mut freed_bytes = 0u64;
        let mut freed_files = 0u32;
        let mut skipped = Vec::new();

        let single = name.map(str::trim).is_some_and(|s| !s.is_empty());
        for (item_name, target, ids) in targets {
            match self.clean_cache_at(&target, &ids) {
                Ok(cleaned) => {
                    profiles_cleaned += 1;
                    freed_bytes += cleaned.freed_bytes;
                    freed_files += cleaned.freed_files;
                }
                // 占用中的跳过；批量清理时其它错误也只跳过该项，不让一个目录拖垮整批。
                Err(err)
                    if !single
                        || matches!(err.code, codes::RESOURCE_BUSY | codes::PROFILE_IN_USE) =>
                {
                    skipped.push(ProfileCleanSkippedDto {
                        kind: ProfileKind::Chatgpt.as_str().into(),
                        name: item_name,
                        whole_kind: false,
                        reason: err.message,
                    });
                }
                Err(err) => return Err(err),
            }
        }

        Ok(ProfileCleanResultDto {
            profiles_cleaned,
            freed_bytes: freed_bytes as f64,
            freed_files,
            skipped,
            scope: normalized_scope.to_string(),
            kind: Some(ProfileKind::Chatgpt.as_str().into()),
            name: name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        })
    }

    fn find_orphan(
        &self,
        name: &str,
        accounts: &[ProfileAccountRef],
    ) -> Result<PathBuf, CoreError> {
        let target = self.direct_profile_path(name)?;
        let (linked_by_path, protect_all) = self.account_map(accounts);
        if protect_all || linked_by_path.contains_key(&path_key(&target)) {
            return Err(CoreError::new(
                codes::CONFLICT,
                "该 Profile 仍被账号引用，不能按孤儿目录处理",
                false,
            ));
        }
        if !assert_real_directory(&target)? {
            return Err(CoreError::not_found("Profile 不存在"));
        }
        Ok(target)
    }

    fn move_to_archive(
        &self,
        target: &Path,
        account_id: Option<&str>,
        reason: &str,
        held_by_caller: Option<&str>,
    ) -> Result<(String, String, PathBuf), CoreError> {
        self.assert_root_boundaries()?;
        if !assert_real_directory(target)? {
            return Err(CoreError::not_found("Profile 不存在"));
        }
        let ids: Vec<String> = account_id
            .map(|id| vec![id.to_string()])
            .unwrap_or_default();
        // 移动整个目录前占住它：同一目录正在清理缓存时，Windows 上移动会因句柄未关而失败。
        let _lease = self.begin_removal(target)?;
        self.assert_available_except(target, &ids, held_by_caller)?;
        fs::create_dir_all(&self.archive_root)
            .map_err(|e| CoreError::internal(format!("创建归档根目录失败：{e}")))?;
        self.assert_root_boundaries()?;

        let target_name = target
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "profile".into());
        let base = format!("{}__{}", safe_name(&target_name), timestamp_slug());
        let destination = unique_destination(&self.archive_root, &base);
        rename_with_retry(target, &destination)?;

        let original_rel = relative_slash(&self.workspace_root, target);
        let manifest = json!({
            "originalProfile": original_rel,
            "accountId": account_id,
            "archivedAt": crate::storage::repository::now_iso(),
            "reason": reason,
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| CoreError::internal(format!("序列化归档清单失败：{e}")))?;
        if let Err(err) = write_safe_archive_manifest(&destination, &manifest_bytes) {
            if !target.exists() && destination.exists() {
                let _ = rename_with_retry(&destination, target);
            }
            return Err(err);
        }

        let dest_name = destination
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or(base);
        let dest_rel = relative_slash(&self.workspace_root, &destination);
        Ok((dest_name, dest_rel, destination))
    }

    pub fn archive_orphan(
        &self,
        name: &str,
        accounts: &[ProfileAccountRef],
    ) -> Result<JsonValue, CoreError> {
        self.assert_root_boundaries()?;
        let target = self.find_orphan(name, accounts)?;
        let (dest_name, dest_rel, _) =
            self.move_to_archive(&target, None, "orphan-cleanup", None)?;
        json_to_dto(json!({
            "archived": true,
            "name": dest_name,
            "path": dest_rel,
        }))
    }

    pub fn restore_archive(
        &self,
        name: &str,
        accounts: &[ProfileAccountRef],
    ) -> Result<JsonValue, CoreError> {
        self.assert_root_boundaries()?;
        let target = self.archive_path(name)?;
        self.assert_available(&target, &[])?;

        let manifest_path = target.join(".keeper-archive.json");
        if !manifest_path.exists() {
            return Err(CoreError::validation(
                "归档清单缺失，无法确定原目录，不能还原",
            ));
        }
        let manifest_meta = fs::symlink_metadata(&manifest_path)
            .map_err(|e| CoreError::internal(format!("读取归档清单失败：{e}")))?;
        if is_reparse_or_symlink(&manifest_meta) || !manifest_meta.is_file() {
            return Err(CoreError::validation("归档清单路径不安全"));
        }
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|e| CoreError::internal(format!("读取归档清单失败：{e}")))?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| CoreError::validation(format!("归档清单格式无效：{e}")))?;
        let original_profile = parsed
            .get("originalProfile")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CoreError::validation("归档清单缺少原目录信息"))?;

        let destination = self.account_profile_path(original_profile)?;
        let (by_path, protect_all) = self.account_map(accounts);
        let linked_refs: Vec<LinkedRef> = if protect_all {
            accounts
                .iter()
                .map(|a| LinkedRef {
                    account: a.clone(),
                    non_standard: true,
                })
                .collect()
        } else {
            by_path
                .get(&path_key(&destination))
                .cloned()
                .unwrap_or_default()
        };
        let linked_ids: Vec<String> = linked_refs.iter().map(|r| r.account.id.clone()).collect();
        self.assert_available(&destination, &linked_ids)?;

        if destination.exists() {
            return Err(CoreError::new(
                codes::CONFLICT,
                "同名 Profile 已存在，无法还原，请先处理现有目录",
                false,
            ));
        }
        fs::create_dir_all(&self.profiles_root)
            .map_err(|e| CoreError::internal(format!("创建 profiles 根目录失败：{e}")))?;
        self.assert_root_boundaries()?;

        rename_with_retry(&target, &destination)?;
        let _ = fs::remove_file(destination.join(".keeper-archive.json"));

        let restored_name = destination
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let account_labels: Vec<String> = linked_refs
            .iter()
            .map(|r| r.account.label.clone())
            .collect();
        json_to_dto(json!({
            "restored": true,
            "name": restored_name,
            "accountIds": linked_ids,
            "accountLabels": account_labels,
        }))
    }

    pub(super) fn purge_at(
        &self,
        target: &Path,
        account_id: Option<&str>,
    ) -> Result<JsonValue, CoreError> {
        self.assert_root_boundaries()?;
        if !target.exists() {
            return json_to_dto(json!({
                "deleted": false,
                "missing": true,
                "bytes": 0,
            }));
        }
        assert_real_directory(target)?;
        let ids: Vec<String> = account_id
            .map(|id| vec![id.to_string()])
            .unwrap_or_default();
        self.assert_available(target, &ids)?;

        let (bytes, files) = stat_tree(target);
        fs::create_dir_all(&self.trash_root)
            .map_err(|e| CoreError::internal(format!("创建回收暂存目录失败：{e}")))?;
        self.assert_root_boundaries()?;
        let base_name = target
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "profile".into());
        let staged = unique_destination(
            &self.trash_root,
            &format!("{}__{}", safe_name(&base_name), timestamp_slug()),
        );
        rename_with_retry(target, &staged)?;

        if !is_path_inside(&self.trash_root, &staged) {
            return Err(CoreError::validation("临时删除路径不安全"));
        }
        if let Err(err) = remove_path_with_retry(&staged, true) {
            if !target.exists() && staged.exists() {
                let _ = rename_with_retry(&staged, target);
            }
            return Err(err);
        }

        json_to_dto(json!({
            "deleted": true,
            "missing": false,
            "bytes": bytes,
            "files": files,
        }))
    }

    pub fn purge_orphan(
        &self,
        name: &str,
        accounts: &[ProfileAccountRef],
    ) -> Result<JsonValue, CoreError> {
        self.assert_root_boundaries()?;
        let target = self.find_orphan(name, accounts)?;
        let _lease = self.begin_removal(&target)?;
        self.purge_at(&target, None)
    }

    pub fn purge_archive(&self, name: &str) -> Result<JsonValue, CoreError> {
        self.assert_root_boundaries()?;
        let target = self.archive_path(name)?;
        let _lease = self.begin_removal(&target)?;
        self.purge_at(&target, None)
    }

    /// `[F2]` 账号删除与磁盘 Profile 清理的同盘事务式编排（`detach` / `archive` / `purge`）。
    ///
    /// - `detach`：校验账号未占用后直接提交删除，不触碰文件系统；
    /// - `archive`：先移入 `profiles-archive/`，若数据库提交失败则清理清单并移回原位；
    /// - `purge`：先移入 `profile-trash/`，数据库提交失败移回原位；提交成功后再递归删除（删除受阻时恢复成可见孤儿目录并返回 warning）。
    pub fn remove_account_with_profile<F>(
        &self,
        account: &ProfileAccountRef,
        action: &str,
        accounts: &[ProfileAccountRef],
        commit_removal: F,
    ) -> Result<JsonValue, CoreError>
    where
        F: FnOnce() -> Result<(), CoreError>,
    {
        self.remove_account_with_profile_inner(account, action, accounts, false, commit_removal)
    }

    /// 由已持有该账号排他锁的调用方（`KeeperCore::remove_account_with_action`）调用。
    /// 锁由调用方覆盖整个文件系统操作与数据库提交/回滚周期，此处跳过当前账号自身的锁占用判定，
    /// 仍严格执行共享 Profile 校验、其他关联账号占用检查、浏览器锁文件检查与目录边界校验。
    pub fn remove_account_with_profile_holding_lock<F>(
        &self,
        account: &ProfileAccountRef,
        action: &str,
        accounts: &[ProfileAccountRef],
        commit_removal: F,
    ) -> Result<JsonValue, CoreError>
    where
        F: FnOnce() -> Result<(), CoreError>,
    {
        self.remove_account_with_profile_inner(account, action, accounts, true, commit_removal)
    }

    fn remove_account_with_profile_inner<F>(
        &self,
        account: &ProfileAccountRef,
        action: &str,
        accounts: &[ProfileAccountRef],
        caller_holds_account_lock: bool,
        commit_removal: F,
    ) -> Result<JsonValue, CoreError>
    where
        F: FnOnce() -> Result<(), CoreError>,
    {
        if !matches!(action, "detach" | "archive" | "purge") {
            return Err(CoreError::validation("未知的 Profile 处理方式"));
        }

        let held_by_caller = caller_holds_account_lock.then_some(account.id.as_str());
        if !caller_holds_account_lock && self.is_account_busy(&account.id) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该账号正在使用中，请先关闭窗口或等待任务结束",
                true,
            ));
        }

        if action == "detach" {
            commit_removal()?;
            return json_to_dto(json!({
                "action": action,
                "retained": true,
            }));
        }

        self.assert_root_boundaries()?;
        let target = self.account_profile_path(&account.profile_dir)?;
        let (linked_by_path, protect_all) = self.account_map(accounts);
        let linked_refs: Vec<LinkedRef> = if protect_all {
            accounts
                .iter()
                .map(|a| LinkedRef {
                    account: a.clone(),
                    non_standard: true,
                })
                .collect()
        } else {
            linked_by_path
                .get(&path_key(&target))
                .cloned()
                .unwrap_or_default()
        };
        let has_other_ref = linked_refs.iter().any(|r| r.account.id != account.id);
        if protect_all || has_other_ref {
            return Err(CoreError::new(
                codes::CONFLICT,
                "该 Profile 仍被其他账号引用，只能选择“仅移除账号”",
                false,
            ));
        }

        if !target.exists() {
            commit_removal()?;
            return json_to_dto(json!({
                "action": action,
                "missing": true,
            }));
        }

        assert_real_directory(&target)?;
        let ids: Vec<String> = linked_refs
            .iter()
            .map(|r| r.account.id.clone())
            .chain(std::iter::once(account.id.clone()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        self.assert_available_except(&target, &ids, held_by_caller)?;

        if action == "archive" {
            let (dest_name, dest_rel, destination) =
                self.move_to_archive(&target, Some(&account.id), "account-delete", held_by_caller)?;
            if let Err(err) = commit_removal() {
                let _ = fs::remove_file(destination.join(".keeper-archive.json"));
                if !target.exists() && destination.exists() {
                    let _ = rename_with_retry(&destination, &target);
                }
                return Err(err);
            }
            return json_to_dto(json!({
                "action": action,
                "archived": true,
                "name": dest_name,
                "path": dest_rel,
            }));
        }

        // action == "purge"
        let _lease = self.begin_removal(&target)?;
        let (bytes, files) = stat_tree(&target);
        fs::create_dir_all(&self.trash_root)
            .map_err(|e| CoreError::internal(format!("创建回收暂存目录失败：{e}")))?;
        self.assert_root_boundaries()?;
        let base_name = target
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "profile".into());
        let staged = unique_destination(
            &self.trash_root,
            &format!("{}__{}", safe_name(&base_name), timestamp_slug()),
        );
        rename_with_retry(&target, &staged)?;

        if let Err(err) = commit_removal() {
            if !target.exists() && staged.exists() {
                let _ = rename_with_retry(&staged, &target);
            }
            return Err(err);
        }

        if !is_path_inside(&self.trash_root, &staged) {
            return Err(CoreError::validation("临时删除路径不安全"));
        }
        match remove_path_with_retry(&staged, true) {
            Ok(()) => json_to_dto(json!({
                "action": action,
                "deleted": true,
                "bytes": bytes,
                "files": files,
            })),
            Err(err) => {
                if !target.exists() && staged.exists() {
                    let _ = rename_with_retry(&staged, &target);
                }
                json_to_dto(json!({
                    "action": action,
                    "deleted": false,
                    "bytes": 0,
                    "warning": format!("账号已移除，但 Profile 最终删除失败：{}", err.message),
                }))
            }
        }
    }
}

#[derive(Debug, Clone)]
struct LinkedRef {
    account: ProfileAccountRef,
    non_standard: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ProfileStats {
    pub(crate) bytes: u64,
    pub(crate) files: u32,
    pub(crate) cache_bytes: u64,
    pub(crate) cache_files: u32,
}

pub(crate) fn stat_tree(root: &Path) -> (u64, u32) {
    if !root.exists() {
        return (0, 0);
    }
    let mut bytes = 0u64;
    let mut files = 0u32;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if is_reparse_or_symlink(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                files = files.saturating_add(1);
            }
        }
    }
    (bytes, files)
}

pub(crate) fn stat_profile(root: &Path) -> ProfileStats {
    let mut out = ProfileStats::default();
    if !root.exists() {
        return out;
    }
    let mut stack = vec![(root.to_path_buf(), Vec::<String>::new(), false)];
    while let Some((dir, parts, in_cache)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let full = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if is_reparse_or_symlink(&meta) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let mut next_parts = parts.clone();
            next_parts.push(name);
            let next_in_cache = in_cache || is_cache_path(&next_parts);
            if meta.is_dir() {
                stack.push((full, next_parts, next_in_cache));
            } else if meta.is_file() {
                let size = meta.len();
                out.bytes = out.bytes.saturating_add(size);
                out.files = out.files.saturating_add(1);
                if next_in_cache {
                    out.cache_bytes = out.cache_bytes.saturating_add(size);
                    out.cache_files = out.cache_files.saturating_add(1);
                }
            }
        }
    }
    out
}

fn is_cache_path(parts: &[String]) -> bool {
    CACHE_PATHS.iter().any(|prefix| {
        parts.len() >= prefix.len()
            && prefix.iter().enumerate().all(|(idx, expected)| {
                if cfg!(windows) {
                    parts[idx].eq_ignore_ascii_case(expected)
                } else {
                    parts[idx] == *expected
                }
            })
    })
}

/// Chrome 是否正在使用该 user-data-dir。
///
/// Windows 上 Chrome 以独占方式打开根目录的 `lockfile`，只看文件名会把正常退出后残留的
/// 空文件误判为占用，而 macOS/Linux 的 `Singleton*` 文件在 Windows 上根本不存在。
/// 因此统一按真实的文件锁探测（与导入 Chrome Profile 时同一套逻辑）。
pub(crate) fn has_browser_lock(target: &Path) -> bool {
    detect_chrome_lock(target, &["Default".to_string()]).is_some()
}

pub(crate) fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub(crate) fn assert_real_directory(target: &Path) -> Result<bool, CoreError> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if !meta.is_dir() || is_reparse_or_symlink(&meta) {
                return Err(CoreError::validation("目标不是可管理的 Profile 目录"));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::internal(format!("检查 Profile 目录失败：{err}"))),
    }
}

fn write_safe_archive_manifest(destination: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    use std::io::Write;

    let manifest_path = destination.join(".keeper-archive.json");
    if let Ok(existing) = fs::symlink_metadata(&manifest_path) {
        if is_reparse_or_symlink(&existing) || !existing.is_file() {
            return Err(CoreError::validation(
                "归档目录内存在不安全的 .keeper-archive.json 链接或目录，已中止归档",
            ));
        }
    }

    let tmp_path = destination.join(format!(
        ".keeper-archive.tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| CoreError::internal(format!("创建归档清单临时文件失败：{e}")))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::internal(format!("写入归档清单失败：{err}")));
    }
    drop(file);

    if let Ok(existing) = fs::symlink_metadata(&manifest_path) {
        if is_reparse_or_symlink(&existing) || !existing.is_file() {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::validation(
                "归档目录内存在不安全的 .keeper-archive.json 链接或目录，已中止归档",
            ));
        }
        if let Err(err) = fs::remove_file(&manifest_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::internal(format!("替换既有归档清单失败：{err}")));
        }
    }
    if let Err(err) = fs::rename(&tmp_path, &manifest_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::internal(format!("提交归档清单失败：{err}")));
    }
    Ok(())
}

pub(crate) fn assert_cache_path_is_local(
    profile_path: &Path,
    cache_path: &Path,
) -> Result<(), CoreError> {
    let Ok(rel) = cache_path.strip_prefix(profile_path) else {
        return Err(CoreError::validation("缓存路径越过 Profile 边界"));
    };
    if rel.as_os_str().is_empty() {
        return Err(CoreError::validation("缓存路径越过 Profile 边界"));
    }
    let mut current = profile_path.to_path_buf();
    for comp in rel.components() {
        current.push(comp);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "缓存路径包含符号链接或目录联接，为避免误删外部文件已跳过",
                        false,
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(CoreError::internal(format!("检查缓存路径失败：{err}"))),
        }
    }
    Ok(())
}

pub(crate) fn join_parts(base: &Path, parts: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for p in parts {
        out.push(p);
    }
    out
}

fn resolve_under(root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        normalize_lexical(p)
    } else {
        normalize_lexical(&root.join(p))
    }
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn path_key(path: &Path) -> String {
    let s = normalize_lexical(path).to_string_lossy().to_string();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

pub(crate) fn is_path_inside(parent: &Path, target: &Path) -> bool {
    let p_norm = normalize_lexical(parent);
    let t_norm = normalize_lexical(target);
    if cfg!(windows) {
        let p_key = path_key(&p_norm);
        let t_key = path_key(&t_norm);
        if t_key == p_key {
            return false;
        }
        let prefix = if p_key.ends_with('\\') {
            p_key
        } else {
            format!("{p_key}\\")
        };
        t_key.starts_with(&prefix)
    } else {
        t_norm != p_norm && t_norm.starts_with(&p_norm)
    }
}

fn safe_name(value: &str) -> String {
    let mapped: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    if trimmed.is_empty() {
        "profile".into()
    } else {
        trimmed.to_string()
    }
}

fn timestamp_slug() -> String {
    let now = OffsetDateTime::now_utc();
    let iso = now
        .format(&Rfc3339)
        .unwrap_or_else(|_| "19700101T000000Z".into());
    // 2026-12-08T10:20:30.123456789Z -> 20261208T102030Z
    let trimmed = iso
        .split('.')
        .next()
        .map(|head| format!("{head}Z"))
        .unwrap_or(iso);
    trimmed.replace(['-', ':'], "")
}

fn unique_destination(root: &Path, base: &str) -> PathBuf {
    let mut candidate = root.join(base);
    let mut n = 2u32;
    while candidate.exists() {
        candidate = root.join(format!("{base}_{n}"));
        n += 1;
    }
    candidate
}

fn relative_slash(base: &Path, target: &Path) -> String {
    target
        .strip_prefix(base)
        .unwrap_or(target)
        .to_string_lossy()
        .replace('\\', "/")
}

fn rename_with_retry(from: &Path, to: &Path) -> Result<(), CoreError> {
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(80 * (attempt + 1) as u64));
                }
            }
        }
    }
    let err = last_err.unwrap();
    Err(CoreError::internal(format!(
        "移动 Profile 目录失败（{} -> {}）：{err}",
        from.display(),
        to.display()
    )))
}

pub(crate) fn remove_path_with_retry(path: &Path, is_dir: bool) -> Result<(), CoreError> {
    let mut last_err = None;
    for attempt in 0..3 {
        let res = if is_dir {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(CoreError::internal(format!(
        "删除路径失败（{}）：{}",
        path.display(),
        last_err.unwrap()
    )))
}

fn json_to_dto(value: serde_json::Value) -> Result<JsonValue, CoreError> {
    serde_json::from_value(value).map_err(|e| CoreError::internal(format!("转换结果失败：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let p =
                std::env::temp_dir().join(format!("keeper-pm-test-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_acc(id: &str) -> ProfileAccountRef {
        ProfileAccountRef {
            id: id.into(),
            label: format!("{id}@example.com"),
            profile_dir: format!("profiles/{id}"),
        }
    }

    #[test]
    fn scan_clean_archive_restore_and_purge_roundtrip() {
        let dir = TestDir::new();
        let locks = Arc::new(AccountLockRegistry::new());
        let pm = ProfileManager::new(dir.path().to_path_buf(), locks);

        let acc = make_acc("acc_1");
        let acc_dir = dir.path().join("profiles/acc_1");
        let cache_file = acc_dir.join("Default/Cache/chunk_0");
        let keep_file = acc_dir.join("Default/Cookies");
        fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        fs::write(&cache_file, vec![b'a'; 2048]).unwrap();
        fs::write(&keep_file, vec![b'b'; 512]).unwrap();

        let orphan_dir = dir.path().join("profiles/orphan_old");
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::write(orphan_dir.join("data.bin"), vec![b'c'; 1024]).unwrap();

        let scanned = pm.scan(std::slice::from_ref(&acc)).unwrap();
        assert_eq!(scanned.totals.profiles, 2);
        assert_eq!(scanned.totals.linked, 1);
        assert_eq!(scanned.totals.orphans, 1);
        assert_eq!(scanned.totals.cache_bytes, 2048.0);

        // 清理缓存仅删缓存，保留 Cookies
        let cleaned = pm
            .clean_caches(std::slice::from_ref(&acc), "linked", None)
            .unwrap();
        assert_eq!(cleaned.profiles_cleaned, 1);
        assert_eq!(cleaned.freed_bytes, 2048.0);
        assert!(!cache_file.exists());
        assert!(keep_file.exists());

        // 归档孤儿并还原
        let archived = pm
            .archive_orphan("orphan_old", std::slice::from_ref(&acc))
            .unwrap();
        let archived_name = match &archived {
            JsonValue::Object(m) => match m.get("name") {
                Some(JsonValue::String(s)) => s.clone(),
                _ => panic!("expected archive name"),
            },
            _ => panic!("expected object"),
        };
        assert!(!orphan_dir.exists());
        assert_eq!(
            pm.scan(std::slice::from_ref(&acc))
                .unwrap()
                .totals
                .archive_count,
            1
        );

        let _ = pm
            .restore_archive(&archived_name, std::slice::from_ref(&acc))
            .unwrap();
        assert!(orphan_dir.exists());

        // 彻底删除孤儿
        let _ = pm
            .purge_orphan("orphan_old", std::slice::from_ref(&acc))
            .unwrap();
        assert!(!orphan_dir.exists());
    }

    #[test]
    fn remove_account_with_profile_supports_detach_archive_purge_and_rollback() {
        let dir = TestDir::new();
        let locks = Arc::new(AccountLockRegistry::new());
        let pm = ProfileManager::new(dir.path().to_path_buf(), locks);

        // 1. archive 遇到提交失败时必须回滚目录且移除清单
        let acc1 = make_acc("acc_rb");
        let p1 = dir.path().join("profiles/acc_rb");
        fs::create_dir_all(&p1).unwrap();
        fs::write(p1.join("prefs"), b"ok").unwrap();
        let err = pm
            .remove_account_with_profile(&acc1, "archive", std::slice::from_ref(&acc1), || {
                Err(CoreError::internal("db failure"))
            })
            .unwrap_err();
        assert!(err.message.contains("db failure"));
        assert!(p1.exists(), "提交失败后 Profile 必须回滚到原位");
        assert!(!p1.join(".keeper-archive.json").exists());

        // 2. purge 成功时删除目录
        let _ = pm
            .remove_account_with_profile(&acc1, "purge", std::slice::from_ref(&acc1), || Ok(()))
            .unwrap();
        assert!(!p1.exists());

        // 3. 共享 Profile 拒绝 archive/purge，允许 detach
        let a = ProfileAccountRef {
            id: "a".into(),
            label: "a".into(),
            profile_dir: "profiles/shared".into(),
        };
        let b = ProfileAccountRef {
            id: "b".into(),
            label: "b".into(),
            profile_dir: "profiles/shared".into(),
        };
        let shared = dir.path().join("profiles/shared");
        fs::create_dir_all(&shared).unwrap();
        let all = vec![a.clone(), b];
        let conflict = pm
            .remove_account_with_profile(&a, "purge", &all, || Ok(()))
            .unwrap_err();
        assert_eq!(conflict.code, codes::CONFLICT);
        assert!(shared.exists());

        let _ = pm
            .remove_account_with_profile(&a, "detach", &all, || Ok(()))
            .unwrap();
        assert!(shared.exists());
    }

    /// Windows 上 Chrome 独占打开 `lockfile`；正常退出后留下的空文件不能算占用。
    #[cfg(windows)]
    #[test]
    fn browser_lock_follows_real_file_lock_not_file_name() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TestDir::new();
        let pm = ProfileManager::new(
            dir.path().to_path_buf(),
            Arc::new(AccountLockRegistry::new()),
        );
        let acc = make_acc("acc_lock");
        let profile = dir.path().join("profiles/acc_lock");
        let cache_file = profile.join("Default/Cache/data_0");
        fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        fs::write(&cache_file, b"x").unwrap();
        let lockfile = profile.join("lockfile");
        fs::write(&lockfile, b"").unwrap();

        // 残留的未加锁 lockfile：可以清理
        assert!(!has_browser_lock(&profile));

        // 模拟运行中的 Chrome：独占打开，不允许任何共享
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lockfile)
            .unwrap();
        assert!(has_browser_lock(&profile));
        let skipped = pm
            .clean_caches(std::slice::from_ref(&acc), "all", Some("acc_lock"))
            .unwrap();
        assert_eq!(skipped.profiles_cleaned, 0);
        assert_eq!(skipped.skipped.len(), 1);
        assert!(cache_file.exists(), "浏览器占用时不能删缓存");
        drop(held);

        let cleaned = pm
            .clean_caches(std::slice::from_ref(&acc), "all", Some("acc_lock"))
            .unwrap();
        assert_eq!(cleaned.profiles_cleaned, 1);
        assert!(!cache_file.exists());
    }

    /// ChatGPT 的归档、删账号时删除 Profile 都要整体移动目录；与同一目录的缓存清理同时进行，
    /// Windows 上移动会失败。必须先拿到占用，拿不到就整体不做（账号也不删）。
    #[test]
    fn chatgpt_moves_wait_for_cache_clean_on_same_dir() {
        let dir = TestDir::new();
        let pm = ProfileManager::new(
            dir.path().to_path_buf(),
            Arc::new(AccountLockRegistry::new()),
        );
        let orphan = dir.path().join("profiles/orphan_x");
        fs::create_dir_all(&orphan).unwrap();
        let acc = make_acc("acc_move");
        let acc_dir = dir.path().join("profiles/acc_move");
        fs::create_dir_all(&acc_dir).unwrap();

        let lease_a = pm.leases().try_begin_maintenance(&orphan).unwrap();
        let err = pm.archive_orphan("orphan_x", &[]).unwrap_err();
        assert_eq!(err.code, codes::RESOURCE_BUSY);
        assert!(orphan.exists());
        drop(lease_a);

        let lease_b = pm.leases().try_begin_maintenance(&acc_dir).unwrap();
        let mut committed = false;
        let err = pm
            .remove_account_with_profile(&acc, "purge", std::slice::from_ref(&acc), || {
                committed = true;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(err.code, codes::RESOURCE_BUSY);
        assert!(!committed, "拿不到占用时不能删账号记录");
        assert!(acc_dir.exists());
        drop(lease_b);

        pm.archive_orphan("orphan_x", &[]).unwrap();
        assert!(!orphan.exists());
    }

    #[test]
    fn rejects_linked_profiles_root_and_unsafe_archive_manifest() {
        // 1. profiles 根目录指向工作区外部目录（Windows junction / Unix symlink）时，必须拒绝扫描与清理
        let ws = TestDir::new();
        let outside = TestDir::new();
        let victim = outside.path().join("victim_dir");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("important.txt"), b"keep").unwrap();

        let linked_profiles = ws.path().join("profiles");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &linked_profiles.to_string_lossy(),
                    &outside.path().to_string_lossy(),
                ])
                .status()
                .expect("mklink /J should run on Windows");
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), &linked_profiles).unwrap();
        }

        let locks = Arc::new(AccountLockRegistry::new());
        let pm = ProfileManager::new(ws.path().to_path_buf(), locks);
        let scan_err = pm.scan(&[]).unwrap_err();
        assert_eq!(scan_err.code, codes::VALIDATION_FAILED);
        let purge_err = pm.purge_orphan("victim_dir", &[]).unwrap_err();
        assert_eq!(purge_err.code, codes::VALIDATION_FAILED);
        assert!(
            victim.join("important.txt").exists(),
            "工作区外数据绝不能被删除"
        );

        // 清理 junction 再释放 ws，避免部分环境下 remove_dir_all 触碰外链
        let _ = fs::remove_dir(&linked_profiles);

        // 2. 孤儿目录内预置非普通文件（目录或链接）的 .keeper-archive.json 时，归档必须拒绝并回滚移动
        let ws2 = TestDir::new();
        let pm2 = ProfileManager::new(
            ws2.path().to_path_buf(),
            Arc::new(AccountLockRegistry::new()),
        );
        let orphan = ws2.path().join("profiles/orphan_bad_manifest");
        fs::create_dir_all(orphan.join(".keeper-archive.json")).unwrap();
        fs::write(orphan.join("keep.dat"), b"data").unwrap();

        let arch_err = pm2.archive_orphan("orphan_bad_manifest", &[]).unwrap_err();
        assert_eq!(arch_err.code, codes::VALIDATION_FAILED);
        assert!(
            orphan.join("keep.dat").exists(),
            "归档清单安全校验失败后，原 Profile 目录必须完整回滚"
        );
    }
}
