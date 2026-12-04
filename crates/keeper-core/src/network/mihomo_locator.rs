//! `mihomo` 可执行文件定位与版本校验（遵循只读资源根与 Clash Verge 安装目录优先级）。
//!
//! 对齐 `src/mihomoLocator.js`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_SCAN_DIRECTORIES: usize = 256;
const MAX_SCAN_ENTRIES: usize = 5_000;

const APP_DIRECTORY_NAMES: &[&str] = &[
    "Clash Verge",
    "Clash Verge Rev",
    "Clash.Verge",
    "clash-verge",
    "clash-verge-rev",
];

fn core_names(platform: &str) -> &'static [&'static str] {
    if platform == "win32" || platform == "windows" {
        &["verge-mihomo.exe", "mihomo.exe", "verge-mihomo-alpha.exe"]
    } else {
        &["verge-mihomo", "mihomo", "verge-mihomo-alpha"]
    }
}

pub fn default_clash_verge_dir() -> Option<String> {
    if cfg!(windows) {
        Some(r"C:\Program Files\Clash Verge".to_string())
    } else {
        None
    }
}

fn current_platform_name() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn unique_paths(values: Vec<PathBuf>, case_insensitive: bool) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in values {
        let key = if case_insensitive {
            path.to_string_lossy().to_ascii_lowercase()
        } else {
            path.to_string_lossy().into_owned()
        };
        if seen.insert(key) {
            out.push(path);
        }
    }
    out
}

