//! 本机 Chrome Profile 扫描与分阶段安全导入（对齐 `src/chromeProfileImport.js`）。
//!
//! 关键特性：
//! - 扫描时检测运行锁（`lockfile` / `SingletonLock` / `Network/Cookies` / LevelDB `LOCK`）；
//! - 识别 `os_crypt` DPAPI / App-Bound Encryption、代理扩展（解析 `_locales` + 已知代理扩展名）、同步状态（`gaiaId` SHA-256 Base64）；
//! - 导入时先在 `{data_dir}/.importing/` 临时区复制（按选项跳过缓存/会话），写出裁剪后的 `Local State` 并应用 WebRTC 防漏策略，
//!   复核锁未变后原子移入 `{data_dir}/temporary-windows/{id}` 并落库提交；任一失败清理临时目录。

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::browser::profile_prefs::apply_webrtc_profile_policy;
use crate::dto::{
    ChromeProfileCandidateDto, ChromeProfileImportFailureDto, ChromeProfileImportImportedDto,
    ChromeProfileImportItemInput, ChromeProfileImportResultDto, ChromeProfileProxyExtensionDto,
    ChromeProfileScanResultDto,
};
use crate::error::{codes, CoreError};
use crate::storage::repository::now_iso;

const EXCLUDED_PROFILE_NAMES: &[&str] = &["system profile", "guest profile"];

const ALWAYS_SKIP_NAMES: &[&str] = &[
    "singletonlock",
    "singletoncookie",
    "singletonsocket",
    "lockfile",
    "lock",
    "devtoolsactiveport",
    "runningchromeversion",
    "crashpad",
    "browsermetrics",
];

const PROFILE_CACHE_PATHS: &[&[&str]] = &[
    &["cache"],
    &["code cache"],
    &["gpucache"],
    &["dawngraphitecache"],
    &["dawnwebgpucache"],
    &["grshadercache"],
    &["shadercache"],
];

const SESSION_PATHS: &[&[&str]] = &[
    &["sessions"],
    &["current session"],
    &["current tabs"],
    &["last session"],
    &["last tabs"],
];

const PROFILE_ARTIFACT_CANDIDATES: &[&[&str]] = &[
    &["Preferences"],
    &["Secure Preferences"],
    &["Bookmarks"],
    &["History"],
    &["Network", "Cookies"],
    &["Cookies"],
    &["Web Data"],
];

fn known_proxy_extension_name(ext_id: &str) -> Option<&'static str> {
    match ext_id {
        "padekgcemlokbadohgkifijomclgjgif" => Some("Proxy SwitchyOmega"),
        "pfnededegaaopdmhkdmcofjmoldfiped" => Some("Proxy SwitchyOmega 3 (ZeroOmega)"),
        "fihnjjcciajhdojfnbdddfaoknhalnja" => Some("Proxy Switcher"),
        _ => None,
    }
}

pub fn default_chrome_user_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local)
                    .join("Google")
                    .join("Chrome")
                    .join("User Data");
            }
        }
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Default".into());
        PathBuf::from(home)
            .join("AppData")
            .join("Local")
            .join("Google")
            .join("Chrome")
            .join("User Data")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("Google")
            .join("Chrome")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("google-chrome");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        PathBuf::from(home).join(".config").join("google-chrome")
    }
}

pub fn assert_safe_directory_name(name: &str) -> Result<&str, CoreError> {
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains(':')
    {
        return Err(CoreError::validation(format!(
            "无效的 Chrome Profile 目录名：{name}"
        )));
    }
    Ok(name)
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn read_json_object_quietly(path: &Path) -> Option<Map<String, Value>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn should_skip_always(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ALWAYS_SKIP_NAMES.contains(&lower.as_str()) || lower.ends_with(".tmp")
}

fn matches_prefix(parts_lower: &[String], prefixes: &[&[&str]]) -> bool {
    prefixes.iter().any(|prefix| {
        parts_lower.len() >= prefix.len()
            && prefix
                .iter()
                .enumerate()
                .all(|(i, seg)| parts_lower[i] == *seg)
    })
}

fn compare_profile_dirs(left: &str, right: &str) -> std::cmp::Ordering {
    if left == right {
        return std::cmp::Ordering::Equal;
    }
    if left == "Default" {
        return std::cmp::Ordering::Less;
    }
    if right == "Default" {
        return std::cmp::Ordering::Greater;
    }
    let parse_profile_num = |s: &str| -> Option<u32> {
        let rest = s
            .strip_prefix("Profile ")
            .or_else(|| s.strip_prefix("profile "))?;
        rest.parse::<u32>().ok()
    };
    match (parse_profile_num(left), parse_profile_num(right)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase()),
    }
}

#[derive(Default)]
struct ProfileSizeStats {
    total_bytes: u64,
    without_cache_bytes: u64,
    cache_bytes: u64,
}

