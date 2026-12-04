//! 宿主机网络接口探测与 TUN/Fake-IP 冲突检测。
//!
//! 对齐 `src/network/hostNetwork.js`。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::network::connection_mode::NetworkConfig;
use crate::storage::repository::now_iso;

const HOST_NETWORK_TTL: Duration = Duration::from_secs(15);
const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(8);

const WINDOWS_PROBE_SCRIPT: &str = concat!(
    "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; ",
    "$OutputEncoding = [System.Text.Encoding]::UTF8; ",
    "$ErrorActionPreference = 'SilentlyContinue'; ",
    "$adapters = @(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetAdapter | Select-Object Name, InterfaceDescription, InterfaceIndex, InterfaceOperationalStatus, MediaConnectState, HardwareInterface, Virtual, MacAddress); ",
    "$routes = @(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetRoute -Filter 'AddressFamily=2' | Where-Object { $_.DestinationPrefix -in @('0.0.0.0/0', '0.0.0.0/1', '128.0.0.0/1') } | Select-Object InterfaceAlias, InterfaceIndex, DestinationPrefix, NextHop, RouteMetric, InterfaceMetric); ",
    "$ips = @(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetIPAddress -Filter 'AddressFamily=2' | Select-Object InterfaceAlias, InterfaceIndex, IPAddress, PrefixLength); ",
    "$dns = @(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_DNSClientServerAddress -Filter 'AddressFamily=2' | Select-Object InterfaceAlias, InterfaceIndex, ServerAddresses); ",
    "[PSCustomObject]@{ adapters = $adapters; routes = $routes; ips = $ips; dns = $dns } | ConvertTo-Json -Depth 4 -Compress"
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct NetworkInterfaceDto {
    pub name: String,
    pub description: Option<String>,
    /// `"up" | "down" | "unknown"`
    pub status: String,
    pub ipv4: Option<String>,
    pub gateway: Option<String>,
    pub metric: Option<i32>,
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualAdapterInfo {
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub tun: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TunConflictDto {
    pub detected: bool,
    pub adapter_name: Option<String>,
    pub description: Option<String>,
    pub fake_ip_detected: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostNetworkSnapshot {
    pub platform: String,
    pub source: String,
    pub detected_at: String,
    pub interfaces: Vec<NetworkInterfaceDto>,
    pub virtual_adapters: Vec<VirtualAdapterInfo>,
    pub recommended_interface: Option<String>,
    pub tun_conflict: TunConflictDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct NetworkEnvironmentDto {
    /// `"windows-powershell" | "os-network-interfaces"`
    pub source: String,
    pub interfaces: Vec<NetworkInterfaceDto>,
    pub recommended_interface: Option<String>,
    pub effective_outbound_interface: Option<String>,
    /// `"manual" | "auto" | "none"`
    pub outbound_interface_source: String,
    pub outbound_interface_warning: Option<String>,
    pub tun_conflict: TunConflictDto,
}

pub fn is_fake_ip_address(address: &str) -> bool {
    let mut parts = address.trim().split('.');
    let Some(first) = parts.next().and_then(|p| p.parse::<u8>().ok()) else {
        return false;
    };
    let Some(second) = parts.next().and_then(|p| p.parse::<u8>().ok()) else {
        return false;
    };
    let has_third = parts.next().and_then(|p| p.parse::<u8>().ok()).is_some();
    let has_fourth = parts.next().and_then(|p| p.parse::<u8>().ok()).is_some();
    has_third
        && has_fourth
        && parts.next().is_none()
        && first == 198
        && (second == 18 || second == 19)
}

pub fn is_loopback_host(host: &str) -> bool {
    let value = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    value == "localhost" || value == "127.0.0.1" || value == "::1" || value.starts_with("127.")
}

fn is_apipa(addr: &str) -> bool {
    addr.starts_with("169.254.")
}

fn is_loopback_ipv4(addr: &str) -> bool {
    addr.starts_with("127.")
}

fn tun_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s(_-])(mihomo|clash|meta\s*tunnel|wintun|sing-?tun|utun\d*|tun\d*|tap-?windows|flclash|v2rayn|nekobox|shadowrocket)(?:$|[\s)_-])")
            .unwrap()
    })
}

