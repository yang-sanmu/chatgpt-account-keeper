//! 三种网络模式（直连 / 系统代理读取与手动覆盖 / 指定中转）、路由链编译与纯 UDP 协议冲突检测。
//!
//! 对齐 `src/network/connectionMode.js`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use std::time::Duration;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

use crate::error::CoreError;
use crate::network::subscriptions::normalize_proxy_port;
use crate::network::yaml_codec::stable_json;

const UDP_ONLY_PROXY_TYPES: &[&str] = &["hysteria2", "tuic", "hysteria", "wireguard"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum NetworkMode {
    Direct,
    #[default]
    System,
    Relay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct NetworkConfig {
    pub mode: NetworkMode,
    pub relay_proxy_id: Option<String>,
    pub system_proxy_url: Option<String>,
    pub outbound_interface: Option<String>,
    #[serde(default = "default_auto_outbound")]
    pub auto_outbound_interface: bool,
}

fn default_auto_outbound() -> bool {
    true
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: NetworkMode::System,
            relay_proxy_id: None,
            system_proxy_url: None,
            outbound_interface: None,
            auto_outbound_interface: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SystemProxyInfo {
    pub server: Option<String>,
    /// `"manual" | "windows" | "environment" | "pac" | "unavailable" | "none"`
    pub source: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct UdpConflict {
    pub code: String,
    pub message: String,
}

/// 持久化的完整代理节点记录（含敏感 `raw` 字段，仅在核心内部与配置编译期使用）。
#[derive(Debug, Clone, PartialEq)]
pub struct StoredProxyNode {
    pub id: String,
    pub sort_order: i32,
    pub name: String,
    pub custom_name: Option<String>,
    pub source_id: Option<String>,
    pub port_slot: Option<u32>,
    pub raw: Value,
    pub enabled: bool,
    pub missing: bool,
    pub direct_outbound: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledRoutes {
    pub adapters: Vec<Value>,
    pub targets: Vec<StoredProxyNode>,
    pub config: NetworkConfig,
    pub outbound_interface: Option<String>,
    pub has_direct_outbound: bool,
    pub mixed_direct_adapter: bool,
    pub skipped_conflicts: BTreeMap<String, UdpConflict>,
}

pub fn is_udp_only_proxy_type(node_type: Option<&str>) -> bool {
    let Some(raw) = node_type else {
        return false;
    };
    let lower = raw.trim().to_ascii_lowercase();
    UDP_ONLY_PROXY_TYPES.contains(&lower.as_str())
}

pub fn upstream_supports_udp(raw: &Value) -> bool {
    let Some(obj) = raw.as_object() else {
        return false;
    };
    let Some(t) = obj.get("type").and_then(Value::as_str) else {
        return false;
    };
    let lower = t.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "http" || lower == "https" {
        return false;
    }
    if lower == "direct" || is_udp_only_proxy_type(Some(&lower)) {
        return true;
    }
    obj.get("udp").and_then(Value::as_bool) == Some(true)
}

pub fn normalize_system_proxy_url(value: Option<&str>) -> Result<Option<String>, CoreError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let url = Url::parse(trimmed).map_err(|_| {
        CoreError::validation("系统代理入口须为 http://、https:// 或 socks5:// 地址")
    })?;
    let scheme = url.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "socks5")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (!url.path().is_empty() && url.path() != "/")
    {
        return Err(CoreError::validation(
            "系统代理入口仅支持无认证的 HTTP、HTTPS 或 SOCKS5 地址，请勿填写路径或账号密码",
        ));
    }
    let port = url.port().unwrap_or(match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => 1080,
    });
    if port == 0 {
        return Err(CoreError::validation("系统代理端口须为 1–65535"));
    }
    let host = url.host_str().unwrap_or("");
    Ok(Some(format!("{scheme}://{host}:{port}")))
}

pub fn normalize_network_config_json(input: &Value) -> Result<NetworkConfig, CoreError> {
    let Some(obj) = input.as_object() else {
        return Err(CoreError::validation("网络配置必须是对象"));
    };
    const ALLOWED: &[&str] = &[
        "mode",
        "relayProxyId",
        "systemProxyUrl",
        "outboundInterface",
        "autoOutboundInterface",
    ];
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(CoreError::validation(format!("不允许更新网络字段：{key}")));
        }
    }

    let mode = match obj.get("mode") {
        None => NetworkMode::System,
        Some(Value::String(s)) => match s.as_str() {
            "direct" => NetworkMode::Direct,
            "system" => NetworkMode::System,
            "relay" => NetworkMode::Relay,
            _ => return Err(CoreError::validation("请选择有效的网络模式")),
        },
        _ => return Err(CoreError::validation("请选择有效的网络模式")),
    };

    let relay_proxy_id = normalize_optional_ident(obj.get("relayProxyId"), "请选择有效的中转节点")?;
    let outbound_interface =
        normalize_optional_ident(obj.get("outboundInterface"), "请填写有效的直出网卡名称")?;
    let auto_outbound_interface = match obj.get("autoOutboundInterface") {
        None => true,
        Some(Value::Bool(b)) => *b,
        _ => return Err(CoreError::validation("自动选择物理网卡配置必须是布尔值")),
    };
    let system_proxy_url = match obj.get("systemProxyUrl") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => normalize_system_proxy_url(Some(s))?,
        _ => {
            return Err(CoreError::validation(
                "系统代理入口须为 http://、https:// 或 socks5:// 地址",
            ))
        }
    };

    let cfg = NetworkConfig {
        mode,
        relay_proxy_id,
        system_proxy_url,
        outbound_interface,
        auto_outbound_interface,
    };
    normalize_network_config(&cfg)
}