fn expand_env_vars(value: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty() {
                if let Some((_, v)) = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
                    out.push_str(v);
                } else {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('%');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn clean_configured_path(
    value: Option<&str>,
    resource_root: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let expanded = expand_env_vars(raw, env);
    let cleaned = expanded
        .trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            expanded
                .trim()
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(expanded.trim())
        .trim();
    if cleaned.is_empty() {
        return None;
    }
    let path = PathBuf::from(cleaned);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(resource_root.join(path))
    }
}

fn is_usable_file(candidate: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(candidate) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

fn find_core_in_directory(directory: &Path, max_depth: usize, platform: &str) -> Option<PathBuf> {
    if !directory.is_dir() {
        return None;
    }
    let names = core_names(platform);
    let subdirs = [
        PathBuf::new(),
        PathBuf::from("bin"),
        PathBuf::from("resources"),
        PathBuf::from("resources").join("bin"),
        PathBuf::from("resources").join("resources"),
    ];
    for sub in &subdirs {
        for name in names {
            let candidate = if sub.as_os_str().is_empty() {
                directory.join(name)
            } else {
                directory.join(sub).join(name)
            };
            if is_usable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 避免误填磁盘根目录时遍历全盘。
    directory.parent()?;

    let wanted: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut queue = VecDeque::new();
    queue.push_back((directory.to_path_buf(), 0usize));
    let mut scanned_dirs = 0usize;
    let mut scanned_entries = 0usize;

    while let Some((dir, depth)) = queue.pop_front() {
        if scanned_dirs >= MAX_SCAN_DIRECTORIES || scanned_entries >= MAX_SCAN_ENTRIES {
            break;
        }
        scanned_dirs += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            scanned_entries += 1;
            if scanned_entries > MAX_SCAN_ENTRIES {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let full = entry.path();
            if ft.is_file() {
                let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if wanted.contains(&lower) && is_usable_file(&full) {
                    return Some(full);
                }
            } else if ft.is_dir() && depth < max_depth {
                queue.push_back((full, depth + 1));
            }
        }
    }
    None
}

pub fn find_mihomo_in_directory(
    directory: Option<&str>,
    resource_root: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let dir = clean_configured_path(directory, resource_root, env)?;
    find_core_in_directory(&dir, 3, current_platform_name())
}

pub fn platform_install_directories(
    platform: &str,
    env: &HashMap<String, String>,
    home_dir: Option<&str>,
) -> Vec<PathBuf> {
    let home = home_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env.get("HOME")
                .or_else(|| env.get("USERPROFILE"))
                .map(String::as_str)
                .filter(|s| !s.is_empty())
        });

    if platform == "darwin" || platform == "macos" {
        let mut dirs = vec![
            PathBuf::from("/Applications/Clash Verge.app/Contents/MacOS"),
            PathBuf::from("/Applications/Clash Verge Rev.app/Contents/MacOS"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ];
        if let Some(h) = home {
            dirs.push(Path::new(h).join("Applications/Clash Verge.app/Contents/MacOS"));
            dirs.push(Path::new(h).join("Applications/Clash Verge Rev.app/Contents/MacOS"));
        }
        return unique_paths(dirs, false);
    }

    if platform == "linux" {
        let mut dirs = vec![
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/opt/mihomo"),
            PathBuf::from("/opt/clash-verge"),
            PathBuf::from("/opt/clash-verge-rev"),
        ];
        if let Some(h) = home {
            dirs.push(Path::new(h).join(".local/bin"));
            dirs.push(Path::new(h).join(".local/share/clash-verge"));
        }
        return unique_paths(dirs, false);
    }

    // Windows 常见安装路径
    let get_env = |key: &str| -> Option<String> {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let mut roots = Vec::new();
    for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(v) = get_env(key) {
            roots.push(PathBuf::from(v));
        }
    }
    if let Some(local) = get_env("LOCALAPPDATA") {
        roots.push(Path::new(&local).join("Programs"));
        roots.push(PathBuf::from(local));
    }
    let roots = unique_paths(roots, true);
    let mut dirs = Vec::new();
    for root in roots {
        for app in APP_DIRECTORY_NAMES {
            dirs.push(root.join(app));
        }
    }
    if let Some(profile) = get_env("USERPROFILE") {
        for app in ["clash-verge", "clash-verge-rev"] {
            dirs.push(
                Path::new(&profile)
                    .join("scoop")
                    .join("apps")
                    .join(app)
                    .join("current"),
            );
        }
    }
    unique_paths(dirs, true)
}

#[derive(Debug, Clone)]
pub struct LocateMihomoOptions<'a> {
    pub configured_path: Option<&'a str>,
    pub configured_install_dir: Option<&'a str>,
    /// 用户数据目录（覆盖优先于只读分发资源根，符合架构 §2.1）。
    pub data_root: Option<&'a Path>,
    pub resource_root: &'a Path,
    pub env: HashMap<String, String>,
    pub registry_install_dirs: Option<Vec<PathBuf>>,
    pub platform: &'a str,
}

impl<'a> LocateMihomoOptions<'a> {
    pub fn for_current_host(
        configured_path: Option<&'a str>,
        configured_install_dir: Option<&'a str>,
        data_root: Option<&'a Path>,
        resource_root: &'a Path,
    ) -> Self {
        Self {
            configured_path,
            configured_install_dir,
            data_root,
            resource_root,
            env: std::env::vars().collect(),
            registry_install_dirs: None,
            platform: current_platform_name(),
        }
    }
}

pub fn find_mihomo_executable(options: &LocateMihomoOptions<'_>) -> Option<PathBuf> {
    let platform = options.platform;
    let is_win = platform == "win32" || platform == "windows";

    if let Some(configured) =
        clean_configured_path(options.configured_path, options.resource_root, &options.env)
    {
        if is_usable_file(&configured) {
            return Some(configured);
        }
        if let Some(found) = find_core_in_directory(&configured, 3, platform) {
            return Some(found);
        }
    }

    if let Some(dir) = clean_configured_path(
        options.configured_install_dir,
        options.resource_root,
        &options.env,
    ) {
        if let Some(found) = find_core_in_directory(&dir, 3, platform) {
            return Some(found);
        }
    }

    // 用户数据目录覆盖优先（`data_root/bin` 与 `data_root/<core>`，避免递归扫描 profiles/）
    if let Some(data_root) = options.data_root {
        if let Some(found) = find_core_in_directory(&data_root.join("bin"), 1, platform) {
            return Some(found);
        }
        for name in core_names(platform) {
            let direct = data_root.join(name);
            if is_usable_file(&direct) {
                return Some(direct);
            }
        }
    }

    // 随安装包分发的只读资源根（`resource_root/bin` 与 `resource_root`）
    if let Some(found) = find_core_in_directory(&options.resource_root.join("bin"), 1, platform) {
        return Some(found);
    }

    for dir in platform_install_directories(platform, &options.env, None) {
        if let Some(found) = find_core_in_directory(&dir, 3, platform) {
            return Some(found);
        }
    }

    // PATH 搜索
    if let Some((_, path_var)) = options
        .env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
    {
        let names = core_names(platform);
        for dir in std::env::split_paths(path_var) {
            for name in names {
                let candidate = dir.join(name);
                if is_usable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    let reg_dirs = match &options.registry_install_dirs {
        Some(explicit) => explicit.clone(),
        None if is_win => discover_clash_verge_registry_dirs(),
        None => Vec::new(),
    };
    for dir in unique_paths(reg_dirs, is_win) {
        if let Some(found) = find_core_in_directory(&dir, 3, platform) {
            return Some(found);
        }
    }
    None
}

#[cfg(windows)]
fn discover_clash_verge_registry_dirs() -> Vec<PathBuf> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let roots = [
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ];
    let mut keys = HashSet::new();
    for root in roots {
        let out = Command::new("reg.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["query", root, "/s", "/f", "Clash Verge", "/d"])
            .output();
        if let Ok(output) = out {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let trimmed = line.trim();
                if trimmed.to_ascii_uppercase().starts_with("HKEY_") {
                    keys.insert(trimmed.to_string());
                }
            }
        }
    }

    let mut dirs = Vec::new();
    for key in keys {
        let Ok(out) = Command::new("reg.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["query", &key])
            .output()
        else {
            continue;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let read_val = |name: &str| -> Option<String> {
            for line in stdout.lines() {
                let trimmed = line.trim();
                let mut parts = trimmed.splitn(2, char::is_whitespace);
                let Some(k) = parts.next() else { continue };
                if !k.eq_ignore_ascii_case(name) {
                    continue;
                }
                let rest = parts.next()?.trim_start();
                let (reg_ty, val) = rest.split_once(char::is_whitespace)?;
                if reg_ty.to_ascii_uppercase().starts_with("REG_") {
                    return Some(val.trim().to_string());
                }
            }
            None
        };
        let Some(display) = read_val("DisplayName") else {
            continue;
        };
        let lower_display = display.to_ascii_lowercase();
        if !lower_display.contains("clash verge") && !lower_display.contains("clash.verge") {
            continue;
        }
        for field in ["InstallLocation", "DisplayIcon", "UninstallString"] {
            if let Some(raw) = read_val(field) {
                let cleaned = raw.trim().trim_matches('"');
                if cleaned.is_empty() {
                    continue;
                }
                let lower = cleaned.to_ascii_lowercase();
                if let Some(exe_idx) = lower.find(".exe") {
                    let exe_path = &cleaned[..exe_idx + 4];
                    if let Some(parent) = Path::new(exe_path).parent() {
                        dirs.push(parent.to_path_buf());
                    }
                } else {
                    dirs.push(PathBuf::from(cleaned));
                }
            }
        }
    }
    dirs
}

#[cfg(not(windows))]
fn discover_clash_verge_registry_dirs() -> Vec<PathBuf> {
    Vec::new()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MihomoValidation {
    pub ok: bool,
    pub version: Option<String>,
    pub message: Option<String>,
}

pub fn validate_mihomo_version_output(status_ok: bool, output: &str) -> MihomoValidation {
    let trimmed = output.trim();
    if !status_ok {
        return MihomoValidation {
            ok: false,
            version: None,
            message: Some(if trimmed.is_empty() {
                "版本检查返回非零退出码".into()
            } else {
                trimmed.to_string()
            }),
        };
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.contains("mihomo") && !lower.contains("clash meta") {
        return MihomoValidation {
            ok: false,
            version: None,
            message: Some("文件没有返回可识别的 Mihomo 版本信息".into()),
        };
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed).to_string();
    MihomoValidation {
        ok: true,
        version: Some(first_line),
        message: None,
    }
}

pub fn validate_mihomo_executable(executable: &Path) -> MihomoValidation {
    let mut cmd = Command::new(executable);
    cmd.arg("-v");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            validate_mihomo_version_output(out.status.success(), &combined)
        }
        Err(err) => MihomoValidation {
            ok: false,
            version: None,
            message: Some(err.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locates_configured_and_platform_mihomo_paths_and_validates_output() {
        let mac = platform_install_directories("darwin", &HashMap::new(), Some("/Users/keeper"));
        assert!(mac
            .iter()
            .any(|p| p.to_string_lossy().contains("Clash Verge.app")));
        assert!(mac
            .iter()
            .any(|p| p.to_string_lossy().contains("/opt/homebrew/bin")));

        let linux = platform_install_directories("linux", &HashMap::new(), Some("/home/keeper"));
        assert!(linux
            .iter()
            .any(|p| p.to_string_lossy().contains("/usr/local/bin")));

        let root = std::env::temp_dir().join(format!("keeper-locator-{}", uuid::Uuid::new_v4()));
        let bin_name = if cfg!(windows) {
            "mihomo.exe"
        } else {
            "mihomo"
        };
        let custom_dir = root.join("My Clash Verge").join("resources");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let exe = custom_dir.join(bin_name);
        std::fs::write(&exe, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let found = find_mihomo_executable(&LocateMihomoOptions {
            configured_path: None,
            configured_install_dir: Some(&format!("\"{}\"", root.join("My Clash Verge").display())),
            data_root: None,
            resource_root: &root,
            env: HashMap::new(),
            registry_install_dirs: Some(Vec::new()),
            platform: current_platform_name(),
        });
        assert_eq!(found.as_deref(), Some(exe.as_path()));

        // 未显式指定内核时，数据目录 `bin/mihomo` 覆盖优先于只读资源目录 `bin/mihomo`
        let data_dir = root.join("data-root");
        let res_dir = root.join("resource-root");
        std::fs::create_dir_all(data_dir.join("bin")).unwrap();
        std::fs::create_dir_all(res_dir.join("bin")).unwrap();
        let data_bin = data_dir.join("bin").join(bin_name);
        let res_bin = res_dir.join("bin").join(bin_name);
        std::fs::write(&data_bin, b"data-stub").unwrap();
        std::fs::write(&res_bin, b"res-stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&res_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let override_found = find_mihomo_executable(&LocateMihomoOptions {
            configured_path: None,
            configured_install_dir: None,
            data_root: Some(&data_dir),
            resource_root: &res_dir,
            env: HashMap::new(),
            registry_install_dirs: Some(Vec::new()),
            platform: current_platform_name(),
        });
        assert_eq!(override_found.as_deref(), Some(data_bin.as_path()));

        // 数据目录无覆盖时回落到资源目录
        let empty_data_dir = root.join("empty-data-root");
        std::fs::create_dir_all(&empty_data_dir).unwrap();
        let fallback_found = find_mihomo_executable(&LocateMihomoOptions {
            configured_path: None,
            configured_install_dir: None,
            data_root: Some(&empty_data_dir),
            resource_root: &res_dir,
            env: HashMap::new(),
            registry_install_dirs: Some(Vec::new()),
            platform: current_platform_name(),
        });
        assert_eq!(fallback_found.as_deref(), Some(res_bin.as_path()));

        let ok = validate_mihomo_version_output(true, "Mihomo Meta v1.19.21 windows amd64");
        assert!(ok.ok);
        let bad = validate_mihomo_version_output(true, "Other Tool 1.0");
        assert!(!bad.ok);

        let _ = std::fs::remove_dir_all(&root);
    }
}
