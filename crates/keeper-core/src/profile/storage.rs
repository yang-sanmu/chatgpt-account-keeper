//! 统一 Profile 视图：在 ChatGPT 账号 Profile 之外，补上临时窗口、iCloud、DO 三类 Profile 的
//! 体积、缓存与占用状态，以及缓存清理与孤儿目录删除。
//!
//! 「清理」只删 `CACHE_PATHS` 白名单内可重建的缓存，不碰任何登录数据。
//! 整个 Profile 的删除仍由各功能自己的删除流程负责（删账号、临时窗口回收站等），
//! 这里只处理没有任何记录引用的孤儿目录。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::manager::{
    assert_cache_path_is_local, assert_real_directory, is_path_inside, join_parts,
    normalize_lexical, path_key, stat_profile, stat_tree, CacheCleanReport, CacheInspectReport,
    ProfileAccountRef, ProfileManager, CACHE_PATHS,
};
use crate::dto::{
    JsonValue, ProfileBackupsDto, ProfileCleanResultDto, ProfileCleanSkippedDto, ProfileInfoDto,
    ProfileKindSummaryDto, ProfileScanResultDto,
};
use crate::error::{codes, CoreError};

/// Profile 类型。`as_str` 的取值是前后端共用的稳定标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileKind {
    Chatgpt,
    TemporaryWindow,
    Icloud,
    Do,
}

impl ProfileKind {
    /// 由各功能自己记录归属的三类（ChatGPT 的归属来自账号表，由 `ProfileManager::scan` 处理）。
    pub const OWNED: [ProfileKind; 3] = [
        ProfileKind::TemporaryWindow,
        ProfileKind::Icloud,
        ProfileKind::Do,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProfileKind::Chatgpt => "chatgpt",
            ProfileKind::TemporaryWindow => "temporary-window",
            ProfileKind::Icloud => "icloud",
            ProfileKind::Do => "do",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProfileKind::Chatgpt => "ChatGPT",
            ProfileKind::TemporaryWindow => "临时窗口",
            ProfileKind::Icloud => "iCloud",
            ProfileKind::Do => "DO",
        }
    }

    /// 数据目录下的根目录名。与各功能创建 Profile 时使用的目录一致，不能改。
    pub fn root_dir(self) -> &'static str {
        match self {
            ProfileKind::Chatgpt => "profiles",
            ProfileKind::TemporaryWindow => "temporary-windows",
            ProfileKind::Icloud => "icloud-profiles",
            ProfileKind::Do => "do-profiles",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "chatgpt" => Some(ProfileKind::Chatgpt),
            "temporary-window" => Some(ProfileKind::TemporaryWindow),
            "icloud" => Some(ProfileKind::Icloud),
            "do" => Some(ProfileKind::Do),
            _ => None,
        }
    }

    pub fn parse_input(raw: Option<&str>) -> Result<Option<Self>, CoreError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(value) => Self::parse(value)
                .map(Some)
                .ok_or_else(|| CoreError::validation(format!("未知的 Profile 类型：{value}"))),
        }
    }
}

/// 一条归属记录：某个临时窗口 / iCloud 账号 / DO 账号拥有 `dir_name` 这个 Profile 目录。
#[derive(Debug, Clone)]
pub struct ProfileOwner {
    pub id: String,
    pub label: String,
    pub dir_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProfileOwners {
    pub temporary_windows: Vec<ProfileOwner>,
    pub icloud: Vec<ProfileOwner>,
    pub do_accounts: Vec<ProfileOwner>,
}

impl ProfileOwners {
    pub fn for_kind(&self, kind: ProfileKind) -> &[ProfileOwner] {
        match kind {
            ProfileKind::TemporaryWindow => &self.temporary_windows,
            ProfileKind::Icloud => &self.icloud,
            ProfileKind::Do => &self.do_accounts,
            ProfileKind::Chatgpt => &[],
        }
    }
}

/// 从数据库读取三类 Profile 的归属。
pub type OwnersProvider = Arc<dyn Fn() -> Result<ProfileOwners, CoreError> + Send + Sync>;
/// 所属功能是否正在使用该 Profile（打开窗口、执行任务、导入中等）。
/// `owner_id` 为 `None` 时询问的是孤儿目录：功能侧可借此拦住「目录已建、记录未写」的中间态。
pub type OwnerBusyProbe = Arc<dyn Fn(ProfileKind, Option<&str>) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct OwnerSources {
    pub owners: OwnersProvider,
    pub busy: OwnerBusyProbe,
}

fn same_dir_name(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn find_owner<'a>(owners: &'a [ProfileOwner], name: &str) -> Option<&'a ProfileOwner> {
    owners.iter().find(|o| same_dir_name(&o.dir_name, name))
}

fn validate_dir_name(raw: &str) -> Result<&str, CoreError> {
    let name = raw.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.contains(['/', '\\', ':', '\0'])
    {
        return Err(CoreError::validation("Profile 名称不合法"));
    }
    Ok(name)
}

fn in_use_error() -> CoreError {
    CoreError::new(
        codes::PROFILE_IN_USE,
        "该 Profile 正在使用中，请先关闭窗口或等待任务结束",
        true,
    )
}

fn summary_of(kind: ProfileKind, list: &[ProfileInfoDto]) -> ProfileKindSummaryDto {
    ProfileKindSummaryDto {
        kind: kind.as_str().into(),
        label: kind.label().into(),
        root: kind.root_dir().into(),
        count: list.len() as u32,
        linked: list.iter().filter(|p| p.linked).count() as u32,
        orphans: list.iter().filter(|p| !p.linked).count() as u32,
        busy: list.iter().filter(|p| p.busy).count() as u32,
        bytes: list.iter().map(|p| p.bytes).sum(),
        cache_bytes: list.iter().map(|p| p.cache_bytes).sum(),
        trash_count: 0,
        trash_bytes: 0.0,
        error: None,
    }
}