fn virtual_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:meta\s*tunnel|mihomo|clash|wintun|sing-?tun|tailscale|wireguard|hyper-?v|vethernet|vmware|virtualbox|vbox|wsl|tap-?windows|openvpn|sangfor|zerotier|hamachi|bluetooth|蓝牙|loopback|teredo|isatap|wan\s*miniport|virtual|vpn|tunnel|docker|podman|bridge|npcap|km-test)")
            .unwrap()
    })
}

fn ethernet_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|\s)(?:以太网|ethernet|eth\d*|en\d+)(?:\s|$|\d)").unwrap()
    })
}

fn wifi_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|\s)(?:wlan|wi-?fi|wireless|无线)(?:\s|$|\d)").unwrap())
}

fn is_tun_name_or_desc(name: &str, desc: Option<&str>) -> bool {
    tun_regex().is_match(name) || desc.is_some_and(|d| tun_regex().is_match(d))
}

fn is_virtual_name_or_desc(name: &str, desc: Option<&str>) -> bool {
    virtual_regex().is_match(name) || desc.is_some_and(|d| virtual_regex().is_match(d))
}

fn nic_kind_rank(name: &str, desc: Option<&str>) -> u8 {
    let text = format!("{name} {}", desc.unwrap_or(""));
    if ethernet_regex().is_match(&text) && !wifi_regex().is_match(&text) {
        0
    } else if wifi_regex().is_match(&text) {
        1
    } else {
        2
    }
}

fn as_value_vec(v: Option<&Value>) -> Vec<&Value> {
    match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(single) => vec![single],
    }
}

fn normalize_status(
    status: Option<&Value>,
    op_status: Option<&Value>,
    media_state: Option<&Value>,
) -> String {
    if let Some(s) = status
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match s.to_ascii_lowercase().as_str() {
            "up" => return "up".into(),
            "disconnected" | "down" | "not present" | "disabled" => return "down".into(),
            _ => {}
        }
    }
    if let Some(op) = op_status.and_then(Value::as_i64) {
        if op == 1 {
            return "up".into();
        }
        if op > 1 {
            return "down".into();
        }
    }
    if let Some(media) = media_state.and_then(Value::as_i64) {
        if media == 1 {
            return "up".into();
        }
        if media == 2 {
            return "down".into();
        }
    }
    "unknown".into()
}

fn build_tun_detail(adapter_name: Option<&str>, desc: Option<&str>, fake_ip: bool) -> String {
    let label = match adapter_name {
        Some(name) => match desc {
            Some(d) if d != name => format!("{name}（{d}）"),
            _ => name.to_string(),
        },
        None => "虚拟 TUN 网卡".to_string(),
    };
    if fake_ip {
        format!(
            "检测到活跃 TUN 网卡 {label} 且存在 Fake-IP（198.18.0.0/15）路由/DNS，未绑定物理网卡的直连与 DNS 解析会被系统代理接管"
        )
    } else {
        format!(
            "检测到活跃 TUN 网卡 {label} 持有默认路由，未绑定物理网卡的直连流量会被系统代理接管"
        )
    }
}

#[derive(Clone)]
struct RouteEntry {
    next_hop: Option<String>,
    metric: i32,
    half_default: bool,
}

#[derive(Clone)]
struct AdapterRecord {
    name: String,
    description: Option<String>,
    status: String,
    ipv4: Option<String>,
    gateway: Option<String>,
    metric: Option<i32>,
    has_default_route: bool,
    half_default_route: bool,
    has_fake_ip: bool,
    tun: bool,
}

