//! 路径解析与数据目录校验。
//!
//! 这里有两个必须分清的根：
//!
//! - **数据根**（`data_directory`）：用户数据。Profile、SQLite、状态缓存。
//! - **资源根**（由 Tauri 的 `resource_dir()` 提供）：随版本分发的只读资源，装在
//!   安装目录里。
//!
//! 混用它们在开发模式下完全正常（两者常常同盘相邻），装好后必坏，且报错通常指不到
//! 真正原因。这个项目已经踩过三次，见 docs/REFACTOR_STATUS.md 的 Alpha 6 段落。

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

pub use keeper_core::paths::{
    assert_not_inside_installation, is_development, platform_roots, read_bootstrap,
    validate_data_root, PathError, DEVELOPMENT_ENVIRONMENT_VARIABLE, EXPLICIT_CONFIG_ROOT_VARIABLE,
    EXPLICIT_DATA_ROOT_VARIABLE,
};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub configuration_directory: PathBuf,
    pub settings_file: PathBuf,
    pub bootstrap_file: PathBuf,
    pub ipc_key_file: PathBuf,
    pub data_directory: PathBuf,
    pub database_file: PathBuf,
    pub cache_directory: PathBuf,
    pub state_directory: PathBuf,
    pub agent_log_file: PathBuf,
    pub migration_progress_file: PathBuf,
    pub is_development: bool,
    /// 是否允许从源码树解析 Agent、并使用 PATH 上的 node。见 `allows_source_agent()`。
    pub allows_source_agent: bool,
    /// 引导文件损坏时的告警。回落到默认目录，但必须让用户看到原因。
    pub bootstrap_warning: Option<String>,
}

fn development_override() -> Option<bool> {
    match std::env::var(DEVELOPMENT_ENVIRONMENT_VARIABLE).as_deref() {
        Ok("1") | Ok("true") | Ok("TRUE") | Ok("yes") | Ok("YES") => Some(true),
        Ok("0") | Ok("false") | Ok("FALSE") | Ok("no") | Ok("NO") => Some(false),
        _ => None,
    }
}

#[cfg(test)]
fn development_data_root_initialized() -> bool {
    match platform_roots(true) {
        Ok((_, data_root, _, _)) => data_root.join("keeper.db").is_file(),
        Err(_) => false,
    }
}

pub fn allows_source_agent() -> bool {
    if let Some(explicit) = development_override() {
        return explicit;
    }
    cfg!(debug_assertions)
}

impl AppPaths {
    pub fn resolve() -> Result<Self, PathError> {
        let core = keeper_core::paths::AppPaths::resolve()?;
        Ok(Self {
            configuration_directory: core.configuration_directory,
            settings_file: core.settings_file,
            bootstrap_file: core.bootstrap_file,
            ipc_key_file: core.ipc_key_file,
            data_directory: core.data_directory,
            database_file: core.database_file,
            cache_directory: core.cache_directory,
            state_directory: core.state_directory,
            agent_log_file: core.agent_log_file,
            migration_progress_file: core.migration_progress_file,
            is_development: core.is_development,
            allows_source_agent: allows_source_agent(),
            bootstrap_warning: core.bootstrap_warning,
        })
    }

    pub fn to_core_paths(&self) -> keeper_core::paths::AppPaths {
        keeper_core::paths::AppPaths::from_roots(
            self.configuration_directory.clone(),
            self.data_directory.clone(),
            self.cache_directory.clone(),
            self.state_directory.clone(),
            self.is_development,
            self.bootstrap_warning.clone(),
        )
    }

    /// 数据目录是否已经初始化过。**不代表**后台还有 Agent 在跑。
    pub fn data_directory_initialized(&self) -> bool {
        self.database_file.exists()
    }
}