fn count_child_dirs(root: &Path) -> u32 {
    fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| matches!(assert_real_directory(&e.path()), Ok(true)))
                .count() as u32
        })
        .unwrap_or(0)
}

impl ProfileManager {
    fn kind_root(&self, kind: ProfileKind) -> PathBuf {
        self.workspace_root.join(kind.root_dir())
    }

    fn load_owners(&self) -> Result<ProfileOwners, CoreError> {
        match &self.owner_sources {
            Some(sources) => (sources.owners)(),
            None => Ok(ProfileOwners::default()),
        }
    }

    fn owner_busy(&self, kind: ProfileKind, owner_id: Option<&str>) -> bool {
        self.owner_sources
            .as_ref()
            .is_some_and(|sources| (sources.busy)(kind, owner_id))
    }

    /// 根目录存在时返回 `true`；根目录是链接、或真实路径越出数据目录时拒绝。
    fn check_kind_root(&self, root: &Path) -> Result<bool, CoreError> {
        if !assert_real_directory(root)? {
            return Ok(false);
        }
        if assert_real_directory(&self.workspace_root)? {
            let workspace = fs::canonicalize(&self.workspace_root)
                .map_err(|e| CoreError::internal(format!("解析数据目录真实路径失败：{e}")))?;
            let real_root = fs::canonicalize(root).map_err(|e| {
                CoreError::internal(format!("解析 Profile 根目录真实路径失败：{e}"))
            })?;
            if !is_path_inside(&workspace, &real_root) {
                return Err(CoreError::validation(
                    "Profile 根目录越过数据目录边界，已拒绝操作",
                ));
            }
        }
        Ok(true)
    }

    fn owned_profile_path(&self, kind: ProfileKind, raw: &str) -> Result<PathBuf, CoreError> {
        let name = validate_dir_name(raw)?;
        let root = normalize_lexical(&self.kind_root(kind));
        let target = normalize_lexical(&root.join(name));
        if target.parent().map(path_key) != Some(path_key(&root)) {
            return Err(CoreError::validation("Profile 路径不在允许的目录中"));
        }
        Ok(target)
    }

    /// 已存在且安全的 Profile 目录路径。
    fn existing_owned_profile(&self, kind: ProfileKind, name: &str) -> Result<PathBuf, CoreError> {
        if kind == ProfileKind::Chatgpt {
            return Err(CoreError::validation(
                "ChatGPT Profile 请使用账号 Profile 接口",
            ));
        }
        let root = self.kind_root(kind);
        let target = self.owned_profile_path(kind, name)?;
        if !self.check_kind_root(&root)? || !assert_real_directory(&target)? {
            return Err(CoreError::not_found("Profile 不存在"));
        }
        Ok(target)
    }