fn physical_rank(nic: &AdapterRecord) -> (u8, u8, u8, i32, u8, String) {
    let status_r = if nic.status == "up" { 0 } else { 1 };
    let gw_r = if nic
        .gateway
        .as_deref()
        .is_some_and(|g| !is_fake_ip_address(g))
    {
        0
    } else {
        1
    };
    let ip_r = if nic
        .ipv4
        .as_deref()
        .is_some_and(|ip| !is_apipa(ip) && !is_fake_ip_address(ip))
    {
        0
    } else {
        1
    };
    let metric = nic.metric.unwrap_or(i32::MAX);
    let kind = nic_kind_rank(&nic.name, nic.description.as_deref());
    (status_r, gw_r, ip_r, metric, kind, nic.name.clone())
}

/// 解析 Windows PowerShell CIM 探测输出的 JSON 载荷。
pub fn parse_windows_host_network_payload(payload: &Value) -> HostNetworkSnapshot {
    let mut ips_by_idx: HashMap<i64, Vec<String>> = HashMap::new();
    let mut ips_by_alias: HashMap<String, Vec<String>> = HashMap::new();
    for item in as_value_vec(payload.get("ips")) {
        let addr = item
            .get("IPAddress")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if addr.is_empty() || is_loopback_ipv4(addr) {
            continue;
        }
        if let Some(idx) = item.get("InterfaceIndex").and_then(Value::as_i64) {
            ips_by_idx.entry(idx).or_default().push(addr.to_string());
        }
        if let Some(alias) = item
            .get("InterfaceAlias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ips_by_alias
                .entry(alias.to_string())
                .or_default()
                .push(addr.to_string());
        }
    }

    let mut routes_by_idx: HashMap<i64, RouteEntry> = HashMap::new();
    let mut routes_by_alias: HashMap<String, RouteEntry> = HashMap::new();
    for route in as_value_vec(payload.get("routes")) {
        let prefix = route
            .get("DestinationPrefix")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !matches!(prefix, "0.0.0.0/0" | "0.0.0.0/1" | "128.0.0.0/1") {
            continue;
        }
        let next_hop = route
            .get("NextHop")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "0.0.0.0")
            .map(ToString::to_string);
        let route_metric = route
            .get("RouteMetric")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let iface_metric = route
            .get("InterfaceMetric")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let entry = RouteEntry {
            next_hop,
            metric: route_metric.saturating_add(iface_metric),
            half_default: prefix != "0.0.0.0/0",
        };
        if let Some(idx) = route.get("InterfaceIndex").and_then(Value::as_i64) {
            let replace = routes_by_idx
                .get(&idx)
                .is_none_or(|cur| entry.metric < cur.metric);
            if replace {
                routes_by_idx.insert(idx, entry.clone());
            }
        }
        if let Some(alias) = route
            .get("InterfaceAlias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let replace = routes_by_alias
                .get(alias)
                .is_none_or(|cur| entry.metric < cur.metric);
            if replace {
                routes_by_alias.insert(alias.to_string(), entry);
            }
        }
    }

    let mut dns_by_idx: HashMap<i64, Vec<String>> = HashMap::new();
    let mut dns_by_alias: HashMap<String, Vec<String>> = HashMap::new();
    for item in as_value_vec(payload.get("dns")) {
        let servers: Vec<String> = as_value_vec(item.get("ServerAddresses"))
            .into_iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if servers.is_empty() {
            continue;
        }
        if let Some(idx) = item.get("InterfaceIndex").and_then(Value::as_i64) {
            dns_by_idx.insert(idx, servers.clone());
        }
        if let Some(alias) = item
            .get("InterfaceAlias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            dns_by_alias.insert(alias.to_string(), servers);
        }
    }

    let mut physical = Vec::new();
    let mut virtuals = Vec::new();
    let mut fake_ip_detected = false;

    for adapter in as_value_vec(payload.get("adapters")) {
        let name = adapter
            .get("Name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let description = adapter
            .get("InterfaceDescription")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let idx = adapter.get("InterfaceIndex").and_then(Value::as_i64);
        let status = normalize_status(
            adapter.get("Status"),
            adapter.get("InterfaceOperationalStatus"),
            adapter.get("MediaConnectState"),
        );

        let addresses = idx
            .and_then(|i| ips_by_idx.get(&i))
            .or_else(|| ips_by_alias.get(name))
            .cloned()
            .unwrap_or_default();
        let route = idx
            .and_then(|i| routes_by_idx.get(&i))
            .or_else(|| routes_by_alias.get(name));
        let dns_servers = idx
            .and_then(|i| dns_by_idx.get(&i))
            .or_else(|| dns_by_alias.get(name))
            .cloned()
            .unwrap_or_default();

        let has_fake_ip = addresses.iter().any(|ip| is_fake_ip_address(ip))
            || route
                .and_then(|r| r.next_hop.as_deref())
                .is_some_and(is_fake_ip_address)
            || dns_servers.iter().any(|ip| is_fake_ip_address(ip));
        if status == "up" && has_fake_ip {
            fake_ip_detected = true;
        }

        let tun = is_tun_name_or_desc(name, description.as_deref()) || has_fake_ip;
        let is_virtual = tun
            || adapter.get("Virtual").and_then(Value::as_bool) == Some(true)
            || adapter.get("HardwareInterface").and_then(Value::as_bool) == Some(false)
            || is_virtual_name_or_desc(name, description.as_deref());

        let primary_ipv4 = addresses
            .iter()
            .find(|ip| !is_apipa(ip) && !is_fake_ip_address(ip))
            .or_else(|| addresses.iter().find(|ip| !is_apipa(ip)))
            .or_else(|| addresses.first())
            .cloned();

        let record = AdapterRecord {
            name: name.to_string(),
            description,
            status,
            ipv4: primary_ipv4,
            gateway: route.and_then(|r| r.next_hop.clone()),
            metric: route.map(|r| r.metric),
            has_default_route: route.is_some(),
            half_default_route: route.is_some_and(|r| r.half_default),
            has_fake_ip,
            tun,
        };
        if is_virtual {
            virtuals.push(record);
        } else {
            physical.push(record);
        }
    }

    physical.sort_by_key(physical_rank);
    let top_physical = physical
        .iter()
        .find(|n| {
            n.status == "up"
                && n.ipv4
                    .as_deref()
                    .is_some_and(|ip| !is_apipa(ip) && !is_fake_ip_address(ip))
        })
        .or_else(|| physical.iter().find(|n| n.status == "up"));
    let recommended_interface = top_physical.map(|n| n.name.clone());
    let best_physical_metric = top_physical.and_then(|n| n.metric).unwrap_or(i32::MAX);

    let mut active_tuns: Vec<&AdapterRecord> = virtuals
        .iter()
        .filter(|n| n.status == "up")
        .filter(|n| {
            n.has_fake_ip
                || (n.tun && (n.has_default_route || n.ipv4.is_some()))
                || (n.has_default_route
                    && (n.half_default_route
                        || n.metric.is_some_and(|m| m <= best_physical_metric)))
        })
        .collect();
    active_tuns.sort_by_key(|n| {
        let score = (if n.has_fake_ip { 0 } else { 2 }) + (if n.tun { 0 } else { 1 });
        (score, n.metric.unwrap_or(i32::MAX))
    });
    let active_tun = active_tuns.first().copied();

    let active_tun_name = active_tun.map(|t| t.name.clone());
    let active_tun_desc = active_tun.and_then(|t| t.description.clone());
    let tun_detected = active_tun_name.is_some() || fake_ip_detected;
    let tun_detail = tun_detected.then(|| {
        build_tun_detail(
            active_tun_name.as_deref(),
            active_tun_desc.as_deref(),
            fake_ip_detected,
        )
    });
    HostNetworkSnapshot {
        platform: "win32".into(),
        source: "windows-powershell".into(),
        detected_at: now_iso(),
        interfaces: physical
            .into_iter()
            .map(|n| {
                let rec = recommended_interface.as_deref() == Some(n.name.as_str());
                NetworkInterfaceDto {
                    name: n.name,
                    description: n.description,
                    status: n.status,
                    ipv4: n.ipv4,
                    gateway: n.gateway,
                    metric: n.metric,
                    recommended: rec,
                }
            })
            .collect(),
        virtual_adapters: virtuals
            .into_iter()
            .map(|n| VirtualAdapterInfo {
                name: n.name,
                description: n.description,
                status: n.status,
                tun: n.tun,
            })
            .collect(),
        recommended_interface,
        tun_conflict: TunConflictDto {
            detected: tun_detected,
            adapter_name: active_tun_name,
            description: active_tun_desc,
            fake_ip_detected,
            detail: tun_detail,
        },
    }
}