fn stat_profile_tree(profile_path: &Path) -> ProfileSizeStats {
    let mut stats = ProfileSizeStats::default();
    let mut stack: Vec<(PathBuf, Vec<String>, bool)> =
        vec![(profile_path.to_path_buf(), vec![], false)];
    while let Some((dir, parts_lower, in_cache)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if should_skip_always(&name) {
                continue;
            }
            let mut next_parts = parts_lower.clone();
            next_parts.push(name.to_ascii_lowercase());
            let next_in_cache = in_cache || matches_prefix(&next_parts, PROFILE_CACHE_PATHS);
            let full = entry.path();
            if ft.is_dir() {
                stack.push((full, next_parts, next_in_cache));
            } else if ft.is_file() {
                if let Ok(meta) = fs::symlink_metadata(&full) {
                    let size = meta.len();
                    stats.total_bytes = stats.total_bytes.saturating_add(size);
                    if next_in_cache {
                        stats.cache_bytes = stats.cache_bytes.saturating_add(size);
                    } else {
                        stats.without_cache_bytes = stats.without_cache_bytes.saturating_add(size);
                    }
                }
            }
        }
    }
    stats
}

fn is_lock_io_error(err: &std::io::Error) -> bool {
    if matches!(err.kind(), std::io::ErrorKind::PermissionDenied) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_SHARING_VIOLATION (32) / ERROR_LOCK_VIOLATION (33)
        if matches!(err.raw_os_error(), Some(32 | 33 | 5)) {
            return true;
        }
    }
    #[cfg(unix)]
    {
        if matches!(
            err.raw_os_error(),
            Some(libc::EBUSY | libc::EACCES | libc::EPERM)
        ) {
            return true;
        }
    }
    false
}

fn try_open_lock_probe(path: &Path, write: bool) -> bool {
    let mut opts = OpenOptions::new();
    opts.read(true);
    if write {
        opts.write(true);
    }
    match opts.open(path) {
        Ok(_) => false,
        Err(err) => is_lock_io_error(&err),
    }
}

pub fn detect_chrome_lock(user_data_dir: &Path, directories: &[String]) -> Option<String> {
    let lockfile = user_data_dir.join("lockfile");
    if let Ok(meta) = fs::symlink_metadata(&lockfile) {
        if meta.is_file() && !meta.file_type().is_symlink() && try_open_lock_probe(&lockfile, true)
        {
            return Some(
                "检测到 Google Chrome 正在运行（lockfile 已锁定），请完全关闭 Chrome（含系统托盘后台进程）后重试".into(),
            );
        }
    }

    let singleton = user_data_dir.join("SingletonLock");
    if let Ok(meta) = fs::symlink_metadata(&singleton) {
        if meta.file_type().is_symlink() {
            let locked = fs::read_link(&singleton)
                .ok()
                .and_then(|target| {
                    let s = target.to_string_lossy();
                    let pid = s.rsplit('-').next()?.parse::<i32>().ok()?;
                    Some(is_pid_alive(pid))
                })
                .unwrap_or(true);
            if locked {
                return Some(
                    "检测到 Google Chrome 正在运行（SingletonLock），请完全关闭 Chrome 后重试"
                        .into(),
                );
            }
        } else if meta.is_file() && (!cfg!(windows) || try_open_lock_probe(&singleton, true)) {
            return Some(
                "检测到 Google Chrome 正在运行（SingletonLock），请完全关闭 Chrome 后重试".into(),
            );
        }
    }

    for dir in directories {
        let profile_path = user_data_dir.join(dir);
        let probes = [
            (profile_path.join("Network").join("Cookies"), false),
            (profile_path.join("Cookies"), false),
            (
                profile_path
                    .join("Local Storage")
                    .join("leveldb")
                    .join("LOCK"),
                true,
            ),
            (profile_path.join("LOCK"), true),
        ];
        for (probe_path, write) in probes {
            let Ok(meta) = fs::symlink_metadata(&probe_path) else {
                continue;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                continue;
            }
            if try_open_lock_probe(&probe_path, write) {
                return Some(format!(
                    "检测到 Profile「{dir}」正被 Google Chrome 占用，请完全关闭 Chrome（含托盘后台进程）后重试"
                ));
            }
        }
    }

    None
}

fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) 仅探测进程存在性。
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            true
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn resolve_localized_extension_name(
    raw_name: Option<&str>,
    version_dir: Option<&Path>,
    ext_id: &str,
) -> String {
    let Some(trimmed) = raw_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return known_proxy_extension_name(ext_id)
            .unwrap_or(ext_id)
            .to_string();
    };
    if let Some(key) = trimmed
        .strip_prefix("__MSG_")
        .and_then(|s| s.strip_suffix("__"))
    {
        let key_lower = key.to_ascii_lowercase();
        if let Some(vdir) = version_dir {
            for locale_dir in ["zh_CN", "zh", "en", "en_US"] {
                let msg_path = vdir.join("_locales").join(locale_dir).join("messages.json");
                if let Some(messages) = read_json_object_quietly(&msg_path) {
                    for (k, entry) in messages {
                        if k.to_ascii_lowercase() == key_lower {
                            if let Some(msg) = entry
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                return msg.to_string();
                            }
                        }
                    }
                }
            }
        }
        return known_proxy_extension_name(ext_id)
            .unwrap_or(ext_id)
            .to_string();
    }
    trimmed.to_string()
}