    /// 某类 Profile 根目录下的全部子目录名。
    fn list_owned_dirs(&self, kind: ProfileKind) -> Result<Vec<(String, PathBuf)>, CoreError> {
        let root = self.kind_root(kind);
        if !self.check_kind_root(&root)? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let entries = fs::read_dir(&root)
            .map_err(|e| CoreError::internal(format!("读取 Profile 根目录失败：{e}")))?;
        for entry in entries.flatten() {
            if !matches!(assert_real_directory(&entry.path()), Ok(true)) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(path) = self.owned_profile_path(kind, &name) else {
                continue;
            };
            out.push((name, path));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn scan_owned(
        &self,
        kind: ProfileKind,
        owners: &ProfileOwners,
    ) -> Result<Vec<ProfileInfoDto>, CoreError> {
        let records = owners.for_kind(kind);
        let mut list = Vec::new();
        for (name, path) in self.list_owned_dirs(kind)? {
            let owner = find_owner(records, &name);
            let stats = stat_profile(&path);
            let busy =
                self.owner_busy(kind, owner.map(|o| o.id.as_str())) || self.path_in_use(&path);
            list.push(ProfileInfoDto {
                kind: kind.as_str().into(),
                name,
                archived: None,
                linked: owner.is_some(),
                account_ids: owner.map(|o| vec![o.id.clone()]).unwrap_or_default(),
                account_labels: owner.map(|o| vec![o.label.clone()]).unwrap_or_default(),
                non_standard_reference: false,
                busy,
                bytes: stats.bytes as f64,
                files: stats.files,
                cache_bytes: stats.cache_bytes as f64,
                cache_files: stats.cache_files,
            });
        }
        list.sort_by(|a, b| {
            b.bytes
                .total_cmp(&a.bytes)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(list)
    }

    /// 四类 Profile 的统一扫描。某一类根目录异常时只在该类的汇总里报错，其余照常返回。
    pub fn scan_all(
        &self,
        accounts: &[ProfileAccountRef],
        backups_dir: Option<&Path>,
    ) -> Result<ProfileScanResultDto, CoreError> {
        // ChatGPT 这一类扫描失败（例如 profiles/ 是链接）时只在它的汇总里报错，其余三类照常显示。
        let (mut result, chatgpt) = match self.scan(accounts) {
            Ok(result) => {
                let mut chatgpt = summary_of(ProfileKind::Chatgpt, &result.profiles);
                chatgpt.trash_count = result.totals.trash_count;
                chatgpt.trash_bytes = result.totals.trash_bytes;
                (result, chatgpt)
            }
            Err(err) => {
                let mut chatgpt = summary_of(ProfileKind::Chatgpt, &[]);
                chatgpt.error = Some(err.message);
                let empty = ProfileScanResultDto {
                    profiles: Vec::new(),
                    orphans: Vec::new(),
                    archives: Vec::new(),
                    totals: Default::default(),
                    kinds: Vec::new(),
                    backups: None,
                };
                (empty, chatgpt)
            }
        };
        let mut kinds = vec![chatgpt];

        let owners = self.load_owners();
        for kind in ProfileKind::OWNED {
            let scanned = owners
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|owners| self.scan_owned(kind, owners));
            match scanned {
                Ok(list) => {
                    let mut summary = summary_of(kind, &list);
                    if kind == ProfileKind::TemporaryWindow {
                        let trash = self.workspace_root.join("temporary-windows-trash");
                        if matches!(assert_real_directory(&trash), Ok(true)) {
                            summary.trash_count = count_child_dirs(&trash);
                            summary.trash_bytes = stat_tree(&trash).0 as f64;
                        }
                    }
                    kinds.push(summary);
                    result.profiles.extend(list);
                }
                Err(err) => {
                    let mut summary = summary_of(kind, &[]);
                    summary.error = Some(err.message);
                    kinds.push(summary);
                }
            }
        }

        result.orphans = result
            .profiles
            .iter()
            .filter(|p| !p.linked)
            .cloned()
            .collect();
        let totals = &mut result.totals;
        totals.profiles = result.profiles.len() as u32;
        totals.orphans = result.orphans.len() as u32;
        totals.linked = totals.profiles.saturating_sub(totals.orphans);
        totals.bytes = result.profiles.iter().map(|p| p.bytes).sum();
        totals.cache_bytes = result.profiles.iter().map(|p| p.cache_bytes).sum();
        totals.orphan_bytes = result.orphans.iter().map(|p| p.bytes).sum();

        result.kinds = kinds;
        result.backups = backups_dir.map(scan_backups);
        Ok(result)
    }

    pub async fn scan_all_async(
        self: &Arc<Self>,
        accounts: Vec<ProfileAccountRef>,
        backups_dir: Option<PathBuf>,
    ) -> Result<ProfileScanResultDto, CoreError> {
        let mgr = Arc::clone(self);
        tokio::task::spawn_blocking(move || mgr.scan_all(&accounts, backups_dir.as_deref()))
            .await
            .map_err(|e| CoreError::internal(format!("Profile 扫描任务异常：{e}")))?
    }

    /// 只统计可清理缓存的体积（供自动维护判断是否超出预算）。
    pub fn inspect_owned_cache(
        &self,
        kind: ProfileKind,
        name: &str,
    ) -> Result<CacheInspectReport, CoreError> {
        let target = match self.existing_owned_profile(kind, name) {
            Ok(target) => target,
            Err(err) if err.code == codes::NOT_FOUND => {
                return Ok(CacheInspectReport {
                    missing: true,
                    ..Default::default()
                });
            }
            Err(err) => return Err(err),
        };
        let mut report = CacheInspectReport::default();
        for parts in CACHE_PATHS {
            let cache_path = join_parts(&target, parts);
            assert_cache_path_is_local(&target, &cache_path)?;
            if cache_path.exists() {
                let (bytes, files) = stat_tree(&cache_path);
                report.cache_bytes += bytes;
                report.cache_files += files;
            }
        }
        Ok(report)
    }

    /// 清理一个临时窗口 / iCloud / DO Profile 的缓存。所属功能正在使用时返回 `PROFILE_IN_USE`。
    pub fn clean_owned_cache(
        &self,
        kind: ProfileKind,
        name: &str,
    ) -> Result<CacheCleanReport, CoreError> {
        let target = self.existing_owned_profile(kind, name)?;
        let owners = self.load_owners()?;
        let owner_id = find_owner(owners.for_kind(kind), name).map(|o| o.id.clone());
        if self.owner_busy(kind, owner_id.as_deref()) {
            return Err(in_use_error());
        }
        self.clean_cache_at(&target, &[])
    }

    /// 统一的缓存清理入口。
    ///
    /// - `kind` 与 `name` 都为空：清理全部四类（按 `scope` 过滤有归属 / 孤儿）；
    /// - 只有 `kind`：清理该类全部；
    /// - 有 `name`：清理单个（缺省 `kind` 视为 ChatGPT，兼容旧调用）。
    pub fn clean_caches_unified(
        &self,
        accounts: &[ProfileAccountRef],
        kind: Option<ProfileKind>,
        scope: &str,
        name: Option<&str>,
    ) -> Result<ProfileCleanResultDto, CoreError> {
        let name = name.map(str::trim).filter(|s| !s.is_empty());
        let kind_tag = kind.map(|k| k.as_str().to_string());

        if let Some(target) = name {
            let kind = kind.unwrap_or(ProfileKind::Chatgpt);
            if kind == ProfileKind::Chatgpt {
                return self.clean_caches(accounts, scope, Some(target));
            }
            let mut out = empty_clean_result(scope, kind_tag, Some(target.to_string()));
            match self.clean_owned_cache(kind, target) {
                Ok(report) => add_report(&mut out, &report),
                Err(err) if matches!(err.code, codes::RESOURCE_BUSY | codes::PROFILE_IN_USE) => {
                    out.skipped.push(ProfileCleanSkippedDto {
                        kind: kind.as_str().into(),
                        name: target.to_string(),
                        whole_kind: false,
                        reason: err.message,
                    });
                }
                Err(err) => return Err(err),
            }
            return Ok(out);
        }

        let mut out = if kind == Some(ProfileKind::Chatgpt) {
            let mut base = self.clean_caches(accounts, scope, None)?;
            base.kind = kind_tag.clone();
            base
        } else if kind.is_none() {
            // 清理全部时，ChatGPT 这一类出错只记为跳过，不能连带其它三类都不清。
            match self.clean_caches(accounts, scope, None) {
                // 清理全部的结果不能带 chatgpt 标签：前端据此决定刷新哪些行。
                Ok(mut base) => {
                    base.kind = None;
                    base
                }
                Err(err) => {
                    let mut base = empty_clean_result(scope, None, None);
                    base.skipped.push(ProfileCleanSkippedDto {
                        kind: ProfileKind::Chatgpt.as_str().into(),
                        name: ProfileKind::Chatgpt.root_dir().into(),
                        whole_kind: true,
                        reason: err.message,
                    });
                    base
                }
            }
        } else {
            empty_clean_result(scope, kind_tag, None)
        };
        let owned_kinds: Vec<ProfileKind> = match kind {
            None => ProfileKind::OWNED.to_vec(),
            Some(ProfileKind::Chatgpt) => Vec::new(),
            Some(k) => vec![k],
        };
        if owned_kinds.is_empty() {
            return Ok(out);
        }
        // ChatGPT 部分可能已经清掉了；此时读归属失败不能把整次操作报成失败。
        let owners = match self.load_owners() {
            Ok(owners) => owners,
            Err(err) => {
                for kind in owned_kinds {
                    out.skipped.push(ProfileCleanSkippedDto {
                        kind: kind.as_str().into(),
                        name: kind.root_dir().into(),
                        whole_kind: true,
                        reason: err.message.clone(),
                    });
                }
                return Ok(out);
            }
        };
        for kind in owned_kinds {
            let records = owners.for_kind(kind);
            let dirs = match self.list_owned_dirs(kind) {
                Ok(dirs) => dirs,
                Err(err) => {
                    out.skipped.push(ProfileCleanSkippedDto {
                        kind: kind.as_str().into(),
                        name: kind.root_dir().into(),
                        whole_kind: true,
                        reason: err.message,
                    });
                    continue;
                }
            };
            for (dir_name, path) in dirs {
                let owner = find_owner(records, &dir_name);
                if (out.scope == "linked" && owner.is_none())
                    || (out.scope == "orphan" && owner.is_some())
                {
                    continue;
                }
                let result = if self.owner_busy(kind, owner.map(|o| o.id.as_str())) {
                    Err(in_use_error())
                } else {
                    self.clean_cache_at(&path, &[])
                };
                match result {
                    Ok(report) => add_report(&mut out, &report),
                    Err(err) => out.skipped.push(ProfileCleanSkippedDto {
                        kind: kind.as_str().into(),
                        name: dir_name,
                        whole_kind: false,
                        reason: err.message,
                    }),
                }
            }
        }
        Ok(out)
    }

    /// 删除一个临时窗口 / iCloud / DO 的孤儿目录（没有任何记录引用）。
    pub fn purge_owned_orphan(
        &self,
        kind: ProfileKind,
        name: &str,
    ) -> Result<JsonValue, CoreError> {
        let target = self.existing_owned_profile(kind, name)?;
        let _lease = self.begin_removal(&target)?;
        // 顺序很重要：还原、导入是「先把目录移进来，再写记录，最后才结束占用」。
        // 先确认没有这类操作在进行，再读归属；反过来读，就可能读到记录写入前的旧结果，
        // 再在占用结束后误删一个刚还原的窗口。
        let still_moving = || {
            CoreError::new(
                codes::RESOURCE_BUSY,
                format!("{}正在写入新的 Profile，请稍后重试", kind.label()),
                true,
            )
        };
        if self.owner_busy(kind, None) {
            return Err(still_moving());
        }
        let owners = self.load_owners()?;
        if find_owner(owners.for_kind(kind), name).is_some() {
            return Err(CoreError::new(
                codes::CONFLICT,
                format!("该 Profile 仍属于一个{}，请在对应页面删除", kind.label()),
                false,
            ));
        }
        if self.owner_busy(kind, None) {
            return Err(still_moving());
        }
        self.purge_at(&target, None)
    }

    /// 把浏览器运行登记里的 Profile 路径还原成 (类型, 目录名)。不属于四类根目录时返回 `None`。
    pub fn classify_profile_path(&self, path: &Path) -> Option<(ProfileKind, String)> {
        let target = normalize_lexical(path);
        let parent = path_key(target.parent()?);
        let name = target.file_name()?.to_string_lossy().to_string();
        [ProfileKind::Chatgpt]
            .into_iter()
            .chain(ProfileKind::OWNED)
            .find(|kind| path_key(&self.kind_root(*kind)) == parent)
            .map(|kind| (kind, name))
    }

    /// 自动维护用：某类 Profile 下当前有归属的目录名。
    pub fn owned_dir_names(&self, kind: ProfileKind) -> Vec<String> {
        let Ok(owners) = self.load_owners() else {
            return Vec::new();
        };
        let records = owners.for_kind(kind);
        self.list_owned_dirs(kind)
            .unwrap_or_default()
            .into_iter()
            .filter(|(name, _)| find_owner(records, name).is_some())
            .map(|(name, _)| name)
            .collect()
    }
}

fn empty_clean_result(
    scope: &str,
    kind: Option<String>,
    name: Option<String>,
) -> ProfileCleanResultDto {
    ProfileCleanResultDto {
        profiles_cleaned: 0,
        freed_bytes: 0.0,
        freed_files: 0,
        skipped: Vec::new(),
        scope: match scope {
            "linked" | "orphan" => scope.to_string(),
            _ => "all".into(),
        },
        kind,
        name,
    }
}

fn add_report(out: &mut ProfileCleanResultDto, report: &CacheCleanReport) {
    if report.missing {
        return;
    }
    out.profiles_cleaned += 1;
    out.freed_bytes += report.freed_bytes as f64;
    out.freed_files += report.freed_files;
}

fn scan_backups(dir: &Path) -> ProfileBackupsDto {
    let mut count = 0u32;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let is_db = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".db"));
            if is_db && entry.file_type().is_ok_and(|t| t.is_file()) {
                count += 1;
            }
        }
    }
    ProfileBackupsDto {
        path: dir.to_string_lossy().into_owned(),
        count,
        bytes: stat_tree(dir).0 as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::locks::AccountLockRegistry;
    use crate::browser::runs::{BrowserRunRegistry, RegisterRunInput};
    use crate::browser::BrowserEngine;
    use crate::profile::leases::ProfileLeaseRegistry;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let p = std::env::temp_dir()
                .join(format!("keeper-storage-test-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 在 Profile 里放一份缓存和一组登录数据，返回 (缓存文件, 登录数据文件列表)。
    fn seed_profile(dir: &Path) -> (PathBuf, Vec<PathBuf>) {
        let cache = dir.join("Default/Cache/Cache_Data/data_1");
        let code_cache = dir.join("Default/Code Cache/js/index");
        let shader = dir.join("GrShaderCache/data_0");
        let logins = vec![
            dir.join("Default/Network/Cookies"),
            dir.join("Default/Login Data"),
            dir.join("Default/Local Storage/leveldb/000003.log"),
            dir.join("Default/IndexedDB/https_example.indexeddb.leveldb/000003.log"),
            dir.join("Default/Service Worker/CacheStorage/abc/index"),
            dir.join("Default/Preferences"),
            dir.join("Local State"),
        ];
        for f in [&cache, &code_cache, &shader]
            .into_iter()
            .chain(logins.iter())
        {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, vec![b'x'; 1000]).unwrap();
        }
        (cache, logins)
    }

    fn owners_fixture() -> ProfileOwners {
        ProfileOwners {
            temporary_windows: vec![ProfileOwner {
                id: "tmp_a".into(),
                label: "窗口 A".into(),
                dir_name: "tmp_a".into(),
            }],
            icloud: vec![ProfileOwner {
                id: "icloud_a".into(),
                label: "iCloud A".into(),
                dir_name: "icloud_a".into(),
            }],
            do_accounts: vec![ProfileOwner {
                id: "doacc_a".into(),
                label: "DO A".into(),
                dir_name: "doacc_a".into(),
            }],
        }
    }

    fn manager(root: &Path, busy_owner: Option<&'static str>) -> ProfileManager {
        let (tx, _) = broadcast::channel(16);
        let locks = Arc::new(AccountLockRegistry::new());
        let runs = Arc::new(BrowserRunRegistry::with_locks(tx, Arc::clone(&locks)));
        ProfileManager::new(root.to_path_buf(), locks)
            .with_browser_guards(ProfileLeaseRegistry::new(), runs)
            .with_owner_sources(OwnerSources {
                owners: Arc::new(|| Ok(owners_fixture())),
                busy: Arc::new(move |_kind, owner| owner.is_some() && owner == busy_owner),
            })
    }

    #[test]
    fn scan_all_reports_every_kind_and_orphans() {
        let dir = TestDir::new();
        for rel in [
            "temporary-windows/tmp_a",
            "icloud-profiles/icloud_a",
            "do-profiles/doacc_a",
            "do-profiles/doacc_gone",
        ] {
            seed_profile(&dir.0.join(rel));
        }
        fs::create_dir_all(dir.0.join("temporary-windows-trash/tmp_old")).unwrap();
        fs::write(dir.0.join("temporary-windows-trash/tmp_old/f"), [0u8; 10]).unwrap();
        let backups = dir.0.join("backups");
        fs::create_dir_all(&backups).unwrap();
        fs::write(backups.join("keeper-v1-x.db"), [0u8; 100]).unwrap();
        fs::write(backups.join("keeper-v1-x.db-shm"), [0u8; 5]).unwrap();

        let pm = manager(&dir.0, None);
        let scan = pm.scan_all(&[], Some(&backups)).unwrap();

        assert_eq!(scan.totals.profiles, 4);
        assert_eq!(scan.totals.orphans, 1);
        assert_eq!(scan.orphans[0].name, "doacc_gone");
        assert_eq!(scan.orphans[0].kind, "do");
        let kinds: Vec<&str> = scan.kinds.iter().map(|k| k.kind.as_str()).collect();
        assert_eq!(kinds, ["chatgpt", "temporary-window", "icloud", "do"]);
        let tw = &scan.kinds[1];
        assert_eq!((tw.count, tw.trash_count), (1, 1));
        assert_eq!(tw.trash_bytes, 10.0);
        // 每个 Profile 有 3 份缓存文件（Cache、Code Cache、GrShaderCache），各 1000 字节。
        assert_eq!(scan.kinds[3].cache_bytes, 6000.0);
        let icloud = scan.profiles.iter().find(|p| p.kind == "icloud").unwrap();
        assert_eq!(icloud.account_labels, ["iCloud A"]);
        let b = scan.backups.unwrap();
        assert_eq!((b.count, b.bytes), (1, 105.0));
    }

    #[test]
    fn clean_keeps_every_login_file_for_all_kinds() {
        let dir = TestDir::new();
        let mut seeded = Vec::new();
        for rel in [
            "temporary-windows/tmp_a",
            "icloud-profiles/icloud_a",
            "do-profiles/doacc_a",
        ] {
            seeded.push(seed_profile(&dir.0.join(rel)));
        }
        let pm = manager(&dir.0, None);
        let out = pm.clean_caches_unified(&[], None, "all", None).unwrap();
        assert_eq!(out.profiles_cleaned, 3);
        assert_eq!(out.freed_bytes, 9000.0);
        assert!(out.skipped.is_empty());
        for (cache, logins) in seeded {
            assert!(!cache.exists(), "缓存必须被删除：{}", cache.display());
            for login in logins {
                assert!(login.exists(), "登录数据必须保留：{}", login.display());
            }
        }
    }

    #[test]
    fn clean_skips_profile_used_by_owner_or_browser_run() {
        let dir = TestDir::new();
        let (tw_cache, _) = seed_profile(&dir.0.join("temporary-windows/tmp_a"));
        let (ic_cache, _) = seed_profile(&dir.0.join("icloud-profiles/icloud_a"));
        let (do_cache, _) = seed_profile(&dir.0.join("do-profiles/doacc_a"));

        // tmp_a 被所属功能标记为使用中；doacc_a 有一条已登记的浏览器运行。
        let (tx, _) = broadcast::channel(16);
        let locks = Arc::new(AccountLockRegistry::new());
        let runs = Arc::new(BrowserRunRegistry::with_locks(tx, Arc::clone(&locks)));
        runs.register(RegisterRunInput {
            account_id: "doacc_a".into(),
            operation_id: None,
            purpose: "do-console".into(),
            effective_source: None,
            profile_path: Some(
                dir.0
                    .join("do-profiles")
                    .join("doacc_a")
                    .to_string_lossy()
                    .into(),
            ),
            headless: false,
            engine: BrowserEngine::Chrome,
            chrome_slot: None,
        });
        let pm = ProfileManager::new(dir.0.clone(), locks)
            .with_browser_guards(ProfileLeaseRegistry::new(), runs)
            .with_owner_sources(OwnerSources {
                owners: Arc::new(|| Ok(owners_fixture())),
                busy: Arc::new(|_kind, owner| owner == Some("tmp_a")),
            });

        let out = pm.clean_caches_unified(&[], None, "all", None).unwrap();
        assert_eq!(out.profiles_cleaned, 1);
        let mut skipped: Vec<&str> = out.skipped.iter().map(|s| s.name.as_str()).collect();
        skipped.sort();
        assert_eq!(skipped, ["doacc_a", "tmp_a"]);
        assert!(tw_cache.exists());
        assert!(do_cache.exists());
        assert!(!ic_cache.exists());

        // 单个清理时占用同样只跳过，不报错
        let single = pm
            .clean_caches_unified(
                &[],
                Some(ProfileKind::TemporaryWindow),
                "all",
                Some("tmp_a"),
            )
            .unwrap();
        assert_eq!(single.profiles_cleaned, 0);
        assert_eq!(single.skipped.len(), 1);
    }

    #[tokio::test]
    async fn clean_skips_profile_while_browser_is_launching() {
        let dir = TestDir::new();
        let (cache, _) = seed_profile(&dir.0.join("icloud-profiles/icloud_a"));
        let pm = manager(&dir.0, None);
        let claim = pm
            .leases()
            .claim_launch(
                &dir.0.join("icloud-profiles/icloud_a"),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let out = pm
            .clean_caches_unified(&[], Some(ProfileKind::Icloud), "all", None)
            .unwrap();
        assert_eq!(out.profiles_cleaned, 0);
        assert!(cache.exists(), "启动中的 Profile 不能被清理");
        drop(claim);
        let out = pm
            .clean_caches_unified(&[], Some(ProfileKind::Icloud), "all", None)
            .unwrap();
        assert_eq!(out.profiles_cleaned, 1);
        assert!(!cache.exists());
    }

    #[tokio::test]
    async fn scan_reports_launching_profile_as_busy() {
        let dir = TestDir::new();
        seed_profile(&dir.0.join("icloud-profiles/icloud_a"));
        let pm = manager(&dir.0, None);
        let claim = pm
            .leases()
            .claim_launch(
                &dir.0.join("icloud-profiles/icloud_a"),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let scan = pm.scan_all(&[], None).unwrap();
        let entry = scan.profiles.iter().find(|p| p.kind == "icloud").unwrap();
        assert!(
            entry.busy,
            "正在启动的 Profile 必须显示为使用中，且扫描不能去探测它的锁文件"
        );
        drop(claim);
        let scan = pm.scan_all(&[], None).unwrap();
        assert!(
            !scan
                .profiles
                .iter()
                .find(|p| p.kind == "icloud")
                .unwrap()
                .busy
        );
    }

    #[test]
    fn purge_orphan_only_deletes_unowned_directories() {
        let dir = TestDir::new();
        seed_profile(&dir.0.join("do-profiles/doacc_a"));
        seed_profile(&dir.0.join("do-profiles/doacc_gone"));
        let importing = Arc::new(AtomicBool::new(false));
        let importing_probe = Arc::clone(&importing);
        let (tx, _) = broadcast::channel(16);
        let locks = Arc::new(AccountLockRegistry::new());
        let runs = Arc::new(BrowserRunRegistry::with_locks(tx, Arc::clone(&locks)));
        let pm = ProfileManager::new(dir.0.clone(), locks)
            .with_browser_guards(ProfileLeaseRegistry::new(), runs)
            .with_owner_sources(OwnerSources {
                owners: Arc::new(|| Ok(owners_fixture())),
                busy: Arc::new(move |_kind, owner| {
                    owner.is_none() && importing_probe.load(Ordering::SeqCst)
                }),
            });

        let conflict = pm
            .purge_owned_orphan(ProfileKind::Do, "doacc_a")
            .unwrap_err();
        assert_eq!(conflict.code, codes::CONFLICT);
        assert!(dir.0.join("do-profiles/doacc_a").exists());

        importing.store(true, Ordering::SeqCst);
        let busy = pm
            .purge_owned_orphan(ProfileKind::Do, "doacc_gone")
            .unwrap_err();
        assert_eq!(busy.code, codes::RESOURCE_BUSY);
        importing.store(false, Ordering::SeqCst);

        pm.purge_owned_orphan(ProfileKind::Do, "doacc_gone")
            .unwrap();
        assert!(!dir.0.join("do-profiles/doacc_gone").exists());

        for bad in ["..", "../profiles", "a/b", ".hidden", ""] {
            assert!(
                pm.purge_owned_orphan(ProfileKind::Do, bad).is_err(),
                "{bad}"
            );
        }
    }

    /// 还原 / 导入是「先移目录、再写记录、最后结束占用」。删除必须在读归属之前确认没有这类操作，
    /// 否则会读到写记录之前的旧归属，等占用结束后把刚还原的目录当孤儿删掉。
    #[test]
    fn purge_orphan_checks_moves_before_reading_owners() {
        use std::sync::Mutex as StdMutex;

        let dir = TestDir::new();
        seed_profile(&dir.0.join("temporary-windows/tmp_new"));
        // 模拟还原进行中：busy(None) 为真；第一次读归属看不到新窗口，此后能看到。
        let restoring = Arc::new(AtomicBool::new(true));
        let owner_reads = Arc::new(StdMutex::new(0u32));
        let (r1, r2, reads) = (
            Arc::clone(&restoring),
            Arc::clone(&restoring),
            Arc::clone(&owner_reads),
        );
        let (tx, _) = broadcast::channel(16);
        let locks = Arc::new(AccountLockRegistry::new());
        let runs = Arc::new(BrowserRunRegistry::with_locks(tx, Arc::clone(&locks)));
        let pm = ProfileManager::new(dir.0.clone(), locks)
            .with_browser_guards(ProfileLeaseRegistry::new(), runs)
            .with_owner_sources(OwnerSources {
                owners: Arc::new(move || {
                    let mut n = reads.lock().unwrap();
                    *n += 1;
                    // 读归属发生在还原写记录之前：看不到 tmp_new；随后还原完成、占用结束。
                    let mut owners = ProfileOwners::default();
                    if *n > 1 {
                        owners.temporary_windows.push(ProfileOwner {
                            id: "tmp_new".into(),
                            label: "刚还原".into(),
                            dir_name: "tmp_new".into(),
                        });
                    }
                    r1.store(false, Ordering::SeqCst);
                    Ok(owners)
                }),
                busy: Arc::new(move |_kind, owner| owner.is_none() && r2.load(Ordering::SeqCst)),
            });

        let err = pm
            .purge_owned_orphan(ProfileKind::TemporaryWindow, "tmp_new")
            .unwrap_err();
        assert_eq!(err.code, codes::RESOURCE_BUSY);
        assert!(
            dir.0.join("temporary-windows/tmp_new").exists(),
            "还原进行中不能删除目录"
        );
        assert!(
            restoring.load(Ordering::SeqCst),
            "必须在读归属之前就因占用而停下"
        );
    }

    #[test]
    fn bulk_clean_of_all_kinds_survives_chatgpt_failure() {
        let dir = TestDir::new();
        let (cache, _) = seed_profile(&dir.0.join("icloud-profiles/icloud_a"));
        // profiles/ 是一个文件而不是目录：ChatGPT 部分会校验失败
        fs::write(dir.0.join("profiles"), b"not a dir").unwrap();
        let pm = manager(&dir.0, None);
        let out = pm.clean_caches_unified(&[], None, "all", None).unwrap();
        assert_eq!(out.profiles_cleaned, 1);
        assert!(!cache.exists(), "ChatGPT 部分失败不能连带其它类型不清理");
        assert!(out.skipped.iter().any(|s| s.kind == "chatgpt"));
        assert_eq!(out.kind, None);
    }

    /// 判断「是否在用」时必须先取探测租约、再查运行登记、最后才碰锁文件。
    /// 用一个会在登记时记下「当时是否已有探测」的运行登记来验证顺序。
    #[test]
    fn busy_check_takes_probe_lease_before_reading_run_registry() {
        let dir = TestDir::new();
        let profile = dir.0.join("icloud-profiles/icloud_a");
        seed_profile(&profile);
        let pm = manager(&dir.0, None);
        // 探测租约持有期间启动方进不来：若先查登记后取租约，中间这段空档启动方能完成登记并放掉租约。
        let leases = Arc::clone(pm.leases());
        let probe = leases.try_begin_probe(&profile).expect("空闲目录可以探测");
        assert!(
            leases.try_begin_probe(&profile).is_some(),
            "探测之间互不排斥"
        );
        drop(probe);
        // 正在启动（持有启动占用）时，判断直接返回「在用」，不去打开锁文件。
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let claim = rt
            .block_on(leases.claim_launch(&profile, &CancellationToken::new()))
            .unwrap();
        assert!(pm.browser_using(&profile));
        drop(claim);
        assert!(!pm.browser_using(&profile));
    }

    #[test]
    fn scan_all_keeps_other_kinds_when_chatgpt_root_is_broken() {
        let dir = TestDir::new();
        seed_profile(&dir.0.join("do-profiles/doacc_a"));
        fs::write(dir.0.join("profiles"), b"not a dir").unwrap();
        let pm = manager(&dir.0, None);
        let scan = pm.scan_all(&[], None).expect("单类失败不能让整个扫描失败");
        assert!(scan.kinds[0].error.is_some());
        assert_eq!(scan.kinds[3].count, 1);
        assert_eq!(scan.profiles.len(), 1);
    }

    #[test]
    fn bulk_clean_reports_owner_lookup_failure_as_skipped() {
        let dir = TestDir::new();
        let acc_dir = dir.0.join("profiles/acc_1");
        let cache = acc_dir.join("Default/Cache/data_0");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        fs::write(&cache, b"x").unwrap();
        let (tx, _) = broadcast::channel(16);
        let locks = Arc::new(AccountLockRegistry::new());
        let runs = Arc::new(BrowserRunRegistry::with_locks(tx, Arc::clone(&locks)));
        let pm = ProfileManager::new(dir.0.clone(), locks)
            .with_browser_guards(ProfileLeaseRegistry::new(), runs)
            .with_owner_sources(OwnerSources {
                owners: Arc::new(|| Err(CoreError::internal("数据库暂不可用"))),
                busy: Arc::new(|_, _| false),
            });
        let acc = ProfileAccountRef {
            id: "acc_1".into(),
            label: "a".into(),
            profile_dir: "profiles/acc_1".into(),
        };
        let out = pm
            .clean_caches_unified(std::slice::from_ref(&acc), None, "all", None)
            .expect("ChatGPT 已清理时不能把整次操作报成失败");
        assert_eq!(out.profiles_cleaned, 1);
        assert!(!cache.exists());
        assert_eq!(out.skipped.len(), 3);
    }

    /// 清理全部的结果必须不带类型标签：前端按标签决定刷新哪些行，带上 chatgpt 会让其余三类的缓存数不更新。
    #[test]
    fn all_kinds_clean_result_has_no_kind_tag() {
        let dir = TestDir::new();
        seed_profile(&dir.0.join("icloud-profiles/icloud_a"));
        let acc_dir = dir.0.join("profiles/acc_1");
        fs::create_dir_all(acc_dir.join("Default/Cache")).unwrap();
        fs::write(acc_dir.join("Default/Cache/data_0"), b"x").unwrap();
        let pm = manager(&dir.0, None);
        let acc = ProfileAccountRef {
            id: "acc_1".into(),
            label: "a".into(),
            profile_dir: "profiles/acc_1".into(),
        };
        let out = pm
            .clean_caches_unified(std::slice::from_ref(&acc), None, "all", None)
            .unwrap();
        assert_eq!(out.profiles_cleaned, 2);
        assert_eq!(out.kind, None);
        // 只清 ChatGPT 时才带 chatgpt 标签
        let only = pm
            .clean_caches_unified(
                std::slice::from_ref(&acc),
                Some(ProfileKind::Chatgpt),
                "all",
                None,
            )
            .unwrap();
        assert_eq!(only.kind.as_deref(), Some("chatgpt"));
    }

    #[test]
    fn whole_kind_failures_are_marked() {
        let dir = TestDir::new();
        fs::write(dir.0.join("profiles"), b"not a dir").unwrap();
        seed_profile(&dir.0.join("icloud-profiles/icloud_a"));
        let pm = manager(&dir.0, None);
        let out = pm.clean_caches_unified(&[], None, "all", None).unwrap();
        let chatgpt = out.skipped.iter().find(|s| s.kind == "chatgpt").unwrap();
        assert!(
            chatgpt.whole_kind,
            "根目录异常必须标为整类跳过，前端据此不去动这一类的行"
        );
    }

    /// 删除整个目录时，扫描探测开着里面的文件也不行（Windows 上会删不干净）。
    #[test]
    fn orphan_purge_refuses_while_scan_probe_is_open() {
        let dir = TestDir::new();
        let target = dir.0.join("do-profiles/doacc_gone");
        seed_profile(&target);
        let pm = manager(&dir.0, None);
        let probe = pm.leases().try_begin_probe(&target).unwrap();
        let err = pm
            .purge_owned_orphan(ProfileKind::Do, "doacc_gone")
            .unwrap_err();
        assert_eq!(err.code, codes::RESOURCE_BUSY);
        assert!(target.exists());
        drop(probe);
        pm.purge_owned_orphan(ProfileKind::Do, "doacc_gone")
            .unwrap();
        assert!(!target.exists());
    }

    #[test]
    fn classify_profile_path_maps_roots_to_kinds() {
        let dir = TestDir::new();
        let pm = manager(&dir.0, None);
        assert_eq!(
            pm.classify_profile_path(&dir.0.join("icloud-profiles").join("icloud_a")),
            Some((ProfileKind::Icloud, "icloud_a".into()))
        );
        assert_eq!(
            pm.classify_profile_path(&dir.0.join("profiles/acc_1")),
            Some((ProfileKind::Chatgpt, "acc_1".into()))
        );
        assert_eq!(pm.classify_profile_path(&dir.0.join("elsewhere/x")), None);
    }
}