pub fn empty_host_snapshot() -> HostNetworkSnapshot {
    HostNetworkSnapshot {
        platform: std::env::consts::OS.to_string(),
        source: "os-network-interfaces".into(),
        detected_at: now_iso(),
        interfaces: Vec::new(),
        virtual_adapters: Vec::new(),
        recommended_interface: None,
        tun_conflict: TunConflictDto::default(),
    }
}

pub fn evaluate_network_environment(
    config: &NetworkConfig,
    snapshot: &HostNetworkSnapshot,
) -> NetworkEnvironmentDto {
    let manual = config
        .outbound_interface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let auto_enabled = config.auto_outbound_interface;
    let recommended = snapshot.recommended_interface.as_deref();
    let tun = &snapshot.tun_conflict;

    let mut effective_outbound_interface = None;
    let mut outbound_interface_source = "none".to_string();
    let mut outbound_interface_warning = None;

    if let Some(manual_name) = manual {
        effective_outbound_interface = Some(manual_name.to_string());
        outbound_interface_source = "manual".to_string();
        let lower = manual_name.to_ascii_lowercase();
        let matched_phys = snapshot
            .interfaces
            .iter()
            .find(|i| i.name.to_ascii_lowercase() == lower);
        let matched_virt = snapshot
            .virtual_adapters
            .iter()
            .find(|i| i.name.to_ascii_lowercase() == lower);
        if matched_virt.is_some()
            || is_tun_name_or_desc(manual_name, None)
            || is_virtual_name_or_desc(manual_name, None)
        {
            let hint = match recommended {
                Some(r) => format!("，请改选物理网卡（如 {r}）或切换为自动选择"),
                None => "，请改选真实物理网卡".to_string(),
            };
            outbound_interface_warning = Some(format!(
                "当前指定的直出网卡「{manual_name}」属于虚拟/TUN 网卡，无法绕过系统代理或 TUN{hint}"
            ));
        } else if let Some(phys) = matched_phys {
            if phys.status != "up" {
                let hint = match recommended {
                    Some(r) => format!("，建议切换为「自动选择活跃物理网卡」或改选 {r}"),
                    None => "，请检查网络连接".to_string(),
                };
                outbound_interface_warning =
                    Some(format!("当前指定的直出网卡「{}」未连接{hint}", phys.name));
            }
        } else if !snapshot.interfaces.is_empty() {
            let available: Vec<&str> = snapshot
                .interfaces
                .iter()
                .filter(|i| i.status == "up")
                .map(|i| i.name.as_str())
                .collect();
            let hint = if available.is_empty() {
                String::new()
            } else {
                format!("（当前活跃物理网卡：{}）", available.join("、"))
            };
            outbound_interface_warning = Some(format!(
                "当前本机未找到名为「{manual_name}」的物理网卡{hint}，建议切换为「自动选择活跃物理网卡」"
            ));
        }
    } else if auto_enabled && tun.detected && recommended.is_some() {
        effective_outbound_interface = recommended.map(ToString::to_string);
        outbound_interface_source = "auto".to_string();
    } else if tun.detected && !auto_enabled {
        let hint = recommended
            .map(|r| format!("（推荐物理网卡：{r}）"))
            .unwrap_or_default();
        outbound_interface_warning = Some(format!(
            "已关闭自动选择物理网卡，直连/中转流量可能继续被 {} 接管{hint}",
            tun.adapter_name.as_deref().unwrap_or("TUN")
        ));
    } else if tun.detected && recommended.is_none() {
        outbound_interface_warning = Some(format!(
            "检测到 {} 冲突，但未能识别活跃物理网卡，请手动填写物理网卡名称",
            tun.adapter_name.as_deref().unwrap_or("TUN")
        ));
    }

    NetworkEnvironmentDto {
        source: snapshot.source.clone(),
        interfaces: snapshot.interfaces.clone(),
        recommended_interface: snapshot.recommended_interface.clone(),
        effective_outbound_interface,
        outbound_interface_source,
        outbound_interface_warning,
        tun_conflict: snapshot.tun_conflict.clone(),
    }
}

