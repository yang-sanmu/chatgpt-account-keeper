//! 四目录根解析、数据目录本地固定盘校验与双根不重叠断言。
//!
//! - **配置根**（`configuration_directory`）：`ipc.key`、`bootstrap.json`、`desktop.json`。
//! - **数据根**（`data_directory`）：`keeper.db`、`profiles/`、`temporary-windows/`、`icloud-profiles/`、`backups/`。
//! - **缓存根 / 状态根**（`cache_directory` / `state_directory`）：临时缓存与运行日志。
//! - **资源根**（由宿主打包分发）：只读资源，绝不与数据根混用或重叠。

use std::path::{Path, PathBuf};

use crate::error::CoreError;

pub const DEVELOPMENT_ENVIRONMENT_VARIABLE: &str = "GPTACCOUNTKEEPER_DEVELOPMENT";
pub const EXPLICIT_DATA_ROOT_VARIABLE: &str = "GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT";
pub const EXPLICIT_CONFIG_ROOT_VARIABLE: &str = "GPTACCOUNTKEEPER_CONFIG_ROOT";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("数据目录必须是绝对路径")]
    NotAbsolute,
    #[error("数据目录不能是文件系统根目录")]
    FilesystemRoot,
    #[error("不能把数据库和 Profile 放在网络共享")]
    NetworkShare,
    #[error("数据目录必须位于本地固定磁盘")]
    NotFixedDisk,
    #[error("数据目录不能与安装/程序目录重叠")]
    OverlapsInstallation,
    #[error("无法确定平台目录")]
    UnknownPlatformDirectory,
}

