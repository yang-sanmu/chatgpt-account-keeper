//! Chrome / Edge 本地 CDP 调试端点发现（对齐 `src/browser.js` 与 `src/chromeProcessLauncher.js`）。
//!
//! - Headless 模式：轮询 `DevToolsActivePort`（校验 `mtime >= not_before - 2s` 且内容不同于启动前旧文件），
//!   检测进程早退，超过 3 秒后回落探测受管进程树（Job）的 `127.0.0.1` 监听端口并前后复核归属；
//! - 交互模式：预先预留非零回环端口，轮询 `http://127.0.0.1:<port>/json/version`（同时检测进程早退）。

use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{codes, CoreError};
use crate::process::ManagedProcess;

pub const DEVTOOLS_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEVTOOLS_LISTENER_FALLBACK_AFTER: Duration = Duration::from_secs(3);
pub const INTERACTIVE_CDP_TIMEOUT: Duration = Duration::from_secs(15);

/// 预留一个本机 `127.0.0.1` 临时空闲端口，供交互式 Chrome `--remote-debugging-port=<port>` 使用。
pub fn reserve_local_debug_port() -> Result<u16, CoreError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| CoreError::internal(format!("无法分配 Chrome 本地调试端口：{e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| CoreError::internal(format!("无法读取已分配的调试端口：{e}")))?
        .port();
    drop(listener);
    if port == 0 {
        return Err(CoreError::internal("无法分配有效的 Chrome 本地调试端口"));
    }
    Ok(port)
}

/// 读取启动前的 `DevToolsActivePort` 原文，用于区分重启后是否仍为陈旧文件。
pub fn read_previous_port_file(user_data_dir: &Path) -> Result<Option<String>, CoreError> {
    let path = user_data_dir.join("DevToolsActivePort");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CoreError::internal(format!(
            "无法读取启动前的 DevToolsActivePort：{err}"
        ))),
    }
}

/// Headless 模式端点发现：轮询 `DevToolsActivePort` + 进程早退检测 + Job 回环端口回落。
pub async fn wait_for_headless_devtools_endpoint(
    user_data_dir: &Path,
    not_before: SystemTime,
    previous_port_file: Option<&str>,
    process: Option<&ManagedProcess>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let endpoint_file = user_data_dir.join("DevToolsActivePort");
    let started = Instant::now();
    let deadline = started + timeout;
    let mut last_state = "尚未读取 DevToolsActivePort".to_string();
    let mut next_fallback_check = started + DEVTOOLS_LISTENER_FALLBACK_AFTER;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(750))
        .build()
        .map_err(|e| CoreError::internal(format!("创建本地 CDP 探测客户端失败：{e}")))?;

    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
        }

        if let Some(proc) = process {
            if proc.is_tree_empty().unwrap_or(false) {
                let exit_code = proc.try_exit_code();
                let detail = match exit_code {
                    Some(code) => format!("Chrome 提前退出（退出码 {code}）"),
                    None => "Chrome 提前退出".into(),
                };
                return Err(CoreError::internal(format!(
                    "无法连接 Headless Chrome 的本地调试端口：{detail}（已等待 {}ms；{last_state}）",
                    started.elapsed().as_millis()
                )));
            }
            let now = Instant::now();
            if now >= next_fallback_check {
                next_fallback_check = now + Duration::from_secs(1);
                if let Some(ws) = probe_process_listener_endpoint(proc, &http, cancel).await {
                    return Ok(ws);
                }
            }
        }

        match tokio::fs::metadata(&endpoint_file).await {
            Ok(meta) => {
                let fresh = meta
                    .modified()
                    .map(|m| m + Duration::from_secs(2) >= not_before)
                    .unwrap_or(true);
                if !fresh {
                    last_state = "DevToolsActivePort 仍是早于本次启动的旧文件".into();
                } else {
                    match tokio::fs::read_to_string(&endpoint_file).await {
                        Ok(content) => {
                            if previous_port_file == Some(content.as_str()) {
                                last_state = "DevToolsActivePort 仍是启动前的旧端点".into();
                            } else if let Some(ws) = parse_devtools_active_port(&content) {
                                return Ok(ws);
                            } else {
                                last_state = "DevToolsActivePort 内容无效或尚未写完".into();
                            }
                        }
                        Err(err) => {
                            last_state = format!("DevToolsActivePort 读取失败（{}）", err.kind());
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                last_state = "DevToolsActivePort 尚未生成".into();
            }
            Err(err) => {
                last_state = format!("DevToolsActivePort 状态检查失败（{}）", err.kind());
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::new(codes::CANCELLED, "操作已取消", false)),
            _ = tokio::time::sleep(remaining.min(Duration::from_millis(50))) => {}
        }
    }

    Err(CoreError::new(
        codes::TIMEOUT,
        format!(
            "无法连接 Headless Chrome 的本地调试端口：等待超时（已等待 {}ms，限时 {}ms；{last_state}）",
            started.elapsed().as_millis(),
            timeout.as_millis()
        ),
        true,
    ))
}

/// 交互式窗口端点发现：等待预留的 `127.0.0.1:<port>/json/version` 返回有效 WebSocket URL。
pub async fn wait_for_interactive_cdp_endpoint(
    port: u16,
    process: Option<&ManagedProcess>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(750))
        .build()
        .map_err(|e| CoreError::internal(format!("创建交互式 CDP 探测客户端失败：{e}")))?;

    let deadline = Instant::now() + timeout;
    let mut last_error = "尚未就绪".to_string();

    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
        }
        if let Some(proc) = process {
            if proc.is_tree_empty().unwrap_or(false) {
                let exit = proc
                    .try_exit_code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".into());
                return Err(CoreError::internal(format!(
                    "浏览器在调试端口就绪前退出（exit={exit}）"
                )));
            }
        }

        match fetch_version_ws(&http, port).await {
            Ok(ws) => return Ok(ws),
            Err(err) => last_error = err,
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::new(codes::CANCELLED, "操作已取消", false)),
            _ = tokio::time::sleep(remaining.min(Duration::from_millis(100))) => {}
        }
    }

    Err(CoreError::new(
        codes::TIMEOUT,
        format!("等待交互式浏览器本地调试端口超时：{last_error}"),
        true,
    ))
}