static HOST_CACHE: OnceLock<Mutex<Option<(Instant, HostNetworkSnapshot)>>> = OnceLock::new();
static REFRESH_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

pub fn get_cached_host_network_snapshot() -> HostNetworkSnapshot {
    let cache = HOST_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((_, ref snap)) = *guard {
            return snap.clone();
        }
    }
    empty_host_snapshot()
}

/// 异步刷新宿主机网络快照（Windows 调用无窗 PowerShell CIM 探测，Unix 枚举本机网卡接口，单飞合并并发探测）。
pub async fn refresh_host_network_snapshot(force: bool) -> HostNetworkSnapshot {
    let cache = HOST_CACHE.get_or_init(|| Mutex::new(None));
    if !force {
        if let Ok(guard) = cache.lock() {
            if let Some((at, ref snap)) = *guard {
                if at.elapsed() < HOST_NETWORK_TTL {
                    return snap.clone();
                }
            }
        }
    }

    let refresh_lock = REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _singleflight = refresh_lock.lock().await;
    if !force {
        if let Ok(guard) = cache.lock() {
            if let Some((at, ref snap)) = *guard {
                if at.elapsed() < HOST_NETWORK_TTL {
                    return snap.clone();
                }
            }
        }
    }

    let snapshot = probe_host_network().await;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), snapshot.clone()));
    }
    snapshot
}