fn normalize_optional_ident(
    value: Option<&Value>,
    err_msg: &str,
) -> Result<Option<String>, CoreError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > 200
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(CoreError::validation(err_msg));
            }
            Ok(Some(trimmed.to_string()))
        }
        _ => Err(CoreError::validation(err_msg)),
    }
}

pub fn normalize_network_config(input: &NetworkConfig) -> Result<NetworkConfig, CoreError> {
    let relay_proxy_id = match input.relay_proxy_id.as_deref() {
        None => None,
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > 200
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(CoreError::validation("请选择有效的中转节点"));
            }
            Some(trimmed.to_string())
        }
    };
    let outbound_interface = match input.outbound_interface.as_deref() {
        None => None,
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > 200
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(CoreError::validation("请填写有效的直出网卡名称"));
            }
            Some(trimmed.to_string())
        }
    };
    if input.mode == NetworkMode::Relay && relay_proxy_id.is_none() {
        return Err(CoreError::validation("指定中转模式必须选择中转节点"));
    }
    let system_proxy_url = normalize_system_proxy_url(input.system_proxy_url.as_deref())?;

    Ok(NetworkConfig {
        mode: input.mode,
        relay_proxy_id,
        system_proxy_url,
        outbound_interface,
        auto_outbound_interface: input.auto_outbound_interface,
    })
}

