//! 本机真实 Google Chrome / Microsoft Edge 可执行文件发现。
//!
//! 约束：
//! - 默认仅查找本机真实 Google Chrome，绝不自动下载或回退到 Chromium（缺失报 `CHROME_NOT_FOUND`）；
//! - 仅临时窗口显式选择 `edge` 时查找本机 Microsoft Edge（缺失报 `EDGE_NOT_FOUND`）。

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{codes, CoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum BrowserEngine {
    #[default]
    Chrome,
    Edge,
}

impl BrowserEngine {
    pub fn parse_optional(raw: Option<&str>) -> Result<Self, CoreError> {
        match raw.map(str::trim) {
            None | Some("") | Some("chrome") => Ok(Self::Chrome),
            Some("edge") => Ok(Self::Edge),
            Some(other) => Err(CoreError::validation(format!(
                "不支持的浏览器内核：{other}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Edge => "edge",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Chrome => "Google Chrome",
            Self::Edge => "Microsoft Edge",
        }
    }
}

pub fn chrome_executable_candidates() -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if let Ok(override_path) = std::env::var("GPT_ACCOUNT_TEST_CHROME") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            raw.push(PathBuf::from(trimmed));
        }
    }

    #[cfg(target_os = "windows")]
    {
        for env_key in [
            "ProgramFiles",
            "PROGRAMFILES",
            "ProgramFiles(x86)",
            "PROGRAMFILES(X86)",
            "LOCALAPPDATA",
        ] {
            if let Ok(base) = std::env::var(env_key) {
                let trimmed = base.trim();
                if !trimmed.is_empty() {
                    raw.push(
                        PathBuf::from(trimmed)
                            .join("Google")
                            .join("Chrome")
                            .join("Application")
                            .join("chrome.exe"),
                    );
                }
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if !dir.as_os_str().is_empty() {
                    raw.push(dir.join("chrome.exe"));
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        raw.push(PathBuf::from(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ));
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                raw.push(
                    PathBuf::from(trimmed)
                        .join("Applications")
                        .join("Google Chrome.app")
                        .join("Contents")
                        .join("MacOS")
                        .join("Google Chrome"),
                );
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if !dir.as_os_str().is_empty() {
                    raw.push(dir.join("google-chrome-stable"));
                    raw.push(dir.join("google-chrome"));
                }
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for fixed in [
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome",
            "/usr/local/bin/google-chrome-stable",
            "/usr/local/bin/google-chrome",
            "/opt/google/chrome/chrome",
        ] {
            raw.push(PathBuf::from(fixed));
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if !dir.as_os_str().is_empty() {
                    raw.push(dir.join("google-chrome-stable"));
                    raw.push(dir.join("google-chrome"));
                }
            }
        }
    }

    dedup_paths(raw)
}

pub fn edge_executable_candidates() -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if let Ok(override_path) = std::env::var("GPT_ACCOUNT_TEST_EDGE") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            raw.push(PathBuf::from(trimmed));
        }
    }

    #[cfg(target_os = "windows")]
    {
        for env_key in [
            "ProgramFiles(x86)",
            "PROGRAMFILES(X86)",
            "ProgramFiles",
            "PROGRAMFILES",
            "LOCALAPPDATA",
        ] {
            if let Ok(base) = std::env::var(env_key) {
                let trimmed = base.trim();
                if !trimmed.is_empty() {
                    raw.push(
                        PathBuf::from(trimmed)
                            .join("Microsoft")
                            .join("Edge")
                            .join("Application")
                            .join("msedge.exe"),
                    );
                }
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if !dir.as_os_str().is_empty() {
                    raw.push(dir.join("msedge.exe"));
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        raw.push(PathBuf::from(
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ));
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                raw.push(
                    PathBuf::from(trimmed)
                        .join("Applications")
                        .join("Microsoft Edge.app")
                        .join("Contents")
                        .join("MacOS")
                        .join("Microsoft Edge"),
                );
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if !dir.as_os_str().is_empty() {
                    raw.push(dir.join("microsoft-edge-stable"));
                    raw.push(dir.join("microsoft-edge"));
                }
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for fixed in [
            "/usr/bin/microsoft-edge-stable",
            "/usr/bin/microsoft-edge",
            "/usr/local/bin/microsoft-edge-stable",
            "/usr/local/bin/microsoft-edge",
            "/opt/microsoft/msedge/msedge",
        ] {
            raw.push(PathBuf::from(fixed));
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if !dir.as_os_str().is_empty() {
                    raw.push(dir.join("microsoft-edge-stable"));
                    raw.push(dir.join("microsoft-edge"));
                }
            }
        }
    }

    dedup_paths(raw)
}

pub fn find_chrome_executable() -> Result<PathBuf, CoreError> {
    chrome_executable_candidates()
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            CoreError::new(
                codes::CHROME_NOT_FOUND,
                "未找到本机已安装的 Google Chrome。请先安装正式版 Google Chrome（不回退 Chromium）。",
                false,
            )
        })
}

pub fn find_edge_executable() -> Result<PathBuf, CoreError> {
    edge_executable_candidates()
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            CoreError::new(
                codes::EDGE_NOT_FOUND,
                "未找到本机已安装的 Microsoft Edge。请先安装 Microsoft Edge 或切换为 Chrome 内核。",
                false,
            )
        })
}

pub fn find_browser_executable(engine: BrowserEngine) -> Result<PathBuf, CoreError> {
    match engine {
        BrowserEngine::Chrome => find_chrome_executable(),
        BrowserEngine::Edge => find_edge_executable(),
    }
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let key = if cfg!(windows) {
            p.to_string_lossy().to_ascii_lowercase()
        } else {
            p.to_string_lossy().into_owned()
        };
        if seen.insert(key) {
            out.push(p);
        }
    }
    out
}