#[cfg(test)]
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

    /// 环境变量是进程全局的，而 cargo 在同一进程里并发跑测试。没有这把锁，一个用例
    /// 设 `=1` 的瞬间另一个正好读它，两边都会随机失败，而失败信息指向被读的那个断言。
    static ENVIRONMENT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_environment() -> std::sync::MutexGuard<'static, ()> {
        // 中毒只说明另一个用例 panic 过；这把锁不保护任何不变量，继续用就行。
        ENVIRONMENT_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[test]
    fn a_debug_build_uses_the_development_directory_only_when_it_has_data() {
        // 两个都要成立，否则会各自造成一种坏体验：
        // - 无条件用生产目录：调试会写坏日常在用的库。
        // - 无条件用开发目录：一台已有 42 个账号的机器上 `tauri dev` 停在欢迎页。
        let _guard = lock_environment();
        std::env::remove_var(DEVELOPMENT_ENVIRONMENT_VARIABLE);
        let has_dev_data = development_data_root_initialized();
        assert_eq!(
            is_development(),
            cfg!(debug_assertions) && has_dev_data,
            "未设环境变量时应看构建类型 + 开发目录是否已建库"
        );
    }

    #[test]
    fn a_debug_build_may_use_the_source_agent_even_when_it_uses_production_data() {
        // 回归测试。这两个判断曾是同一个布尔值，而它们回答的是两个无关的问题。
        //
        // 一台只有生产数据的机器上 is_development() 为 false（刻意的：让 tauri dev 能调
        // 真实数据），如果 Agent 解析也跟着它，debug 构建就会去找 target/debug/agent/…
        // 里根本不存在的随包 Agent，CommandNotFound，界面永远未连接，每个页面各刷一串
        // AGENT_NOT_CONNECTED。
        let _guard = lock_environment();
        std::env::remove_var(DEVELOPMENT_ENVIRONMENT_VARIABLE);
        assert_eq!(
            allows_source_agent(),
            cfg!(debug_assertions),
            "源码 Agent 的可用性只取决于构建类型，与数据目录无关"
        );
        if cfg!(debug_assertions) && !development_data_root_initialized() {
            assert!(!is_development(), "前提不成立：开发数据目录竟然已建库");
            assert!(
                allows_source_agent(),
                "debug 构建即使用生产数据目录，也必须仍能解析源码树里的 Agent"
            );
        }
    }

    #[test]
    fn a_release_build_never_allows_the_source_agent() {
        // 发布路径上用源码树的 Agent 或 PATH 的 node 等于让任意 Node 版本参与运行。
        let _guard = lock_environment();
        std::env::remove_var(DEVELOPMENT_ENVIRONMENT_VARIABLE);
        if !cfg!(debug_assertions) {
            assert!(!allows_source_agent());
        }
    }

    #[test]
    fn the_environment_variable_also_overrides_source_agent_resolution_in_both_directions() {
        let _guard = lock_environment();
        std::env::set_var(DEVELOPMENT_ENVIRONMENT_VARIABLE, "0");
        assert!(!allows_source_agent());
        std::env::set_var(DEVELOPMENT_ENVIRONMENT_VARIABLE, "1");
        assert!(allows_source_agent());
        std::env::remove_var(DEVELOPMENT_ENVIRONMENT_VARIABLE);
    }

    #[test]
    fn a_release_build_never_uses_the_development_directory_by_default() {
        let _guard = lock_environment();
        std::env::remove_var(DEVELOPMENT_ENVIRONMENT_VARIABLE);
        if !cfg!(debug_assertions) {
            assert!(!is_development());
        }
    }

    #[test]
    fn the_environment_variable_overrides_the_build_type_in_both_directions() {
        // 两个方向都要能覆盖：调试时接安装版数据用来复现只在真实数据上出现的问题，
        // 发布版跑沙箱用来验证首次启动流程。
        let _guard = lock_environment();
        std::env::set_var(DEVELOPMENT_ENVIRONMENT_VARIABLE, "0");
        assert!(!is_development());
        std::env::set_var(DEVELOPMENT_ENVIRONMENT_VARIABLE, "1");
        assert!(is_development());
        std::env::remove_var(DEVELOPMENT_ENVIRONMENT_VARIABLE);
    }

    #[test]
    fn development_and_production_never_share_a_data_directory() {
        // 两个模式必须落在不同目录，否则「隔离的开发数据」这个前提不成立。
        let (dev_config, dev_data, dev_cache, dev_state) = platform_roots(true).unwrap();
        let (prod_config, prod_data, prod_cache, prod_state) = platform_roots(false).unwrap();
        assert_ne!(dev_data, prod_data);
        assert_ne!(dev_config, prod_config);
        assert_ne!(dev_cache, prod_cache);
        assert_ne!(dev_state, prod_state);
    }

    #[test]
    fn a_relative_data_root_is_rejected() {
        assert!(matches!(
            validate_data_root(Path::new("keeper-data")),
            Err(PathError::NotAbsolute)
        ));
    }

    #[test]
    #[cfg(windows)]
    fn a_drive_root_is_rejected() {
        assert!(matches!(
            validate_data_root(Path::new(r"C:\")),
            Err(PathError::FilesystemRoot)
        ));
    }

    #[test]
    #[cfg(windows)]
    fn a_unc_path_is_rejected() {
        assert!(matches!(
            validate_data_root(Path::new(r"\\server\share\keeper")),
            Err(PathError::NetworkShare)
        ));
    }

    #[test]
    #[cfg(unix)]
    fn the_filesystem_root_is_rejected() {
        assert!(matches!(
            validate_data_root(Path::new("/")),
            Err(PathError::FilesystemRoot)
        ));
    }

    #[test]
    fn a_normal_absolute_path_is_accepted() {
        let path = if cfg!(windows) {
            r"C:\Users\Test\AppData\Local\GptAccountKeeper\data"
        } else {
            "/home/test/.local/share/gpt-account-keeper"
        };
        assert_eq!(
            validate_data_root(Path::new(path)).unwrap(),
            normalize(Path::new(path))
        );
    }

    #[test]
    fn dot_segments_are_folded() {
        let path = if cfg!(windows) {
            r"C:\data\.\keeper\..\keeper\data"
        } else {
            "/data/./keeper/../keeper/data"
        };
        let expected = if cfg!(windows) {
            r"C:\data\keeper\data"
        } else {
            "/data/keeper/data"
        };
        assert_eq!(
            validate_data_root(Path::new(path)).unwrap(),
            PathBuf::from(expected)
        );
    }

    #[test]
    fn a_data_root_inside_the_installation_is_rejected() {
        let (install, data) = if cfg!(windows) {
            (r"C:\Program Files\Keeper", r"C:\Program Files\Keeper\data")
        } else {
            ("/opt/keeper", "/opt/keeper/data")
        };
        assert!(matches!(
            assert_not_inside_installation(Path::new(data), Path::new(install)),
            Err(PathError::OverlapsInstallation)
        ));
    }

    #[test]
    fn an_installation_inside_the_data_root_is_also_rejected() {
        let (install, data) = if cfg!(windows) {
            (r"C:\data\keeper\app", r"C:\data\keeper")
        } else {
            ("/data/keeper/app", "/data/keeper")
        };
        assert!(matches!(
            assert_not_inside_installation(Path::new(data), Path::new(install)),
            Err(PathError::OverlapsInstallation)
        ));
    }

    #[test]
    fn the_nsis_current_user_layout_passes_the_overlap_check() {
        // M1 门禁第 3 条。NSIS currentUser 装到 %LOCALAPPDATA%\<产品名>，数据在
        // %LOCALAPPDATA%\GptAccountKeeper\data：相邻但不重叠。这类问题只在装好之后
        // 可见，所以必须用真实的默认布局断言，而不是随便两个不同的路径。
        let (install, data) = if cfg!(windows) {
            (
                r"C:\Users\Test\AppData\Local\ChatGPT Account Keeper",
                r"C:\Users\Test\AppData\Local\GptAccountKeeper\data",
            )
        } else {
            (
                "/home/test/.local/lib/gpt-account-keeper",
                "/home/test/.local/share/gpt-account-keeper",
            )
        };
        assert_not_inside_installation(Path::new(data), Path::new(install)).unwrap();
    }

    #[test]
    fn a_sibling_directory_sharing_a_name_prefix_is_not_treated_as_nested() {
        // 字符串前缀比较会把 keeper-data 判成在 keeper 之内，导致合法目录被拒。
        let (install, data) = if cfg!(windows) {
            (r"C:\apps\keeper", r"C:\apps\keeper-data")
        } else {
            ("/apps/keeper", "/apps/keeper-data")
        };
        assert_not_inside_installation(Path::new(data), Path::new(install)).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn the_overlap_check_ignores_case_on_windows() {
        assert!(matches!(
            assert_not_inside_installation(
                Path::new(r"c:\program files\keeper\data"),
                Path::new(r"C:\Program Files\Keeper")
            ),
            Err(PathError::OverlapsInstallation)
        ));
    }

    #[test]
    fn a_bootstrap_pointer_with_the_wrong_version_is_reported_not_silently_used() {
        let root = std::env::temp_dir().join(format!("keeper-bootstrap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("bootstrap.json");
        std::fs::write(&file, r#"{"version":2,"dataRoot":"/tmp/x"}"#).unwrap();
        let error = read_bootstrap(&file).unwrap_err();
        assert!(error.contains("版本不是 1"), "{error}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_bootstrap_pointer_to_a_relative_path_is_rejected() {
        let root = std::env::temp_dir().join(format!("keeper-bootstrap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("bootstrap.json");
        std::fs::write(&file, r#"{"version":1,"dataRoot":"relative/path"}"#).unwrap();
        assert!(read_bootstrap(&file).is_err());
        std::fs::remove_dir_all(&root).ok();
    }
}