#[derive(Debug, Clone)]
pub struct OsInterfaceEntry {
    pub name: String,
    pub ipv4_addresses: Vec<String>,
    pub has_non_zero_mac: bool,
    pub internal: bool,
}

/// 解析类 Unix `getifaddrs` / OS 网卡枚举结果（对齐 `inspectOsNetworkInterfaces`）。
pub fn inspect_os_network_interfaces(
    entries: &[OsInterfaceEntry],
    platform: &str,
) -> HostNetworkSnapshot {
    let mut physical_candidates: Vec<AdapterRecord> = Vec::new();
    let mut virtual_adapters: Vec<AdapterRecord> = Vec::new();
    let mut fake_ip_detected = false;
    let mut active_tun: Option<(String, bool)> = None;

    for entry in entries {
        if entry.internal || entry.name.trim().is_empty() {
            continue;
        }
        let ipv4_list: Vec<&str> = entry
            .ipv4_addresses
            .iter()
            .map(String::as_str)
            .filter(|addr| !addr.is_empty() && !is_loopback_ipv4(addr))
            .collect();
        if ipv4_list.is_empty() && !entry.has_non_zero_mac {
            continue;
        }

        let has_fake_ip = ipv4_list.iter().any(|ip| is_fake_ip_address(ip));
        if has_fake_ip {
            fake_ip_detected = true;
        }
        let tun = is_tun_name_or_desc(&entry.name, None) || has_fake_ip;
        let is_virtual =
            tun || is_virtual_name_or_desc(&entry.name, None) || !entry.has_non_zero_mac;

        let primary_ipv4 = ipv4_list
            .iter()
            .find(|ip| !is_apipa(ip) && !is_fake_ip_address(ip))
            .or_else(|| ipv4_list.iter().find(|ip| !is_apipa(ip)))
            .or_else(|| ipv4_list.first())
            .map(|s| (*s).to_string());

        if is_virtual {
            virtual_adapters.push(AdapterRecord {
                name: entry.name.clone(),
                description: None,
                status: "up".to_string(),
                ipv4: primary_ipv4,
                gateway: None,
                metric: None,
                has_default_route: false,
                half_default_route: false,
                has_fake_ip,
                tun,
            });
            if (has_fake_ip || tun)
                && active_tun
                    .as_ref()
                    .is_none_or(|(_, prev_fake)| has_fake_ip && !prev_fake)
            {
                active_tun = Some((entry.name.clone(), has_fake_ip));
            }
            continue;
        }

        let Some(ref ipv4) = primary_ipv4 else {
            continue;
        };
        if is_apipa(ipv4) {
            continue;
        }

        physical_candidates.push(AdapterRecord {
            name: entry.name.clone(),
            description: None,
            status: "up".to_string(),
            ipv4: Some(ipv4.clone()),
            gateway: None,
            metric: None,
            has_default_route: false,
            half_default_route: false,
            has_fake_ip: false,
            tun: false,
        });
    }

    physical_candidates.sort_by_key(physical_rank);
    let recommended = physical_candidates.first().map(|nic| nic.name.clone());
    let tun_detected = active_tun.is_some() || fake_ip_detected;
    let tun_name = active_tun.map(|(n, _)| n);

    HostNetworkSnapshot {
        platform: platform.to_string(),
        source: "os-network-interfaces".to_string(),
        detected_at: now_iso(),
        interfaces: physical_candidates
            .into_iter()
            .map(|nic| NetworkInterfaceDto {
                recommended: recommended.as_deref() == Some(nic.name.as_str()),
                name: nic.name,
                description: nic.description,
                status: nic.status,
                ipv4: nic.ipv4,
                gateway: nic.gateway,
                metric: nic.metric,
            })
            .collect(),
        virtual_adapters: virtual_adapters
            .into_iter()
            .map(|nic| VirtualAdapterInfo {
                name: nic.name,
                description: nic.description,
                status: nic.status,
                tun: nic.tun,
            })
            .collect(),
        recommended_interface: recommended,
        tun_conflict: TunConflictDto {
            detected: tun_detected,
            adapter_name: tun_name.clone(),
            description: None,
            fake_ip_detected,
            detail: tun_detected
                .then(|| build_tun_detail(tun_name.as_deref(), None, fake_ip_detected)),
        },
    }
}