/// 解析 Windows `reg query "HKCU\...\Internet Settings"` 输出（纯函数，便于单测）。
pub fn parse_windows_system_proxy(output: &str) -> SystemProxyInfo {
    let entry = |name: &str| -> Option<String> {
        for line in output.lines() {
            let trimmed = line.trim();
            let mut tokens = trimmed.splitn(3, char::is_whitespace);
            let Some(key) = tokens.next() else {
                continue;
            };
            if !key.eq_ignore_ascii_case(name) {
                continue;
            }
            let rest = trimmed[key.len()..].trim_start();
            let Some((reg_type, val)) = rest.split_once(char::is_whitespace) else {
                continue;
            };
            if reg_type.to_ascii_uppercase().starts_with("REG_") {
                return Some(val.trim().to_string());
            }
        }
        None
    };

    let enabled = entry("ProxyEnable").is_some_and(|raw| {
        let trimmed = raw.trim();
        let parsed = if let Some(hex_part) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u32::from_str_radix(hex_part, 16).ok()
        } else {
            trimmed.parse::<u32>().ok()
        };
        parsed == Some(1)
    });
    let server = entry("ProxyServer").filter(|s| !s.is_empty());

    if enabled {
        if let Some(raw_server) = server {
            let mut parts: HashMap<String, String> = HashMap::new();
            for segment in raw_server.split(';') {
                if let Some((k, v)) = segment.split_once('=') {
                    parts.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let selected = parts
                .get("https")
                .or_else(|| parts.get("http"))
                .or_else(|| parts.get("socks"))
                .cloned()
                .or_else(|| (!raw_server.contains('=')).then_some(raw_server.clone()));

            if let Some(selected) = selected {
                let protocol = if parts.get("socks") == Some(&selected)
                    && !parts.contains_key("http")
                    && !parts.contains_key("https")
                {
                    "socks5"
                } else {
                    "http"
                };
                let candidate = if selected.contains("://") {
                    selected
                } else {
                    format!("{protocol}://{selected}")
                };
                return match normalize_system_proxy_url(Some(&candidate)) {
                    Ok(Some(url)) => SystemProxyInfo {
                        server: Some(url),
                        source: "windows".into(),
                        detail: "使用 Windows 系统代理入口".into(),
                    },
                    _ => SystemProxyInfo {
                        server: None,
                        source: "unavailable".into(),
                        detail: "系统代理入口格式不受支持，请手动填写无认证的 HTTP、HTTPS 或 SOCKS5 入口"
                            .into(),
                    },
                };
            }
            return SystemProxyInfo {
                server: None,
                source: "unavailable".into(),
                detail: "无法识别已启用的系统代理，请手动填写固定代理入口".into(),
            };
        }
        return SystemProxyInfo {
            server: None,
            source: "unavailable".into(),
            detail: "系统代理已开启但缺少入口地址，请手动填写固定代理入口".into(),
        };
    }

    if entry("AutoConfigURL").is_some_and(|s| !s.is_empty()) {
        return SystemProxyInfo {
            server: None,
            source: "pac".into(),
            detail: "检测到 PAC 自动代理。分组专用节点需要手动填写固定的系统代理入口".into(),
        };
    }

    SystemProxyInfo {
        server: None,
        source: "none".into(),
        detail: "未检测到固定系统代理入口，将跟随系统网络".into(),
    }
}

pub fn detect_system_proxy() -> SystemProxyInfo {
    static CACHE: OnceLock<Mutex<Option<(Instant, SystemProxyInfo)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));

    #[cfg(windows)]
    {
        if let Ok(guard) = cache.lock() {
            if let Some((at, ref info)) = *guard {
                if at.elapsed() < Duration::from_secs(2) {
                    return info.clone();
                }
            }
        }
        let info = read_windows_system_proxy_registry();
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((Instant::now(), info.clone()));
        }
        info
    }

    #[cfg(not(windows))]
    {
        let _ = cache;
        for key in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            if let Ok(val) = std::env::var(key) {
                if !val.trim().is_empty() {
                    return match normalize_system_proxy_url(Some(&val)) {
                        Ok(Some(url)) => SystemProxyInfo {
                            server: Some(url),
                            source: "environment".into(),
                            detail: "使用环境变量中的代理入口".into(),
                        },
                        _ => SystemProxyInfo {
                            server: None,
                            source: "unavailable".into(),
                            detail: "环境变量代理格式不受支持，请手动填写系统代理入口".into(),
                        },
                    };
                }
            }
        }
        SystemProxyInfo {
            server: None,
            source: "none".into(),
            detail: "未检测到固定系统代理入口，将跟随系统网络".into(),
        }
    }
}

#[cfg(windows)]
fn read_windows_system_proxy_registry() -> SystemProxyInfo {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };

    let subkey = HSTRING::from(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut hkey = HKEY::default();
    let opened = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, Some(0), KEY_READ, &mut hkey) };
    if opened.is_err() {
        return SystemProxyInfo {
            server: None,
            source: "unavailable".into(),
            detail: "无法读取系统代理，请手动填写系统代理入口".into(),
        };
    }

    let read_dword = |name: &str| -> Option<u32> {
        let mut data = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                &HSTRING::from(name),
                None,
                Some(&mut ty),
                Some(&mut data as *mut u32 as *mut u8),
                Some(&mut len),
            )
        };
        if status.is_ok() && ty == REG_DWORD {
            Some(data)
        } else {
            None
        }
    };

    let read_string = |name: &str| -> Option<String> {
        let mut len = 0u32;
        let mut ty = REG_VALUE_TYPE::default();
        let first = unsafe {
            RegQueryValueExW(
                hkey,
                &HSTRING::from(name),
                None,
                Some(&mut ty),
                None,
                Some(&mut len),
            )
        };
        if first.is_err() || len == 0 || (ty != REG_SZ && ty != REG_EXPAND_SZ) {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        let second = unsafe {
            RegQueryValueExW(
                hkey,
                &HSTRING::from(name),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut len),
            )
        };
        if second.is_err() {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    };

    let mut lines = Vec::new();
    if let Some(enable) = read_dword("ProxyEnable") {
        lines.push(format!("ProxyEnable REG_DWORD 0x{enable:x}"));
    }
    if let Some(server) = read_string("ProxyServer") {
        lines.push(format!("ProxyServer REG_SZ {server}"));
    }
    if let Some(pac) = read_string("AutoConfigURL") {
        lines.push(format!("AutoConfigURL REG_SZ {pac}"));
    }
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    parse_windows_system_proxy(&lines.join("\n"))
}