impl From<PathError> for CoreError {
    fn from(error: PathError) -> Self {
        CoreError::validation(error.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub configuration_directory: PathBuf,
    pub settings_file: PathBuf,
    pub bootstrap_file: PathBuf,
    pub ipc_key_file: PathBuf,
    pub data_directory: PathBuf,
    pub database_file: PathBuf,
    pub backups_directory: PathBuf,
    pub cache_directory: PathBuf,
    pub state_directory: PathBuf,
    pub agent_log_file: PathBuf,
    pub migration_progress_file: PathBuf,
    pub is_development: bool,
    /// 是否由环境变量 `GPTACCOUNTKEEPER_DESKTOP_DATA_ROOT` 显式覆盖了数据目录。
    pub data_directory_from_env: bool,
    /// 引导文件损坏时的告警。回落到默认目录，但必须让用户看到原因。
    pub bootstrap_warning: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct BootstrapPointer {
    version: u32,
    #[serde(rename = "dataRoot")]
    data_root: String,
}

fn development_override() -> Option<bool> {
    match std::env::var(DEVELOPMENT_ENVIRONMENT_VARIABLE).as_deref() {
        Ok("1") | Ok("true") | Ok("TRUE") | Ok("yes") | Ok("YES") => Some(true),
        Ok("0") | Ok("false") | Ok("FALSE") | Ok("no") | Ok("NO") => Some(false),
        _ => None,
    }
}

/// 是否使用开发数据目录（`GptAccountKeeper-dev`）。
pub fn is_development() -> bool {
    if let Some(explicit) = development_override() {
        return explicit;
    }
    if !cfg!(debug_assertions) {
        return false;
    }
    development_data_root_initialized()
}

fn development_data_root_initialized() -> bool {
    match platform_roots(true) {
        Ok((_, data_root, _, _)) => data_root.join("keeper.db").is_file(),
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn home_directory() -> Result<PathBuf, PathError> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(PathError::UnknownPlatformDirectory)
}

fn environment_directory(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

/// 平台默认的四个根，严格沿用 0.2.x 目录布局。
pub fn platform_roots(
    development: bool,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), PathError> {
    #[cfg(any(windows, target_os = "macos"))]
    let directory_name = if development {
        "GptAccountKeeper-dev"
    } else {
        "GptAccountKeeper"
    };

    #[cfg(windows)]
    {
        let appdata =
            environment_directory("APPDATA").ok_or(PathError::UnknownPlatformDirectory)?;
        let local =
            environment_directory("LOCALAPPDATA").ok_or(PathError::UnknownPlatformDirectory)?;
        let local_root = local.join(directory_name);
        Ok((
            appdata.join(directory_name),
            local_root.join("data"),
            local_root.join("cache"),
            local_root.join("state"),
        ))
    }

    #[cfg(target_os = "macos")]
    {
        let home = home_directory()?;
        let support = home
            .join("Library")
            .join("Application Support")
            .join(directory_name);
        Ok((
            support.clone(),
            support.clone(),
            home.join("Library").join("Caches").join(directory_name),
            support.join("state"),
        ))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = home_directory()?;
        let suffix = if development {
            "gpt-account-keeper-dev"
        } else {
            "gpt-account-keeper"
        };
        let configuration = environment_directory("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join(suffix);
        let data = environment_directory("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join(suffix);
        let cache = environment_directory("XDG_CACHE_HOME")
            .unwrap_or_else(|| home.join(".cache"))
            .join(suffix);
        let state = environment_directory("XDG_STATE_HOME")
            .unwrap_or_else(|| home.join(".local").join("state"))
            .join(suffix);
        Ok((configuration, data, cache, state))
    }
}

impl AppPaths {
    pub fn resolve() -> Result<Self, PathError> {
        let development = is_development();
        let (default_config_root, default_data_root, cache_root, state_root) =
            platform_roots(development)?;

        let configuration_root =
            if let Some(explicit_config) = environment_directory(EXPLICIT_CONFIG_ROOT_VARIABLE) {
                validate_directory_root(&explicit_config, false)?
            } else {
                default_config_root
            };

        let bootstrap_file = configuration_root.join("bootstrap.json");

        let mut data_root = default_data_root;
        let mut bootstrap_warning = None;
        let mut data_directory_from_env = false;

        if let Some(explicit) = environment_directory(EXPLICIT_DATA_ROOT_VARIABLE) {
            data_root = validate_data_root(&explicit)?;
            data_directory_from_env = true;
        } else if bootstrap_file.exists() {
            match read_bootstrap(&bootstrap_file) {
                Ok(configured) => data_root = configured,
                Err(message) => {
                    bootstrap_warning =
                        Some(format!("数据目录引导配置无效，已使用默认目录：{message}"));
                }
            }
        }

        let mut resolved = Self::from_roots(
            configuration_root,
            data_root,
            cache_root,
            state_root,
            development,
            bootstrap_warning,
        );
        resolved.data_directory_from_env = data_directory_from_env;
        Ok(resolved)
    }

    /// 使用显式四目录根构造（便于隔离测试与副本验证）。
    pub fn from_roots(
        configuration_directory: PathBuf,
        data_directory: PathBuf,
        cache_directory: PathBuf,
        state_directory: PathBuf,
        is_development: bool,
        bootstrap_warning: Option<String>,
    ) -> Self {
        Self {
            settings_file: configuration_directory.join("desktop.json"),
            ipc_key_file: configuration_directory.join("ipc.key"),
            bootstrap_file: configuration_directory.join("bootstrap.json"),
            database_file: data_directory.join("keeper.db"),
            backups_directory: data_directory.join("backups"),
            agent_log_file: state_directory.join("agent.log"),
            migration_progress_file: state_directory.join("migration-progress.json"),
            configuration_directory,
            data_directory,
            cache_directory,
            state_directory,
            is_development,
            data_directory_from_env: false,
            bootstrap_warning,
        }
    }

    /// 数据目录是否已经初始化过（即存在 `keeper.db`）。
    pub fn data_directory_initialized(&self) -> bool {
        self.database_file.exists()
    }
}

pub fn read_bootstrap(file: &Path) -> Result<PathBuf, String> {
    let text = std::fs::read_to_string(file).map_err(|error| error.to_string())?;
    let pointer: BootstrapPointer =
        serde_json::from_str(&text).map_err(|error| error.to_string())?;
    if pointer.version != 1 {
        return Err(format!("bootstrap.json 版本不是 1：{}", pointer.version));
    }
    if pointer.data_root.trim().is_empty() {
        return Err("bootstrap.json 缺少 dataRoot".to_string());
    }
    validate_data_root(Path::new(&pointer.data_root)).map_err(|error| error.to_string())
}

/// 原子写入 `bootstrap.json`，记录用户选择的新数据目录。
pub fn write_bootstrap(file: &Path, data_root: &Path) -> Result<PathBuf, CoreError> {
    let full = validate_data_root(data_root)?;
    let pointer = BootstrapPointer {
        version: 1,
        data_root: full.to_string_lossy().to_string(),
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| CoreError::internal(format!("创建配置目录失败：{error}")))?;
    }
    let payload = serde_json::to_vec(&pointer)
        .map_err(|error| CoreError::internal(format!("序列化引导配置失败：{error}")))?;
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temporary, &payload)
        .map_err(|error| CoreError::internal(format!("写入引导配置临时文件失败：{error}")))?;
    std::fs::rename(&temporary, file).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        CoreError::internal(format!("替换引导配置失败：{error}"))
    })?;
    Ok(full)
}

/// 数据目录校验：绝对路径、非文件系统根、非网络共享、位于本地固定磁盘。
pub fn validate_data_root(candidate: &Path) -> Result<PathBuf, PathError> {
    validate_directory_root(candidate, true)
}

fn validate_directory_root(candidate: &Path, check_fixed_disk: bool) -> Result<PathBuf, PathError> {
    if !candidate.is_absolute() {
        return Err(PathError::NotAbsolute);
    }
    let full = normalize(candidate);

    if full.parent().is_none() {
        return Err(PathError::FilesystemRoot);
    }

    #[cfg(windows)]
    {
        let text = full.to_string_lossy();
        if text.starts_with(r"\\") {
            return Err(PathError::NetworkShare);
        }
        if text.len() <= 3 && text.contains(':') {
            return Err(PathError::FilesystemRoot);
        }
        if check_fixed_disk {
            check_windows_fixed_drive(&full)?;
        }
    }

    #[cfg(not(windows))]
    let _ = check_fixed_disk;

    Ok(full)
}

#[cfg(windows)]
fn check_windows_fixed_drive(path: &Path) -> Result<(), PathError> {
    use std::path::Component;
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;

    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(PathError::NotFixedDisk);
    };
    let root = format!(r"{}\", prefix.as_os_str().to_string_lossy());
    let drive_type = unsafe { GetDriveTypeW(&HSTRING::from(&root)) };
    match drive_type {
        DRIVE_FIXED => Ok(()),
        DRIVE_REMOTE => Err(PathError::NetworkShare),
        _ => Err(PathError::NotFixedDisk),
    }
}

/// 数据目录不能与安装/资源目录重叠。
pub fn assert_not_inside_installation(
    data_root: &Path,
    installation_root: &Path,
) -> Result<(), PathError> {
    let data = normalize(data_root);
    let install = normalize(installation_root);
    if contains(&data, &install) || contains(&install, &data) {
        return Err(PathError::OverlapsInstallation);
    }
    Ok(())
}

/// 规范化数据根，用于单实例分域与路径一致性比较。
pub fn canonical_data_root(data_root: &Path) -> String {
    let absolute = if data_root.is_absolute() {
        data_root.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(data_root)
    };
    let normalized = normalize(&absolute);
    let text = normalized.to_string_lossy();
    let trimmed = text
        .trim_end_matches(std::path::MAIN_SEPARATOR)
        .trim_end_matches('/');
    if cfg!(windows) {
        trimmed.to_uppercase()
    } else {
        trimmed.to_string()
    }
}

fn contains(candidate: &Path, parent: &Path) -> bool {
    let candidate_key = comparison_key(candidate);
    let parent_key = comparison_key(parent);
    if candidate_key == parent_key {
        return true;
    }
    let mut prefix = parent_key;
    prefix.push(std::path::MAIN_SEPARATOR);
    candidate_key.starts_with(&prefix)
}

fn comparison_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches(std::path::MAIN_SEPARATOR);
    if cfg!(windows) {
        trimmed.to_uppercase()
    } else {
        trimmed.to_string()
    }
}

fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_relative_and_root_paths() {
        assert_eq!(
            validate_data_root(Path::new("keeper-data")),
            Err(PathError::NotAbsolute)
        );
        #[cfg(windows)]
        {
            assert_eq!(
                validate_data_root(Path::new(r"C:\")),
                Err(PathError::FilesystemRoot)
            );
            assert_eq!(
                validate_data_root(Path::new(r"\\server\share\keeper")),
                Err(PathError::NetworkShare)
            );
        }
        #[cfg(unix)]
        {
            assert_eq!(
                validate_data_root(Path::new("/")),
                Err(PathError::FilesystemRoot)
            );
        }
    }

    #[test]
    fn folds_dot_segments_and_accepts_local_fixed_path() {
        let base = std::env::temp_dir();
        let candidate = base.join(".").join("keeper-a").join("..").join("keeper-b");
        let expected = normalize(&base.join("keeper-b"));
        assert_eq!(validate_data_root(&candidate).unwrap(), expected);
    }

    #[test]
    fn detects_installation_overlap_without_false_positive_on_sibling_prefix() {
        let (install, nested, sibling) = if cfg!(windows) {
            (
                r"C:\apps\keeper",
                r"C:\apps\keeper\data",
                r"C:\apps\keeper-data",
            )
        } else {
            ("/apps/keeper", "/apps/keeper/data", "/apps/keeper-data")
        };
        assert_eq!(
            assert_not_inside_installation(Path::new(nested), Path::new(install)),
            Err(PathError::OverlapsInstallation)
        );
        assert_eq!(
            assert_not_inside_installation(Path::new(install), Path::new(nested)),
            Err(PathError::OverlapsInstallation)
        );
        assert_not_inside_installation(Path::new(sibling), Path::new(install)).unwrap();
    }
}