#[cfg(windows)]
async fn probe_host_network() -> HostNetworkSnapshot {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = tokio::process::Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        WINDOWS_PROBE_SCRIPT,
    ]);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.kill_on_drop(true);
    let output = tokio::time::timeout(POWERSHELL_TIMEOUT, cmd.output()).await;
    if let Ok(Ok(out)) = output {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    return parse_windows_host_network_payload(&val);
                }
            }
        }
    }
    empty_host_snapshot()
}

#[cfg(unix)]
async fn probe_host_network() -> HostNetworkSnapshot {
    let _ = (WINDOWS_PROBE_SCRIPT, POWERSHELL_TIMEOUT);
    let entries = collect_unix_interfaces();
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    inspect_os_network_interfaces(&entries, platform)
}

#[cfg(unix)]
fn collect_unix_interfaces() -> Vec<OsInterfaceEntry> {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 || addrs.is_null() {
        return Vec::new();
    }

    let mut by_name: HashMap<String, OsInterfaceEntry> = HashMap::new();
    let mut cur = addrs;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        let Ok(name_str) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else {
            continue;
        };
        let flags = ifa.ifa_flags as i32;
        let is_up = (flags & libc::IFF_UP) != 0;
        if !is_up {
            continue;
        }
        let internal = (flags & libc::IFF_LOOPBACK) != 0;
        let entry = by_name
            .entry(name_str.to_string())
            .or_insert_with(|| OsInterfaceEntry {
                name: name_str.to_string(),
                ipv4_addresses: Vec::new(),
                has_non_zero_mac: false,
                internal,
            });
        entry.internal |= internal;

        let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        if family == libc::AF_INET {
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)).to_string();
            if !entry.ipv4_addresses.contains(&ip) {
                entry.ipv4_addresses.push(ip);
            }
        }
        #[cfg(target_os = "linux")]
        if family == libc::AF_PACKET {
            let sll = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_ll) };
            let len = (sll.sll_halen as usize).min(sll.sll_addr.len());
            if sll.sll_addr[..len].iter().any(|&b| b != 0) {
                entry.has_non_zero_mac = true;
            }
        }
        #[cfg(target_os = "macos")]
        if family == libc::AF_LINK {
            let sdl = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_dl) };
            let nlen = sdl.sdl_nlen as usize;
            let alen = sdl.sdl_alen as usize;
            if alen > 0 {
                let slice = unsafe {
                    std::slice::from_raw_parts(sdl.sdl_data.as_ptr().add(nlen) as *const u8, alen)
                };
                if slice.iter().any(|&b| b != 0) {
                    entry.has_non_zero_mac = true;
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        if family == libc::AF_INET && !internal {
            entry.has_non_zero_mac = true;
        }
    }

    unsafe { libc::freeifaddrs(addrs) };
    by_name.into_values().collect()
}