pub fn resolve_system_proxy(config: &NetworkConfig) -> SystemProxyInfo {
    if let Some(ref url) = config.system_proxy_url {
        SystemProxyInfo {
            server: Some(url.clone()),
            source: "manual".into(),
            detail: "使用手动指定的系统代理入口".into(),
        }
    } else {
        detect_system_proxy()
    }
}

pub fn system_raw(server: &str) -> Result<Value, CoreError> {
    let url = Url::parse(server).map_err(|_| {
        CoreError::validation("系统代理入口须为 http://、https:// 或 socks5:// 地址")
    })?;
    let scheme = url.scheme().to_ascii_lowercase();
    let is_socks5 = scheme == "socks5";
    let host = url
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_string();
    let port = url.port().unwrap_or(match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => 1080,
    });
    let mut obj = serde_json::Map::new();
    obj.insert("name".into(), Value::String("network-system".into()));
    obj.insert(
        "type".into(),
        Value::String(if is_socks5 { "socks5" } else { "http" }.into()),
    );
    obj.insert("server".into(), Value::String(host));
    obj.insert("port".into(), Value::Number(port.into()));
    if scheme == "https" {
        obj.insert("tls".into(), Value::Bool(true));
    }
    if is_socks5 {
        obj.insert("udp".into(), Value::Bool(true));
    }
    Ok(Value::Object(obj))
}

fn clean_raw_for_equality(raw: &Value) -> Value {
    let mut map = raw.as_object().cloned().unwrap_or_default();
    map.remove("name");
    map.remove("dialer-proxy");
    map.remove("interface-name");
    Value::Object(map)
}

pub fn same_proxy_node(left: &StoredProxyNode, right: &StoredProxyNode) -> bool {
    left.id == right.id
        || stable_json(&clean_raw_for_equality(&left.raw))
            == stable_json(&clean_raw_for_equality(&right.raw))
}

fn normalize_loopback_host(value: &str) -> String {
    let lower = value.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1") {
        "loopback".to_string()
    } else {
        lower
    }
}

fn same_system_endpoint(raw: &Value, system: &Value) -> bool {
    let raw_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
    let sys_type = system.get("type").and_then(Value::as_str).unwrap_or("");
    let raw_host = normalize_loopback_host(raw.get("server").and_then(Value::as_str).unwrap_or(""));
    let sys_host =
        normalize_loopback_host(system.get("server").and_then(Value::as_str).unwrap_or(""));
    let raw_port = raw.get("port").and_then(normalize_proxy_port);
    let sys_port = system.get("port").and_then(normalize_proxy_port);
    let raw_tls = raw.get("tls").and_then(Value::as_bool).unwrap_or(false);
    let sys_tls = system.get("tls").and_then(Value::as_bool).unwrap_or(false);
    raw_type == sys_type && raw_host == sys_host && raw_port == sys_port && raw_tls == sys_tls
}