pub fn parse_devtools_active_port(content: &str) -> Option<String> {
    let mut lines = content.trim().lines();
    let port_line = lines.next()?.trim();
    let path_line = lines.next()?.trim();
    let port: u16 = port_line.parse().ok()?;
    if port == 0
        || !path_line.starts_with("/devtools/browser/")
        || path_line == "/devtools/browser/"
    {
        return None;
    }
    Some(format!("ws://127.0.0.1:{port}{path_line}"))
}

async fn fetch_version_ws(http: &reqwest::Client, port: u16) -> Result<String, String> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    let resp = http.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "Chrome DevTools 探测返回 HTTP {}",
            resp.status().as_u16()
        ));
    }
    let metadata: Value = resp.json().await.map_err(|e| e.to_string())?;
    let ws = metadata
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "Chrome DevTools 探测响应缺少 webSocketDebuggerUrl".to_string())?;
    let parsed = Url::parse(ws).map_err(|_| "Chrome DevTools 探测响应无效".to_string())?;
    if parsed.scheme() == "ws"
        && parsed.host_str() == Some("127.0.0.1")
        && parsed.port() == Some(port)
        && parsed.path().starts_with("/devtools/browser/")
        && parsed.path() != "/devtools/browser/"
    {
        Ok(ws.to_string())
    } else {
        Err("Chrome DevTools 探测响应无效".to_string())
    }
}

async fn probe_process_listener_endpoint(
    proc: &ManagedProcess,
    http: &reqwest::Client,
    cancel: &CancellationToken,
) -> Option<String> {
    let ports = proc.loopback_listener_ports();
    for port in ports {
        if cancel.is_cancelled() {
            return None;
        }
        let Ok(ws) = fetch_version_ws(http, port).await else {
            continue;
        };
        // 前后均复核端口仍归属当前受管进程树，防止端口复用误连其它浏览器。
        if proc.is_running() && proc.loopback_listener_ports().contains(&port) {
            return Some(ws);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_devtools_active_port_only() {
        assert_eq!(
            parse_devtools_active_port("9222\n/devtools/browser/abc-123\n").as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/abc-123")
        );
        assert_eq!(
            parse_devtools_active_port("9222\r\n/devtools/browser/xyz\r\n").as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/xyz")
        );
        assert_eq!(parse_devtools_active_port("0\n/devtools/browser/abc"), None);
        assert_eq!(parse_devtools_active_port("9222\n/devtools/browser/"), None);
        assert_eq!(parse_devtools_active_port("9222\n/other"), None);
        assert_eq!(
            parse_devtools_active_port("notaport\n/devtools/browser/a"),
            None
        );
    }
}