#[cfg(not(any(windows, unix)))]
async fn probe_host_network() -> HostNetworkSnapshot {
    let _ = (WINDOWS_PROBE_SCRIPT, POWERSHELL_TIMEOUT);
    empty_host_snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_tun_fake_ip_and_recommends_physical_nic() {
        let payload = json!({
            "adapters": [
                { "Name": "Mihomo", "InterfaceDescription": "Meta Tunnel", "InterfaceIndex": 55, "Status": "Up", "HardwareInterface": false, "Virtual": true },
                { "Name": "WLAN", "InterfaceDescription": "Intel Wi-Fi 6E", "InterfaceIndex": 11, "Status": "Up", "HardwareInterface": true, "Virtual": false }
            ],
            "routes": [
                { "InterfaceAlias": "Mihomo", "InterfaceIndex": 55, "DestinationPrefix": "0.0.0.0/0", "NextHop": "198.18.0.2", "RouteMetric": 0, "InterfaceMetric": 0 },
                { "InterfaceAlias": "WLAN", "InterfaceIndex": 11, "DestinationPrefix": "0.0.0.0/0", "NextHop": "192.168.4.1", "RouteMetric": 0, "InterfaceMetric": 35 }
            ],
            "ips": [
                { "InterfaceAlias": "Mihomo", "InterfaceIndex": 55, "IPAddress": "198.18.0.1" },
                { "InterfaceAlias": "WLAN", "InterfaceIndex": 11, "IPAddress": "192.168.4.148" }
            ]
        });
        let snap = parse_windows_host_network_payload(&payload);
        assert!(snap.tun_conflict.detected);
        assert!(snap.tun_conflict.fake_ip_detected);
        assert_eq!(snap.recommended_interface.as_deref(), Some("WLAN"));

        let env = evaluate_network_environment(&NetworkConfig::default(), &snap);
        assert_eq!(env.effective_outbound_interface.as_deref(), Some("WLAN"));
        assert_eq!(env.outbound_interface_source, "auto");
    }

    #[test]
    fn inspects_unix_os_network_interfaces_and_detects_utun_fake_ip() {
        let snap = inspect_os_network_interfaces(
            &[
                OsInterfaceEntry {
                    name: "lo0".into(),
                    ipv4_addresses: vec!["127.0.0.1".into()],
                    has_non_zero_mac: false,
                    internal: true,
                },
                OsInterfaceEntry {
                    name: "utun4".into(),
                    ipv4_addresses: vec!["198.18.0.1".into()],
                    has_non_zero_mac: false,
                    internal: false,
                },
                OsInterfaceEntry {
                    name: "en0".into(),
                    ipv4_addresses: vec!["192.168.1.50".into()],
                    has_non_zero_mac: true,
                    internal: false,
                },
            ],
            "darwin",
        );
        assert_eq!(snap.source, "os-network-interfaces");
        assert_eq!(snap.recommended_interface.as_deref(), Some("en0"));
        assert!(snap.tun_conflict.detected);
        assert!(snap.tun_conflict.fake_ip_detected);
        assert_eq!(snap.tun_conflict.adapter_name.as_deref(), Some("utun4"));
        assert_eq!(snap.interfaces.len(), 1);
    }
}