pub fn udp_dialer_conflict(
    node: &StoredProxyNode,
    config: &NetworkConfig,
    system_proxy: Option<&SystemProxyInfo>,
    relay_node: Option<&StoredProxyNode>,
) -> Option<UdpConflict> {
    let protocol = node
        .raw
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !is_udp_only_proxy_type(Some(&protocol)) || node.direct_outbound {
        return None;
    }
    match config.mode {
        NetworkMode::Direct => None,
        NetworkMode::System => {
            let server = system_proxy?.server.as_deref()?;
            let system = system_raw(server).ok()?;
            if same_system_endpoint(&node.raw, &system) {
                return None;
            }
            if !upstream_supports_udp(&system) {
                return Some(UdpConflict {
                    code: "UDP_DIALER_INCOMPATIBLE".into(),
                    message: format!(
                        "节点「{}」使用 {protocol}（UDP 协议），无法通过当前 HTTP 系统代理（{server}）转发；请在「代理节点」为该节点开启「直连出站」，或在「网络配置」改用 SOCKS5 入口 / 直连模式",
                        node.name
                    ),
                });
            }
            None
        }
        NetworkMode::Relay => {
            let relay = relay_node?;
            if same_proxy_node(node, relay) {
                return None;
            }
            if !upstream_supports_udp(&relay.raw) {
                let relay_type = relay
                    .raw
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Some(UdpConflict {
                    code: "UDP_DIALER_INCOMPATIBLE".into(),
                    message: format!(
                        "节点「{}」使用 {protocol}（UDP 协议），当前中转节点「{}」（{relay_type}）不支持 UDP 转发；请为该节点开启「直连出站」或更换支持 UDP 的中转节点",
                        node.name, relay.name
                    ),
                });
            }
            None
        }
    }
}

pub struct CompileRoutesInput<'a> {
    pub nodes: &'a [StoredProxyNode],
    pub proxy_ids: &'a [String],
    pub network: &'a NetworkConfig,
    pub system_proxy: Option<&'a SystemProxyInfo>,
    /// `Some(opt)` 显式覆盖出口网卡；`None` 沿用 `network.outbound_interface`。
    pub effective_outbound_interface: Option<Option<&'a str>>,
    pub allow_partial_udp_skip: bool,
}