fn has_proxy_permission(
    manifest: Option<&Map<String, Value>>,
    setting: &Map<String, Value>,
) -> bool {
    let contains_proxy = |v: Option<&Value>| {
        v.and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some("proxy")))
    };
    contains_proxy(manifest.and_then(|m| m.get("permissions")))
        || contains_proxy(setting.get("active_permissions").and_then(|p| p.get("api")))
        || contains_proxy(
            setting
                .get("granted_permissions")
                .and_then(|p| p.get("api")),
        )
}

fn latest_extension_version_dir(ext_root: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<String> = fs::read_dir(ext_root)
        .ok()?
        .flatten()
        .filter(|e| {
            e.file_type()
                .map(|ft| ft.is_dir() && !ft.is_symlink())
                .unwrap_or(false)
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    dirs.sort_by(|a, b| b.cmp(a));
    dirs.into_iter().next().map(|name| ext_root.join(name))
}

pub fn detect_proxy_extensions(
    profile_path: &Path,
    prefs: Option<&Map<String, Value>>,
    secure_prefs: Option<&Map<String, Value>>,
) -> Vec<ChromeProfileProxyExtensionDto> {
    let mut settings_map: HashMap<String, Map<String, Value>> = HashMap::new();
    for source in [
        prefs
            .and_then(|p| p.get("extensions"))
            .and_then(|e| e.get("settings"))
            .and_then(Value::as_object),
        secure_prefs
            .and_then(|p| p.get("extensions"))
            .and_then(|e| e.get("settings"))
            .and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    {
        for (ext_id, val) in source {
            if let Some(obj) = val.as_object() {
                let entry = settings_map.entry(ext_id.clone()).or_default();
                for (k, v) in obj {
                    entry.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let ext_root = profile_path.join("Extensions");
    if is_real_directory(&ext_root) {
        if let Ok(entries) = fs::read_dir(&ext_root) {
            for entry in entries.flatten() {
                if entry
                    .file_type()
                    .map(|ft| ft.is_dir() && !ft.is_symlink())
                    .unwrap_or(false)
                {
                    let ext_id = entry.file_name().to_string_lossy().into_owned();
                    settings_map.entry(ext_id).or_default();
                }
            }
        }
    }

    let mut found = Vec::new();
    for (ext_id, setting) in &settings_map {
        if matches!(setting.get("state").and_then(Value::as_i64), Some(0 | 2)) {
            continue;
        }
        if setting
            .get("disable_reasons")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            continue;
        }
        if setting
            .get("was_installed_by_default")
            .and_then(Value::as_bool)
            == Some(true)
            && setting.get("from_webstore").and_then(Value::as_bool) != Some(true)
            && !setting.contains_key("manifest")
        {
            continue;
        }

        let mut version_dir: Option<PathBuf> = None;
        if let Some(p) = setting
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let candidate = PathBuf::from(p);
            let resolved = if candidate.is_absolute() {
                candidate
            } else {
                ext_root.join(candidate)
            };
            if is_real_directory(&resolved) {
                version_dir = Some(resolved);
            }
        }
        if version_dir.is_none() {
            let candidate_root = ext_root.join(ext_id);
            if is_real_directory(&candidate_root) {
                version_dir = latest_extension_version_dir(&candidate_root);
            }
        }

        let disk_manifest = version_dir
            .as_deref()
            .and_then(|d| read_json_object_quietly(&d.join("manifest.json")));
        let manifest_ref = disk_manifest
            .as_ref()
            .or_else(|| setting.get("manifest").and_then(Value::as_object));
        if !has_proxy_permission(manifest_ref, setting) {
            continue;
        }

        let raw_name = manifest_ref
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .or_else(|| {
                setting
                    .get("manifest")
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str)
            });
        let name = resolve_localized_extension_name(raw_name, version_dir.as_deref(), ext_id);
        found.push(ChromeProfileProxyExtensionDto {
            id: ext_id.chars().take(128).collect(),
            name: name.chars().take(200).collect(),
        });
    }

    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

pub fn has_enabled_proxy_extensions_in_profile(window_profile_dir: &Path) -> bool {
    let default_dir = window_profile_dir.join("Default");
    if !is_real_directory(&default_dir) {
        return false;
    }
    let prefs = read_json_object_quietly(&default_dir.join("Preferences"));
    let secure_prefs = read_json_object_quietly(&default_dir.join("Secure Preferences"));
    !detect_proxy_extensions(&default_dir, prefs.as_ref(), secure_prefs.as_ref()).is_empty()
}

fn resolve_primary_account(prefs: Option<&Map<String, Value>>) -> Option<&Map<String, Value>> {
    let prefs = prefs?;
    let primary_id = prefs
        .get("google")
        .and_then(|g| g.get("services"))
        .and_then(|s| s.get("account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let info = prefs.get("account_info")?.as_array()?;
    info.iter().filter_map(Value::as_object).find(|entry| {
        entry.get("account_id").and_then(Value::as_str) == Some(primary_id)
            || entry.get("gaia").and_then(Value::as_str) == Some(primary_id)
            || entry.get("email").and_then(Value::as_str) == Some(primary_id)
    })
}

pub fn gaia_id_hash_base64(gaia_id: &str) -> String {
    let digest = Sha256::digest(gaia_id.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

pub fn detect_sync_state(
    prefs: Option<&Map<String, Value>>,
    email: Option<&str>,
    gaia_id: Option<&str>,
) -> &'static str {
    let primary = resolve_primary_account(prefs);
    let primary_gaia = primary
        .and_then(|p| p.get("gaia").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| gaia_id.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| {
            prefs
                .and_then(|p| p.get("google"))
                .and_then(|g| g.get("services"))
                .and_then(|s| s.get("account_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            primary
                .and_then(|p| p.get("account_id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let has_email = email.map(str::trim).is_some_and(|s| !s.is_empty());
    if !has_email && primary_gaia.is_none() {
        return "disabled";
    }
    let Some(prefs) = prefs else {
        return "unknown";
    };
    let Some(sync) = prefs.get("sync").and_then(Value::as_object) else {
        return "unknown";
    };
    if sync.get("suppress_start").and_then(Value::as_bool) == Some(true) {
        return "disabled";
    }
    if sync.get("keep_everything_synced").and_then(Value::as_bool) == Some(true)
        || sync.get("requested").and_then(Value::as_bool) == Some(true)
        || sync.get("has_setup_completed").and_then(Value::as_bool) == Some(true)
    {
        return "enabled";
    }

    let mut gaia_ids = HashSet::new();
    for cand in [
        primary.and_then(|p| p.get("gaia").and_then(Value::as_str)),
        gaia_id,
        prefs
            .get("google")
            .and_then(|g| g.get("services"))
            .and_then(|s| s.get("account_id"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        let t = cand.trim();
        if !t.is_empty() {
            gaia_ids.insert(t.to_string());
        }
    }

    if let Some(per_account) = sync
        .get("selected_types_per_account")
        .and_then(Value::as_object)
    {
        for gid in gaia_ids {
            let key = gaia_id_hash_base64(&gid);
            if let Some(types_obj) = per_account.get(&key).and_then(Value::as_object) {
                if types_obj.values().any(|v| v.as_bool() == Some(true)) {
                    return "enabled";
                }
            }
        }
    }
    "unknown"
}

pub fn build_sanitized_local_state(
    source_local_state: Option<&Map<String, Value>>,
    source_directory: &str,
    fallback_name: Option<&str>,
) -> Value {
    let mut result = Map::new();
    if let Some(src) = source_local_state {
        if let Some(os_crypt) = src.get("os_crypt").filter(|v| v.is_object()) {
            result.insert("os_crypt".into(), os_crypt.clone());
        }
    }
    let mut entry = source_local_state
        .and_then(|s| s.get("profile"))
        .and_then(|p| p.get("info_cache"))
        .and_then(|c| c.get(source_directory))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(name) = fallback_name.filter(|s| !s.is_empty()) {
        if !entry.contains_key("name") {
            entry.insert("name".into(), Value::String(name.to_string()));
        }
    }
    result.insert(
        "profile".into(),
        json!({
            "info_cache": { "Default": Value::Object(entry) },
            "last_used": "Default",
            "last_active_profiles": ["Default"],
            "profiles_order": ["Default"],
        }),
    );
    result.insert(
        "browser".into(),
        json!({ "show_profile_picker_on_startup": false }),
    );
    Value::Object(result)
}

fn is_profile_directory(profile_path: &Path) -> bool {
    if !is_real_directory(profile_path) {
        return false;
    }
    PROFILE_ARTIFACT_CANDIDATES.iter().any(|segments| {
        let mut p = profile_path.to_path_buf();
        for seg in *segments {
            p.push(seg);
        }
        fs::symlink_metadata(&p)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
    })
}

fn normalize_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy().into_owned();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ka = normalize_path_key(a);
    let kb = normalize_path_key(b);
    let sep = std::path::MAIN_SEPARATOR;
    ka == kb || ka.starts_with(&format!("{kb}{sep}")) || kb.starts_with(&format!("{ka}{sep}"))
}

fn available_disk_bytes(target_path: &Path) -> Option<u64> {
    let mut cur = target_path.to_path_buf();
    while !cur.exists() {
        cur = cur.parent()?.to_path_buf();
    }
    let dir = if cur.is_dir() {
        cur
    } else {
        cur.parent()?.to_path_buf()
    };

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_bytes: u64 = 0;
        // SAFETY: `wide` is null-terminated UTF-16 path; output pointer is valid stack memory.
        let ok = unsafe {
            GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_bytes), None, None)
        };
        ok.ok().map(|()| free_bytes)
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cstr = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cstr.as_ptr(), &mut stat) };
        if rc == 0 {
            Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
        } else {
            None
        }
    }
}

fn required_free_bytes(total_bytes: u64) -> u64 {
    let margin = (total_bytes / 10).max(50 * 1024 * 1024);
    total_bytes.saturating_add(margin)
}

#[derive(Debug, Clone)]
pub struct ImportedChromeSourceRef {
    pub user_data_dir: String,
    pub directory: String,
}

/// 扫描本机（或用户指定）Chrome User Data 目录下的全部可导入 Profile。
pub fn scan_chrome_user_data_sync(
    user_data_dir: Option<&str>,
    data_root: &Path,
    existing_sources: &[ImportedChromeSourceRef],
) -> ChromeProfileScanResultDto {
    let resolved_dir = match user_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => PathBuf::from(custom),
        None => default_chrome_user_data_dir(),
    };
    let resolved_dir = if resolved_dir.is_absolute() {
        resolved_dir
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&resolved_dir))
            .unwrap_or(resolved_dir)
    };
    let available_bytes = available_disk_bytes(data_root).map(|b| b as f64);

    if !is_real_directory(&resolved_dir) {
        return ChromeProfileScanResultDto {
            user_data_dir: Some(resolved_dir.to_string_lossy().into_owned()),
            exists: false,
            has_local_state: false,
            has_os_crypt: false,
            has_dpapi_key: false,
            has_app_bound_encryption: false,
            chrome_running: false,
            lock_reason: None,
            available_bytes,
            profiles: Vec::new(),
        };
    }

    let local_state = read_json_object_quietly(&resolved_dir.join("Local State"));
    let has_local_state = local_state.is_some();
    let os_crypt = local_state
        .as_ref()
        .and_then(|ls| ls.get("os_crypt"))
        .and_then(Value::as_object);
    let has_dpapi_key = os_crypt
        .and_then(|o| o.get("encrypted_key"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_app_bound_encryption = os_crypt
        .and_then(|o| o.get("app_bound_encrypted_key"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_os_crypt = has_dpapi_key || has_app_bound_encryption;

    let info_cache = local_state
        .as_ref()
        .and_then(|ls| ls.get("profile"))
        .and_then(|p| p.get("info_cache"))
        .and_then(Value::as_object);

    let mut candidate_dirs: HashSet<String> = HashSet::new();
    if let Some(cache) = info_cache {
        for key in cache.keys() {
            if EXCLUDED_PROFILE_NAMES.contains(&key.to_ascii_lowercase().as_str()) {
                continue;
            }
            if assert_safe_directory_name(key).is_ok() {
                candidate_dirs.insert(key.clone());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&resolved_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            if EXCLUDED_PROFILE_NAMES.contains(&lower.as_str()) {
                continue;
            }
            let is_standard = lower == "default"
                || lower.strip_prefix("profile ").is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                });
            if is_standard {
                candidate_dirs.insert(name);
            }
        }
    }

    let mut valid_dirs: Vec<String> = candidate_dirs
        .into_iter()
        .filter(|dir| is_profile_directory(&resolved_dir.join(dir)))
        .collect();
    valid_dirs.sort_by(|a, b| compare_profile_dirs(a, b));

    let lock_reason = detect_chrome_lock(&resolved_dir, &valid_dirs);

    let source_root_key = normalize_path_key(&resolved_dir);
    let mut imported_counts: HashMap<String, u32> = HashMap::new();
    for src in existing_sources {
        if normalize_path_key(Path::new(&src.user_data_dir)) == source_root_key {
            let key = if cfg!(windows) {
                src.directory.to_ascii_lowercase()
            } else {
                src.directory.clone()
            };
            *imported_counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut profiles = Vec::with_capacity(valid_dirs.len());
    for dir in valid_dirs {
        let profile_path = resolved_dir.join(&dir);
        let info = info_cache
            .and_then(|c| c.get(&dir))
            .and_then(Value::as_object);
        let prefs = read_json_object_quietly(&profile_path.join("Preferences"));
        let secure_prefs = read_json_object_quietly(&profile_path.join("Secure Preferences"));
        let display_name = info
            .and_then(|i| i.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                info.and_then(|i| i.get("shortcut_name").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                prefs
                    .as_ref()
                    .and_then(|p| p.get("profile"))
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&dir);
        let primary_account = resolve_primary_account(prefs.as_ref());
        let email = info
            .and_then(|i| i.get("user_name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                primary_account
                    .and_then(|a| a.get("email").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let gaia_name = info
            .and_then(|i| i.get("gaia_name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                primary_account
                    .and_then(|a| a.get("full_name").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let has_cookies = profile_path.join("Network").join("Cookies").is_file()
            || profile_path.join("Cookies").is_file();
        let size_stats = stat_profile_tree(&profile_path);
        let proxy_extensions =
            detect_proxy_extensions(&profile_path, prefs.as_ref(), secure_prefs.as_ref());
        let gaia_id = info.and_then(|i| i.get("gaia_id").and_then(Value::as_str));
        let sync_state = detect_sync_state(prefs.as_ref(), email, gaia_id);
        let count_key = if cfg!(windows) {
            dir.to_ascii_lowercase()
        } else {
            dir.clone()
        };

        let display_name_owned: String = display_name.chars().take(200).collect();
        profiles.push(ChromeProfileCandidateDto {
            directory: dir,
            display_name: display_name_owned,
            email: email.map(|e| e.chars().take(256).collect()),
            gaia_name: gaia_name.map(|g| g.chars().take(200).collect()),
            total_bytes: size_stats.total_bytes as f64,
            without_cache_bytes: size_stats.without_cache_bytes as f64,
            cache_bytes: size_stats.cache_bytes as f64,
            has_cookies,
            has_sync: sync_state == "enabled",
            sync_state: sync_state.to_string(),
            proxy_extensions,
            already_imported_count: imported_counts.get(&count_key).copied().unwrap_or(0),
        });
    }

    ChromeProfileScanResultDto {
        user_data_dir: Some(resolved_dir.to_string_lossy().into_owned()),
        exists: true,
        has_local_state,
        has_os_crypt,
        has_dpapi_key,
        has_app_bound_encryption,
        chrome_running: lock_reason.is_some(),
        lock_reason,
        available_bytes,
        profiles,
    }
}

pub struct PreparedImportSpec<T> {
    pub directory: String,
    pub name: String,
    pub normalized: T,
}

pub struct CommittedImportInput<T> {
    pub window_id: String,
    pub normalized: T,
    pub source_user_data_dir: String,
    pub source_directory: String,
    pub pending_proxy_extension_check: bool,
    pub imported_at: String,
}

fn copy_profile_tree_sync(
    source_dir: &Path,
    target_dir: &Path,
    skip_cache: bool,
    clear_sessions: bool,
    stopping: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(), CoreError> {
    fs::create_dir_all(target_dir)
        .map_err(|e| CoreError::internal(format!("创建目标 Profile 目录失败：{e}")))?;
    let mut stack: Vec<(PathBuf, PathBuf, Vec<String>)> =
        vec![(source_dir.to_path_buf(), target_dir.to_path_buf(), vec![])];

    while let Some((src, dst, parts_lower)) = stack.pop() {
        if stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "应用正在退出，已中止导入",
                false,
            ));
        }
        let entries = fs::read_dir(&src).map_err(|e| {
            if is_lock_io_error(&e) {
                CoreError::new(
                    codes::RESOURCE_BUSY,
                    "读取 Chrome Profile 失败：文件正被 Chrome 占用，请完全关闭 Chrome 后重试",
                    true,
                )
            } else {
                CoreError::internal(format!("读取源 Profile 目录失败：{e}"))
            }
        })?;
        for entry in entries {
            if stopping.load(Ordering::SeqCst) {
                return Err(CoreError::new(
                    codes::AGENT_DRAINING,
                    "应用正在退出，已中止导入",
                    false,
                ));
            }
            let entry = entry.map_err(|e| CoreError::internal(format!("遍历目录失败：{e}")))?;
            let ft = entry
                .file_type()
                .map_err(|e| CoreError::internal(format!("读取文件类型失败：{e}")))?;
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if should_skip_always(&name) {
                continue;
            }
            let mut next_parts = parts_lower.clone();
            next_parts.push(name.to_ascii_lowercase());
            if skip_cache && matches_prefix(&next_parts, PROFILE_CACHE_PATHS) {
                continue;
            }
            if clear_sessions && matches_prefix(&next_parts, SESSION_PATHS) {
                continue;
            }
            let src_path = src.join(&name);
            let dst_path = dst.join(&name);
            if ft.is_dir() {
                fs::create_dir_all(&dst_path)
                    .map_err(|e| CoreError::internal(format!("创建子目录失败：{e}")))?;
                stack.push((src_path, dst_path, next_parts));
            } else if ft.is_file() {
                let meta = fs::symlink_metadata(&src_path).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        CoreError::new(
                            codes::RESOURCE_BUSY,
                            format!(
                                "文件「{}」在复制期间发生变化或消失，请完全关闭 Google Chrome 后重试",
                                next_parts.join("/")
                            ),
                            true,
                        )
                    } else if is_lock_io_error(&e) {
                        CoreError::new(
                            codes::RESOURCE_BUSY,
                            format!(
                                "文件「{}」正被 Chrome 占用，请完全关闭 Google Chrome 后重试",
                                next_parts.join("/")
                            ),
                            true,
                        )
                    } else {
                        CoreError::internal(format!("读取源文件状态失败：{e}"))
                    }
                })?;
                if !meta.is_file() || meta.file_type().is_symlink() {
                    continue;
                }
                fs::copy(&src_path, &dst_path).map_err(|e| {
                    if is_lock_io_error(&e) {
                        CoreError::new(
                            codes::RESOURCE_BUSY,
                            format!(
                                "文件「{}」正被 Chrome 占用，请完全关闭 Google Chrome 后重试",
                                next_parts.join("/")
                            ),
                            true,
                        )
                    } else if e.kind() == std::io::ErrorKind::NotFound {
                        CoreError::new(
                            codes::RESOURCE_BUSY,
                            format!(
                                "文件「{}」在复制期间发生变化或消失，请完全关闭 Google Chrome 后重试",
                                next_parts.join("/")
                            ),
                            true,
                        )
                    } else {
                        CoreError::internal(format!("复制文件失败：{e}"))
                    }
                })?;
                on_bytes(meta.len());
            }
        }
    }
    Ok(())
}

/// 分阶段导入选中的 Chrome Profiles 到临时窗口（应在 `spawn_blocking` 中运行）。
#[allow(clippy::too_many_arguments)]
pub fn import_chrome_profiles_sync<T, FNormalize, FCommit, FProgress>(
    user_data_dir: Option<&str>,
    skip_cache: bool,
    clear_sessions: bool,
    items: &[ChromeProfileImportItemInput],
    data_root: &Path,
    profile_root: &Path,
    operation_id: &str,
    stopping: Arc<AtomicBool>,
    mut normalize_and_validate: FNormalize,
    mut commit_window: FCommit,
    mut on_progress: FProgress,
) -> Result<ChromeProfileImportResultDto, CoreError>
where
    FNormalize: FnMut(&ChromeProfileImportItemInput) -> Result<(String, T), CoreError>,
    FCommit: FnMut(CommittedImportInput<T>) -> Result<(), CoreError>,
    FProgress: FnMut(&str, String, f64),
{
    if items.is_empty() || items.len() > 50 {
        return Err(CoreError::validation(
            "请至少选择 1 个 Chrome Profile（单次最多 50 个）",
        ));
    }
    let resolved_source = match user_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => PathBuf::from(custom),
        None => default_chrome_user_data_dir(),
    };
    let resolved_source = if resolved_source.is_absolute() {
        resolved_source
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&resolved_source))
            .unwrap_or(resolved_source)
    };
    if !is_real_directory(&resolved_source) {
        return Err(CoreError::validation(format!(
            "未找到 Chrome 用户数据目录：{}",
            resolved_source.display()
        )));
    }
    if paths_overlap(&resolved_source, data_root) {
        return Err(CoreError::validation(
            "Chrome 用户数据目录不能与本应用数据目录互相包含",
        ));
    }

    let local_state = read_json_object_quietly(&resolved_source.join("Local State"));
    let has_app_bound_encryption = local_state
        .as_ref()
        .and_then(|ls| ls.get("os_crypt"))
        .and_then(|o| o.get("app_bound_encrypted_key"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());

    struct Prepared<T> {
        directory: String,
        source_profile_path: PathBuf,
        name: String,
        normalized: T,
        estimated_bytes: u64,
        proxy_extensions: Vec<ChromeProfileProxyExtensionDto>,
        sync_state: String,
        has_sync: bool,
    }

    let mut prepared = Vec::with_capacity(items.len());
    for item in items {
        let dir = assert_safe_directory_name(&item.directory)?.to_string();
        let source_profile_path = resolved_source.join(&dir);
        if !is_profile_directory(&source_profile_path) {
            return Err(CoreError::validation(format!(
                "源目录中不存在有效的 Chrome Profile：{dir}"
            )));
        }
        let (name, normalized) = normalize_and_validate(item)?;
        let prefs = read_json_object_quietly(&source_profile_path.join("Preferences"));
        let secure_prefs =
            read_json_object_quietly(&source_profile_path.join("Secure Preferences"));
        let size_stats = stat_profile_tree(&source_profile_path);
        let estimated_bytes = if skip_cache {
            size_stats.without_cache_bytes
        } else {
            size_stats.total_bytes
        };
        let proxy_extensions =
            detect_proxy_extensions(&source_profile_path, prefs.as_ref(), secure_prefs.as_ref());
        let info = local_state
            .as_ref()
            .and_then(|ls| ls.get("profile"))
            .and_then(|p| p.get("info_cache"))
            .and_then(|c| c.get(&dir))
            .and_then(Value::as_object);
        let primary = resolve_primary_account(prefs.as_ref());
        let email = info
            .and_then(|i| i.get("user_name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                primary
                    .and_then(|a| a.get("email").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let gaia_id = info.and_then(|i| i.get("gaia_id").and_then(Value::as_str));
        let sync_state = detect_sync_state(prefs.as_ref(), email, gaia_id).to_string();
        prepared.push(Prepared {
            directory: dir,
            source_profile_path,
            name,
            normalized,
            estimated_bytes,
            proxy_extensions,
            has_sync: sync_state == "enabled",
            sync_state,
        });
    }

    let unique_dirs: Vec<String> = {
        let mut set = HashSet::new();
        prepared
            .iter()
            .filter(|p| set.insert(p.directory.clone()))
            .map(|p| p.directory.clone())
            .collect()
    };
    if let Some(reason) = detect_chrome_lock(&resolved_source, &unique_dirs) {
        return Err(CoreError::new(codes::RESOURCE_BUSY, reason, true));
    }

    let total_bytes: u64 = prepared.iter().map(|p| p.estimated_bytes).sum();
    if let Some(avail) = available_disk_bytes(data_root) {
        let required = required_free_bytes(total_bytes);
        if avail < required {
            return Err(CoreError::validation(format!(
                "目标磁盘可用空间不足：预计需要 {} MB，当前可用 {} MB",
                required.div_ceil(1024 * 1024),
                avail / (1024 * 1024)
            )));
        }
    }

    let safe_op_id: String = operation_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let importing_root = data_root.join(".importing");
    let staging_root = importing_root.join(format!(
        "chrome-import-{}",
        if safe_op_id.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            safe_op_id
        }
    ));
    fs::create_dir_all(&staging_root)
        .map_err(|e| CoreError::internal(format!("创建导入暂存目录失败：{e}")))?;
    fs::create_dir_all(profile_root)
        .map_err(|e| CoreError::internal(format!("创建临时窗口目录失败：{e}")))?;

    let mut imported = Vec::new();
    let mut failed = Vec::new();
    let mut copied_bytes: u64 = 0;
    let total_count = prepared.len();
    let source_display = resolved_source.to_string_lossy().into_owned();

    let run_result: Result<(), CoreError> = (|| {
        for (index, item) in prepared.into_iter().enumerate() {
            if stopping.load(Ordering::SeqCst) {
                return Err(CoreError::new(
                    codes::AGENT_DRAINING,
                    "应用正在退出，已中止导入",
                    false,
                ));
            }
            let window_id = format!("tmp_{}", Uuid::new_v4());
            let staged_window_dir = staging_root.join(&window_id);
            let staged_default_dir = staged_window_dir.join("Default");
            let final_window_dir = profile_root.join(&window_id);
            let mut promoted = false;

            let initial_ratio = if total_bytes > 0 {
                (copied_bytes as f64 / total_bytes as f64).min(0.99)
            } else {
                (index as f64 / total_count.max(1) as f64).min(0.99)
            };
            on_progress(
                "importing",
                format!(
                    "正在导入 {}/{total_count}：{}（{}）",
                    index + 1,
                    item.name,
                    item.directory
                ),
                initial_ratio,
            );

            let item_res: Result<(), CoreError> = (|| {
                if let Some(reason) =
                    detect_chrome_lock(&resolved_source, std::slice::from_ref(&item.directory))
                {
                    return Err(CoreError::new(codes::RESOURCE_BUSY, reason, true));
                }

                let mut last_bytes_report = copied_bytes;
                copy_profile_tree_sync(
                    &item.source_profile_path,
                    &staged_default_dir,
                    skip_cache,
                    clear_sessions,
                    &stopping,
                    &mut |delta| {
                        copied_bytes = copied_bytes.saturating_add(delta);
                        if copied_bytes.saturating_sub(last_bytes_report) >= 2 * 1024 * 1024 {
                            last_bytes_report = copied_bytes;
                            let ratio = if total_bytes > 0 {
                                (copied_bytes as f64 / total_bytes as f64).min(0.99)
                            } else {
                                0.5
                            };
                            on_progress(
                                "importing",
                                format!(
                                    "正在导入 {}/{total_count}：{}（{}）",
                                    index + 1,
                                    item.name,
                                    item.directory
                                ),
                                ratio,
                            );
                        }
                    },
                )?;

                let sanitized = build_sanitized_local_state(
                    local_state.as_ref(),
                    &item.directory,
                    Some(&item.name),
                );
                let serialized = serde_json::to_string(&sanitized)
                    .map_err(|e| CoreError::internal(format!("序列化 Local State 失败：{e}")))?;
                fs::write(staged_window_dir.join("Local State"), serialized)
                    .map_err(|e| CoreError::internal(format!("写入 Local State 失败：{e}")))?;

                apply_webrtc_profile_policy(&staged_window_dir)?;

                if let Some(reason) =
                    detect_chrome_lock(&resolved_source, std::slice::from_ref(&item.directory))
                {
                    return Err(CoreError::new(codes::RESOURCE_BUSY, reason, true));
                }

                fs::rename(&staged_window_dir, &final_window_dir)
                    .map_err(|e| CoreError::internal(format!("提交导入目录失败：{e}")))?;
                promoted = true;

                commit_window(CommittedImportInput {
                    window_id: window_id.clone(),
                    normalized: item.normalized,
                    source_user_data_dir: source_display.clone(),
                    source_directory: item.directory.clone(),
                    pending_proxy_extension_check: !item.proxy_extensions.is_empty(),
                    imported_at: now_iso(),
                })?;

                imported.push(ChromeProfileImportImportedDto {
                    directory: item.directory.clone(),
                    window_id: window_id.clone(),
                    name: item.name.clone(),
                    proxy_extensions: item.proxy_extensions,
                    has_sync: item.has_sync,
                    sync_state: item.sync_state,
                });
                Ok(())
            })();

            if let Err(err) = item_res {
                if err.code == codes::AGENT_DRAINING {
                    return Err(err);
                }
                if promoted {
                    let _ = fs::remove_dir_all(&final_window_dir);
                } else {
                    let _ = fs::remove_dir_all(&staged_window_dir);
                }
                failed.push(ChromeProfileImportFailureDto {
                    directory: item.directory,
                    name: item.name,
                    error: err.message,
                    code: err.code.to_string(),
                });
            }
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&staging_root);
    let _ = fs::remove_dir(&importing_root);

    run_result?;

    if imported.is_empty() && !failed.is_empty() {
        let first = &failed[0];
        let code = match first.code.as_str() {
            codes::RESOURCE_BUSY => codes::RESOURCE_BUSY,
            codes::VALIDATION_FAILED => codes::VALIDATION_FAILED,
            codes::PROXY_UNAVAILABLE => codes::PROXY_UNAVAILABLE,
            _ => codes::INTERNAL,
        };
        return Err(CoreError::new(
            code,
            first.error.clone(),
            code == codes::RESOURCE_BUSY,
        ));
    }

    let message = if failed.is_empty() {
        format!("成功导入 {} 个 Chrome Profile", imported.len())
    } else {
        format!(
            "已完成导入：成功 {} 个，失败 {} 个",
            imported.len(),
            failed.len()
        )
    };
    on_progress("completed", message, 1.0);

    Ok(ChromeProfileImportResultDto {
        user_data_dir: source_display,
        has_app_bound_encryption,
        total: total_count as u32,
        succeeded_count: imported.len() as u32,
        failed_count: failed.len() as u32,
        imported,
        failed,
    })
}