/// 生成全新代理节点副本，绝不修改持久化存储中的原始 `raw` 或共享 dialer 引用。
pub fn compile_connection_routes(
    input: CompileRoutesInput<'_>,
) -> Result<CompiledRoutes, CoreError> {
    let config = normalize_network_config(input.network)?;
    let outbound_interface: Option<String> = match input.effective_outbound_interface {
        Some(explicit) => explicit.map(ToString::to_string),
        None => config.outbound_interface.clone(),
    };

    let by_id: HashMap<&str, &StoredProxyNode> =
        input.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

    let relay: Option<&StoredProxyNode> = if config.mode == NetworkMode::Relay {
        let relay_id = config
            .relay_proxy_id
            .as_deref()
            .ok_or_else(|| CoreError::validation("指定中转模式必须选择中转节点"))?;
        let found = by_id.get(relay_id).copied();
        let usable = found.is_some_and(|n| {
            n.enabled
                && !n.missing
                && n.raw
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                && n.raw
                    .get("server")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        });
        if !usable {
            let label = found.map(|n| format!("「{}」", n.name)).unwrap_or_default();
            let reason = if found.is_some_and(|n| n.missing) {
                "已从订阅移除，中转节点选择已变空"
            } else {
                "不存在、已停用或不在订阅中"
            };
            return Err(CoreError::proxy_unavailable(format!(
                "指定的中转节点{label}{reason}，请到“网络配置”重新选择中转节点"
            )));
        }
        found
    } else {
        None
    };

    let mut ids: HashSet<&str> = input.proxy_ids.iter().map(String::as_str).collect();
    if let Some(r) = relay {
        ids.insert(r.id.as_str());
    }

    let targets: Vec<&StoredProxyNode> = input
        .nodes
        .iter()
        .filter(|n| ids.contains(n.id.as_str()) && n.enabled && !n.missing)
        .collect();

    let needs_system_check = targets.iter().any(|n| !n.direct_outbound);
    if config.mode == NetworkMode::System && needs_system_check {
        if let Some(sys) = input.system_proxy {
            if matches!(sys.source.as_str(), "pac" | "unavailable") && sys.server.is_none() {
                return Err(CoreError::proxy_unavailable(sys.detail.clone()));
            }
        }
    }

    let copy_adapter =
        |node: &StoredProxyNode, name: String, dialer: Option<&str>, bind_nic: bool| -> Value {
            let mut map = node.raw.as_object().cloned().unwrap_or_default();
            map.remove("dialer-proxy");
            let old_nic = map
                .remove("interface-name")
                .and_then(|v| v.as_str().map(ToString::to_string));
            let next_nic = if dialer.is_some() {
                None
            } else if bind_nic {
                outbound_interface.clone().or(old_nic)
            } else {
                old_nic
            };
            map.insert("name".into(), Value::String(name));
            if let Some(d) = dialer {
                map.insert("dialer-proxy".into(), Value::String(d.to_string()));
            }
            if let Some(nic) = next_nic {
                map.insert("interface-name".into(), Value::String(nic));
            }
            Value::Object(map)
        };

    let system = if config.mode == NetworkMode::System {
        match input.system_proxy.and_then(|s| s.server.as_deref()) {
            Some(server) => Some(system_raw(server)?),
            None => None,
        }
    } else {
        None
    };

    let mut adapters = Vec::new();
    let mut compiled_targets = Vec::new();
    let mut skipped_conflicts = BTreeMap::new();
    let mut needs_relay = false;
    let mut needs_system = false;
    let mut has_direct_outbound = false;

    for node in targets {
        if node.direct_outbound {
            has_direct_outbound = true;
            compiled_targets.push(node.clone());
            adapters.push(copy_adapter(node, format!("out-{}", node.id), None, true));
            continue;
        }

        if let Some(conflict) = udp_dialer_conflict(node, &config, input.system_proxy, relay) {
            if input.allow_partial_udp_skip {
                skipped_conflicts.insert(node.id.clone(), conflict);
                continue;
            }
            return Err(CoreError::proxy_unavailable(conflict.message));
        }

        let mut dialer: Option<&str> = None;
        if let Some(r) = relay {
            if !same_proxy_node(node, r) {
                dialer = Some("network-relay");
                needs_relay = true;
            }
        }
        if let Some(ref sys) = system {
            if !same_system_endpoint(&node.raw, sys) {
                dialer = Some("network-system");
                needs_system = true;
            }
        }
        let bind_nic = dialer.is_none() && config.mode != NetworkMode::System;
        compiled_targets.push(node.clone());
        adapters.push(copy_adapter(
            node,
            format!("out-{}", node.id),
            dialer,
            bind_nic,
        ));
    }

    if needs_relay {
        if let Some(r) = relay {
            adapters.push(copy_adapter(r, "network-relay".into(), None, true));
        }
    }
    if needs_system {
        if let Some(sys) = system {
            adapters.push(sys);
        }
    }

    let mixed_direct_adapter =
        config.mode == NetworkMode::System && outbound_interface.is_some() && has_direct_outbound;
    if mixed_direct_adapter {
        if let Some(ref nic) = outbound_interface {
            adapters.push(json!({
                "name": "network-direct",
                "type": "direct",
                "interface-name": nic,
            }));
        }
    }

    Ok(CompiledRoutes {
        adapters,
        targets: compiled_targets,
        config,
        outbound_interface,
        has_direct_outbound,
        mixed_direct_adapter,
        skipped_conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::codes;

    fn node(id: &str, port: u16) -> StoredProxyNode {
        StoredProxyNode {
            id: id.into(),
            sort_order: 0,
            name: id.into(),
            custom_name: None,
            source_id: None,
            port_slot: None,
            raw: json!({ "name": id, "type": "http", "server": "127.0.0.1", "port": port }),
            enabled: true,
            missing: false,
            direct_outbound: false,
        }
    }

    #[test]
    fn three_modes_compile_distinct_first_hops_and_strip_imported_dialer() {
        let mut dedicated = node("dedicated", 1234);
        dedicated.raw["dialer-proxy"] = Value::String("untrusted-reference".into());
        let relay = node("relay", 1235);
        let nodes = vec![dedicated.clone(), relay.clone()];
        let sys = SystemProxyInfo {
            server: Some("http://127.0.0.1:7890".into()),
            source: "manual".into(),
            detail: "manual".into(),
        };

        let direct = compile_connection_routes(CompileRoutesInput {
            nodes: &nodes,
            proxy_ids: &["dedicated".into()],
            network: &NetworkConfig {
                mode: NetworkMode::Direct,
                ..Default::default()
            },
            system_proxy: Some(&sys),
            effective_outbound_interface: None,
            allow_partial_udp_skip: false,
        })
        .unwrap();
        assert_eq!(direct.adapters.len(), 1);
        assert!(direct.adapters[0].get("dialer-proxy").is_none());

        let system = compile_connection_routes(CompileRoutesInput {
            nodes: &nodes,
            proxy_ids: &["dedicated".into()],
            network: &NetworkConfig {
                mode: NetworkMode::System,
                ..Default::default()
            },
            system_proxy: Some(&sys),
            effective_outbound_interface: None,
            allow_partial_udp_skip: false,
        })
        .unwrap();
        assert_eq!(system.adapters[0]["dialer-proxy"], "network-system");
        assert_eq!(system.adapters[1]["name"], "network-system");

        let relay_res = compile_connection_routes(CompileRoutesInput {
            nodes: &nodes,
            proxy_ids: &["dedicated".into()],
            network: &NetworkConfig {
                mode: NetworkMode::Relay,
                relay_proxy_id: Some("relay".into()),
                ..Default::default()
            },
            system_proxy: Some(&sys),
            effective_outbound_interface: None,
            allow_partial_udp_skip: false,
        })
        .unwrap();
        assert_eq!(relay_res.adapters[0]["dialer-proxy"], "network-relay");
        assert!(relay_res.adapters[1].get("dialer-proxy").is_none());
        assert_eq!(relay_res.adapters[2]["name"], "network-relay");
    }

    #[test]
    fn windows_system_proxy_parser_handles_protocols_and_pac() {
        assert_eq!(
            parse_windows_system_proxy(
                "ProxyEnable REG_DWORD 0x1\nProxyServer REG_SZ http=127.0.0.1:7890;https=127.0.0.1:7891"
            )
            .server
            .as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            parse_windows_system_proxy(
                "ProxyEnable REG_DWORD 0x1\nProxyServer REG_SZ socks=127.0.0.1:1080"
            )
            .server
            .as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert_eq!(
            parse_windows_system_proxy(
                "ProxyEnable REG_DWORD 0x0\nProxyServer REG_SZ 127.0.0.1:7890"
            )
            .server,
            None
        );
        assert_eq!(
            parse_windows_system_proxy("AutoConfigURL REG_SZ http://example.invalid/proxy.pac")
                .source,
            "pac"
        );
    }

    #[test]
    fn udp_protocols_detect_http_conflict_and_support_direct_outbound_or_socks5() {
        let mut hy2 = node("px_hy2", 443);
        hy2.raw = json!({"name": "JP HY2", "type": "hysteria2", "server": "jp.example.test", "port": 443, "password": "pw"});
        let sys_http = SystemProxyInfo {
            server: Some("http://127.0.0.1:7890".into()),
            source: "manual".into(),
            detail: "manual".into(),
        };
        let err = compile_connection_routes(CompileRoutesInput {
            nodes: std::slice::from_ref(&hy2),
            proxy_ids: &["px_hy2".into()],
            network: &NetworkConfig {
                mode: NetworkMode::System,
                ..Default::default()
            },
            system_proxy: Some(&sys_http),
            effective_outbound_interface: None,
            allow_partial_udp_skip: false,
        })
        .unwrap_err();
        assert_eq!(err.code, codes::PROXY_UNAVAILABLE);
        assert!(err.message.contains("hysteria2"));

        // SOCKS5 支持 UDP，无冲突
        let sys_socks = SystemProxyInfo {
            server: Some("socks5://127.0.0.1:7900".into()),
            source: "manual".into(),
            detail: "manual".into(),
        };
        let ok = compile_connection_routes(CompileRoutesInput {
            nodes: std::slice::from_ref(&hy2),
            proxy_ids: &["px_hy2".into()],
            network: &NetworkConfig {
                mode: NetworkMode::System,
                ..Default::default()
            },
            system_proxy: Some(&sys_socks),
            effective_outbound_interface: None,
            allow_partial_udp_skip: false,
        })
        .unwrap();
        assert_eq!(ok.adapters[1]["udp"], true);

        // 开启直连出站 + 混合系统模式生成 network-direct
        hy2.direct_outbound = true;
        let mixed = compile_connection_routes(CompileRoutesInput {
            nodes: &[node("dedicated", 1234), hy2],
            proxy_ids: &["dedicated".into(), "px_hy2".into()],
            network: &NetworkConfig {
                mode: NetworkMode::System,
                ..Default::default()
            },
            system_proxy: Some(&sys_http),
            effective_outbound_interface: Some(Some("WLAN")),
            allow_partial_udp_skip: false,
        })
        .unwrap();
        assert!(mixed.mixed_direct_adapter);
        assert!(mixed
            .adapters
            .iter()
            .any(|a| a["name"] == "network-direct" && a["interface-name"] == "WLAN"));
    }
}
