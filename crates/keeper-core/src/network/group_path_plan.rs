//! 严格网络配置与 `group_path_v1` 离线路径计划编译器。
//!
//! 对齐 `src/network/strictConfig.js` 与 `src/network/groupPathPlan.js`。

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use base64::Engine;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::CoreError;

pub const GROUP_PATH_MODEL: &str = "group_path_v1";
pub const STRICT_DOH: &str = "https://1.1.1.1/dns-query#upstream";
pub const STRICT_RESOLVER_ARGUMENT: &str =
    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1";

const CODE_STRICT_UNSUPPORTED: &str = "STRICT_CONFIG_UNSUPPORTED";
const CODE_PLAN_INVALID: &str = "GROUP_PATH_PLAN_INVALID";

const COMMON_FIELDS: &[&str] = &[
    "name",
    "type",
    "server",
    "port",
    "udp",
    "tls",
    "sni",
    "servername",
    "skip-cert-verify",
    "alpn",
    "fingerprint",
    "client-fingerprint",
];

fn protocol_fields(proto: &str) -> Option<&'static [&'static str]> {
    match proto {
        "http" => Some(&["username", "password", "headers"]),
        "socks5" => Some(&["username", "password"]),
        "anytls" => Some(&[
            "password",
            "idle-session-check-interval",
            "idle-session-timeout",
            "min-idle-session",
        ]),
        "hysteria2" => Some(&["password", "obfs", "obfs-password", "up", "down"]),
        "tuic" => Some(&[
            "uuid",
            "password",
            "congestion-controller",
            "heartbeat-interval",
            "reduce-rtt",
            "request-timeout",
            "max-udp-relay-packet-size",
        ]),
        "vmess" => Some(&[
            "uuid",
            "alterId",
            "cipher",
            "network",
            "ws-opts",
            "grpc-opts",
            "packet-encoding",
            "global-padding",
            "authenticated-length",
        ]),
        "vless" => Some(&[
            "uuid",
            "flow",
            "network",
            "ws-opts",
            "grpc-opts",
            "packet-encoding",
            "reality-opts",
        ]),
        _ => None,
    }
}

fn strict_err(msg: impl Into<String>) -> CoreError {
    CoreError::new(CODE_STRICT_UNSUPPORTED, msg, false)
}

fn plan_err(msg: impl Into<String>) -> CoreError {
    CoreError::new(CODE_PLAN_INVALID, msg, false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct StrictNetworkCapabilitiesDto {
    pub platform: String,
    pub available: bool,
    pub status: String,
    pub reason: String,
    pub message: String,
}

pub fn get_strict_network_capabilities() -> StrictNetworkCapabilitiesDto {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    StrictNetworkCapabilitiesDto {
        platform: platform.into(),
        available: false,
        status: "unavailable".into(),
        reason: "M1_NOT_ACCEPTED".into(),
        message: "严格保护尚未通过专用 Windows 环境实机验收".into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrictEndpoint {
    pub address: String,
    pub port: u16,
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyCredentials {
    pub username: String,
    pub password: String,
}

pub fn new_proxy_credentials() -> ProxyCredentials {
    let mut u = [0u8; 18];
    let mut p = [0u8; 32];
    rand::rng().fill_bytes(&mut u);
    rand::rng().fill_bytes(&mut p);
    ProxyCredentials {
        username: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(u),
        password: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(p),
    }
}

pub fn validate_proxy_credentials(creds: &ProxyCredentials) -> Result<(), CoreError> {
    if creds.username.is_empty()
        || creds.password.is_empty()
        || creds
            .username
            .chars()
            .any(|c| matches!(c, ':' | '\r' | '\n' | '\0'))
        || creds
            .password
            .chars()
            .any(|c| matches!(c, '\r' | '\n' | '\0'))
    {
        return Err(strict_err("入口必须具有非空、有效的独立凭据"));
    }
    Ok(())
}

fn validate_port_num(value: Option<&Value>, label: &str) -> Result<u16, CoreError> {
    let Some(n) = value.and_then(Value::as_u64) else {
        return Err(strict_err(format!("{label} 无效")));
    };
    if !(1..=65535).contains(&n) {
        return Err(strict_err(format!("{label} 无效")));
    }
    Ok(n as u16)
}

fn validate_only_keys(
    obj: &Map<String, Value>,
    allowed: &[&str],
    label: &str,
) -> Result<(), CoreError> {
    let extra: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !extra.is_empty() {
        return Err(strict_err(format!(
            "{label} 含未经验证的字段：{}",
            extra.join(", ")
        )));
    }
    Ok(())
}

fn validate_headers(value: &Value) -> Result<(), CoreError> {
    let Some(obj) = value.as_object() else {
        return Err(strict_err("传输 headers 必须是对象"));
    };
    for (k, v) in obj {
        let key_ok = !k.is_empty()
            && k.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                            | b'-'
                    )
            });
        let val_ok = v
            .as_str()
            .is_some_and(|s| !s.chars().any(|c| matches!(c, '\r' | '\n' | '\0')));
        if !key_ok || !val_ok {
            return Err(strict_err("传输 headers 无效"));
        }
    }
    Ok(())
}

pub fn normalize_strict_upstream(
    raw: &Value,
    approved_address: &str,
) -> Result<(Value, StrictEndpoint), CoreError> {
    let Some(obj) = raw.as_object() else {
        return Err(strict_err("节点 必须是对象"));
    };
    let node_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(extra_fields) = protocol_fields(node_type) else {
        return Err(strict_err("此节点协议尚未适配严格模式"));
    };
    let mut allowed: Vec<&str> = COMMON_FIELDS.to_vec();
    allowed.extend_from_slice(extra_fields);
    validate_only_keys(obj, &allowed, "节点")?;

    if let Some(skip) = obj.get("skip-cert-verify") {
        if skip != &Value::Bool(false) {
            return Err(strict_err(
                "严格模式不允许跳过上游证书校验；skip-cert-verify 只能为 false 或省略",
            ));
        }
    }
    if approved_address.contains('%') || approved_address.parse::<IpAddr>().is_err() {
        return Err(strict_err("必须提供已批准的数值上游地址"));
    }
    let Some(server) = obj.get("server").and_then(Value::as_str) else {
        return Err(strict_err("节点服务器无效"));
    };
    if server.is_empty()
        || server
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '\0' | '/' | '@' | '?' | '#' | '\\'))
    {
        return Err(strict_err("节点服务器无效"));
    }
    let port = validate_port_num(obj.get("port"), "节点端口")?;

    if let Some(net) = obj.get("network") {
        let ok = net
            .as_str()
            .is_some_and(|s| matches!(s, "tcp" | "ws" | "grpc"));
        if !ok {
            return Err(strict_err(
                "此传输尚未证明端点集合；包括 XHTTP 在内的未验证传输不能启用严格模式",
            ));
        }
    }
    if let Some(ws) = obj.get("ws-opts") {
        let Some(ws_obj) = ws.as_object() else {
            return Err(strict_err("ws-opts 必须是对象"));
        };
        validate_only_keys(
            ws_obj,
            &[
                "path",
                "headers",
                "max-early-data",
                "early-data-header-name",
            ],
            "ws-opts",
        )?;
        if let Some(headers) = ws_obj.get("headers") {
            validate_headers(headers)?;
        }
    }
    if let Some(headers) = obj.get("headers") {
        validate_headers(headers)?;
    }
    for field in ["sni", "servername"] {
        if let Some(val) = obj.get(field) {
            let valid = val.as_str().is_some_and(|s| {
                !s.is_empty()
                    && !s.chars().any(|c| {
                        c.is_whitespace() || matches!(c, '\0' | '/' | '@' | '?' | '#' | '\\')
                    })
            });
            if !valid {
                return Err(strict_err("TLS 服务器名称无效"));
            }
        }
    }
    if let Some(grpc) = obj.get("grpc-opts") {
        let Some(g_obj) = grpc.as_object() else {
            return Err(strict_err("grpc-opts 必须是对象"));
        };
        validate_only_keys(g_obj, &["grpc-service-name"], "grpc-opts")?;
    }
    if let Some(reality) = obj.get("reality-opts") {
        let Some(r_obj) = reality.as_object() else {
            return Err(strict_err("reality-opts 必须是对象"));
        };
        validate_only_keys(r_obj, &["public-key", "short-id"], "reality-opts")?;
    }

    let mut upstream = obj.clone();
    let original_host = server.trim_matches(['[', ']']).to_string();
    let inherent_tls = matches!(node_type, "anytls" | "hysteria2" | "tuic");
    if obj.get("tls").and_then(Value::as_bool) == Some(true)
        || inherent_tls
        || obj.get("reality-opts").is_some()
    {
        let field = if matches!(node_type, "vmess" | "vless") {
            "servername"
        } else {
            "sni"
        };
        let empty = upstream
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
        if empty {
            upstream.insert(field.into(), Value::String(original_host.clone()));
        }
    }
    if obj.get("network").and_then(Value::as_str) == Some("ws") {
        let ws_entry = upstream
            .entry("ws-opts")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(ws_map) = ws_entry.as_object_mut() {
            let headers_entry = ws_map
                .entry("headers")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(headers_map) = headers_entry.as_object_mut() {
                let has_host = headers_map.keys().any(|k| k.eq_ignore_ascii_case("host"));
                if !has_host {
                    headers_map.insert("Host".into(), Value::String(original_host));
                }
            }
        }
    }

    upstream.insert("udp".into(), Value::Bool(false));
    upstream.insert("name".into(), Value::String("upstream".into()));
    upstream.insert("server".into(), Value::String(approved_address.to_string()));

    let protocol = if matches!(node_type, "hysteria2" | "tuic") {
        "udp"
    } else {
        "tcp"
    };
    Ok((
        Value::Object(upstream),
        StrictEndpoint {
            address: approved_address.to_string(),
            port,
            protocol: protocol.into(),
        },
    ))
}

pub fn build_strict_proxy_config(
    raw: &Value,
    approved_address: &str,
    listener_port: u16,
    credentials: &ProxyCredentials,
) -> Result<(StrictEndpoint, Value), CoreError> {
    if listener_port == 0 {
        return Err(strict_err("入口端口 无效"));
    }
    validate_proxy_credentials(credentials)?;
    let (upstream, endpoint) = normalize_strict_upstream(raw, approved_address)?;
    let config = json!({
        "mixed-port": 0,
        "allow-lan": false,
        "mode": "rule",
        "log-level": "warning",
        "ipv6": true,
        "dns": {
            "enable": true,
            "enhanced-mode": "redir-host",
            "prefer-h3": false,
            "use-hosts": false,
            "use-system-hosts": false,
            "nameserver": [STRICT_DOH],
            "fallback": []
        },
        "proxies": [upstream],
        "listeners": [{
            "name": "strict",
            "type": "http",
            "listen": "127.0.0.1",
            "port": listener_port,
            "proxy": "upstream",
            "users": [{
                "username": credentials.username,
                "password": credentials.password
            }]
        }],
        "rules": ["MATCH,REJECT"]
    });
    Ok((endpoint, config))
}

pub fn strict_browser_arguments(proxy_port: u16) -> Result<Vec<String>, CoreError> {
    if proxy_port == 0 {
        return Err(strict_err("入口端口 无效"));
    }
    Ok(vec![
        format!("--proxy-server=http://127.0.0.1:{proxy_port}"),
        STRICT_RESOLVER_ARGUMENT.to_string(),
        "--proxy-bypass-list=<-loopback>".to_string(),
    ])
}

// -----------------------------------------------------------------------------
// group_path_v1 离线路径计划编译器（groupPathPlan.js）
// -----------------------------------------------------------------------------

fn sha256_json(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn check_allowed_keys<'a>(
    value: &'a Value,
    allowed: &[&str],
    label: &str,
) -> Result<&'a Map<String, Value>, CoreError> {
    let Some(obj) = value.as_object() else {
        return Err(plan_err(format!("{label} 结构无效或含未知字段")));
    };
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(plan_err(format!("{label} 结构无效或含未知字段")));
    }
    Ok(obj)
}

fn check_regex<'a>(
    value: Option<&'a Value>,
    re: &Regex,
    label: &str,
) -> Result<&'a str, CoreError> {
    let Some(s) = value.and_then(Value::as_str) else {
        return Err(plan_err(format!("{label} 无效")));
    };
    if !re.is_match(s) {
        return Err(plan_err(format!("{label} 无效")));
    }
    Ok(s)
}

fn check_u64_range(
    value: Option<&Value>,
    min: u64,
    max: u64,
    label: &str,
) -> Result<u64, CoreError> {
    let Some(v) = value.and_then(Value::as_u64) else {
        return Err(plan_err(format!("{label} 无效")));
    };
    if v < min || v > max {
        return Err(plan_err(format!("{label} 无效")));
    }
    Ok(v)
}

fn validate_win_segments(value: &str) -> Result<Vec<&str>, CoreError> {
    if value.is_empty()
        || value.chars().any(|c| {
            (c as u32) < 0x20
                || c as u32 == 0x7f
                || matches!(c, '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '~')
        })
    {
        return Err(plan_err("路径格式无效"));
    }
    let device_re = Regex::new(r"(?i)^(?:con|prn|aux|nul|com[0-9]|lpt[0-9])(?:\.|$)").unwrap();
    let parts: Vec<&str> = value.split('\\').collect();
    for part in &parts {
        if part.is_empty()
            || *part == "."
            || *part == ".."
            || part.ends_with([' ', '.'])
            || device_re.is_match(part)
        {
            return Err(plan_err("路径包含空段、别名或保留名称"));
        }
    }
    Ok(parts)
}

fn validate_root_path(value: Option<&Value>) -> Result<&str, CoreError> {
    let Some(s) = value.and_then(Value::as_str) else {
        return Err(plan_err("程序根目录必须使用规范的本地盘符绝对路径"));
    };
    let bytes = s.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_uppercase() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err(plan_err("程序根目录必须使用规范的本地盘符绝对路径"));
    }
    validate_win_segments(&s[3..])?;
    Ok(s)
}

fn validate_user_sid(value: Option<&Value>) -> Result<&str, CoreError> {
    let sid_re = Regex::new(r"^S-1-[0-9]+(?:-[0-9]+){1,15}$").unwrap();
    let s = check_regex(value, &sid_re, "用户 SID")?;
    for (idx, part) in s[4..].split('-').enumerate() {
        let Ok(num) = part.parse::<u64>() else {
            return Err(plan_err("用户 SID 无效"));
        };
        if num.to_string() != part {
            return Err(plan_err("用户 SID 无效"));
        }
        let max = if idx == 0 {
            281_474_976_710_655u64
        } else {
            u32::MAX as u64
        };
        if num > max {
            return Err(plan_err("用户 SID 无效"));
        }
    }
    Ok(s)
}

fn win_join(parts: &[&str]) -> String {
    parts.join("\\")
}

/// 离线编译 `group_path_v1` 隔离计划（无磁盘/网络/进程副作用，不颁发启动授权）。
pub fn compile_group_path_plan(input: &Value) -> Result<Value, CoreError> {
    let uuid_re =
        Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap();
    let sha256_re = Regex::new(r"^[0-9a-f]{64}$").unwrap();
    let ver_re = Regex::new(r"^\d+\.\d+\.\d+\.\d+$").unwrap();
    let group_id_re = Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").unwrap();
    let account_id_re = Regex::new(r"^[a-zA-Z0-9_-]{1,128}$").unwrap();
    let run_token_re =
        Regex::new(r"^run-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap();

    let root_obj = check_allowed_keys(
        input,
        &[
            "isolationModel",
            "installationId",
            "programRoot",
            "registrations",
            "controllers",
        ],
        "计划",
    )?;
    if root_obj.get("isolationModel").and_then(Value::as_str) != Some(GROUP_PATH_MODEL) {
        return Err(plan_err(
            "必须显式指定 group_path_v1；不接受旧策略或自动降级",
        ));
    }
    let installation_id = check_regex(root_obj.get("installationId"), &uuid_re, "安装 ID")?;
    let program_root = validate_root_path(root_obj.get("programRoot"))?;
    let Some(registrations) = root_obj.get("registrations").and_then(Value::as_array) else {
        return Err(plan_err("分组登记不能为空"));
    };
    if registrations.is_empty() {
        return Err(plan_err("分组登记不能为空"));
    }

    let mut identities = HashSet::new();
    let mut reserved_ports: HashSet<u16> = HashSet::new();
    let mut groups: Vec<Value> = Vec::with_capacity(registrations.len());
    let mut protected_programs: HashSet<String> = HashSet::new();

    for reg in registrations {
        let reg_obj = check_allowed_keys(
            reg,
            &[
                "userSid",
                "dataDirectoryId",
                "groupId",
                "chrome",
                "proxies",
                "browserRuns",
            ],
            "分组登记",
        )?;
        let sid = validate_user_sid(reg_obj.get("userSid"))?;
        let data_dir_id = check_regex(reg_obj.get("dataDirectoryId"), &uuid_re, "数据目录登记 ID")?;
        let group_id = check_regex(reg_obj.get("groupId"), &group_id_re, "不可变分组 ID")?;
        validate_win_segments(group_id)?;

        let identity = json!({
            "userSid": sid,
            "dataDirectoryId": data_dir_id,
            "groupId": group_id,
        });
        let key = sha256_json(&identity);
        if !identities.insert(key.clone()) {
            return Err(plan_err("同一用户/数据目录/分组重复登记"));
        }
        let owner_key = sha256_json(&json!([sid, data_dir_id]));
        let group_root = win_join(&[program_root, installation_id, &owner_key, group_id]);
        let chrome_dir = win_join(&[&group_root, "chrome", "active"]);
        let chrome_path = win_join(&[&chrome_dir, "chrome.exe"]);

        // 校验 Chrome 文件清单
        let chrome_obj = check_allowed_keys(
            reg_obj
                .get("chrome")
                .ok_or_else(|| plan_err("Chrome 清单无效"))?,
            &["version", "files"],
            "Chrome 清单",
        )?;
        let chrome_version = check_regex(chrome_obj.get("version"), &ver_re, "Chrome 版本")?;
        let Some(files_in) = chrome_obj.get("files").and_then(Value::as_array) else {
            return Err(plan_err("Chrome 文件清单无效"));
        };
        if files_in.is_empty() || files_in.len() > 100_000 {
            return Err(plan_err("Chrome 文件清单无效"));
        }

        let mut seen_files = HashSet::new();
        let mut total_bytes: u64 = 0;
        let max_safe_int: u64 = 9_007_199_254_740_991;
        let mut files: Vec<Value> = Vec::with_capacity(files_in.len());
        let mut executable_paths: Vec<String> = Vec::new();

        for file in files_in {
            let f_obj = check_allowed_keys(
                file,
                &["relativePath", "sizeBytes", "sha256"],
                "Chrome 文件",
            )?;
            let rel = f_obj
                .get("relativePath")
                .and_then(Value::as_str)
                .ok_or_else(|| plan_err("路径格式无效"))?;
            validate_win_segments(rel)?;
            let lower = rel.to_ascii_lowercase();
            if !seen_files.insert(lower.clone()) {
                return Err(plan_err("Chrome 文件路径重复"));
            }
            let sha = check_regex(f_obj.get("sha256"), &sha256_re, "文件 SHA-256")?;
            let size = check_u64_range(f_obj.get("sizeBytes"), 0, max_safe_int, "文件大小")?;
            total_bytes = total_bytes
                .checked_add(size)
                .filter(|&sum| sum <= max_safe_int)
                .ok_or_else(|| plan_err("Chrome 文件总量溢出"))?;
            let full_path = win_join(&[&chrome_dir, rel]);
            if lower.ends_with(".exe") {
                executable_paths.push(full_path.clone());
            }
            files.push(json!({
                "relativePath": rel,
                "sizeBytes": size,
                "sha256": sha,
                "path": full_path,
            }));
        }

        for lower in &seen_files {
            let mut cur = lower.as_str();
            while let Some((parent, _)) = cur.rsplit_once('\\') {
                if seen_files.contains(parent) {
                    return Err(plan_err("Chrome 文件与目录路径冲突"));
                }
                cur = parent;
            }
        }
        if !seen_files.contains("chrome.exe") || executable_paths.len() > 256 {
            return Err(plan_err("Chrome 主程序缺失或程序清单超限"));
        }
        files.sort_by(|a, b| {
            a["relativePath"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .cmp(
                    &b["relativePath"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                )
        });
        executable_paths.sort();
        for p in &executable_paths {
            protected_programs.insert(p.to_ascii_lowercase());
        }
        let inv_entries: Vec<Value> = files
            .iter()
            .map(|f| {
                json!({
                    "relativePath": f["relativePath"],
                    "sizeBytes": f["sizeBytes"],
                    "sha256": f["sha256"],
                })
            })
            .collect();
        let inventory_hash = sha256_json(&json!([chrome_version, inv_entries]));

        // 校验代理代次（1 个 active，最多 1 个 candidate）
        let Some(proxies_in) = reg_obj.get("proxies").and_then(Value::as_array) else {
            return Err(plan_err("每组必须有一个活动代理，最多一个候选代理"));
        };
        if proxies_in.is_empty() || proxies_in.len() > 2 {
            return Err(plan_err("每组必须有一个活动代理，最多一个候选代理"));
        }
        let mut roles = HashSet::new();
        let mut compiled_proxies: Vec<(u64, String, u16, Value)> = Vec::new();
        for proxy in proxies_in {
            let p_obj = check_allowed_keys(
                proxy,
                &[
                    "generation",
                    "role",
                    "listenerPort",
                    "raw",
                    "approvedAddress",
                    "sha256",
                ],
                "代理代次",
            )?;
            let role = p_obj.get("role").and_then(Value::as_str).unwrap_or("");
            if !matches!(role, "active" | "candidate") || !roles.insert(role.to_string()) {
                return Err(plan_err("代理角色重复或无效"));
            }
            let generation = check_u64_range(p_obj.get("generation"), 1, max_safe_int, "配置代次")?;
            let listener_port =
                check_u64_range(p_obj.get("listenerPort"), 1024, 65535, "入口端口")? as u16;
            if !reserved_ports.insert(listener_port) {
                return Err(plan_err("入口端口跨组或跨代次冲突"));
            }
            let sha = check_regex(p_obj.get("sha256"), &sha256_re, "mihomo SHA-256")?;
            let approved = p_obj
                .get("approvedAddress")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_proxy = p_obj.get("raw").unwrap_or(&Value::Null);
            let (upstream, endpoint) = normalize_strict_upstream(raw_proxy, approved)?;
            let gen_str = generation.to_string();
            let proxy_path = win_join(&[&group_root, "mihomo", &gen_str, "mihomo.exe"]);
            protected_programs.insert(proxy_path.to_ascii_lowercase());
            let listener =
                json!({ "address": "127.0.0.1", "port": listener_port, "protocol": "tcp" });
            let client = json!({ "path": chrome_path, "userSid": sid });
            let is_active = role == "active";
            let config_draft = json!({
                "mixed-port": 0,
                "allow-lan": false,
                "mode": "rule",
                "log-level": "warning",
                "ipv6": true,
                "dns": {
                    "enable": true,
                    "enhanced-mode": "redir-host",
                    "prefer-h3": false,
                    "use-hosts": false,
                    "use-system-hosts": false,
                    "nameserver": [STRICT_DOH],
                    "fallback": []
                },
                "proxies": [upstream],
                "listeners": [{
                    "name": "strict",
                    "type": "http",
                    "listen": "127.0.0.1",
                    "port": listener_port,
                    "proxy": "upstream",
                    "users": []
                }],
                "rules": ["MATCH,REJECT"]
            });
            let proxy_val = json!({
                "generation": generation,
                "role": role,
                "proxyPath": proxy_path,
                "sha256": sha,
                "listener": listener,
                "endpoint": endpoint,
                "userDataRelativeConfigPath": win_join(&["network", GROUP_PATH_MODEL, group_id, &gen_str, "config.yaml"]),
                "proxyConfigDraft": config_draft,
                "policyIntent": {
                    "browserOutbound": {
                        "defaultAction": "block",
                        "applications": executable_paths,
                        "allow": if is_active { json!([{ "path": chrome_path, "userSid": sid, "endpoint": listener }]) } else { json!([]) }
                    },
                    "entryClients": {
                        "defaultAction": "block",
                        "listener": listener,
                        "requireAliasCoverage": ["ipv4-loopback", "ipv6", "ipv4-mapped"],
                        "allow": if is_active { json!([client]) } else { json!([]) }
                    },
                    "listenerOwner": {
                        "defaultAction": "block",
                        "applications": [proxy_path],
                        "reservedListener": listener,
                        "allow": [{ "path": proxy_path, "userSid": sid, "endpoint": listener }],
                        "wildcardBindAllowed": false
                    },
                    "proxyOutbound": {
                        "defaultAction": "block",
                        "applications": [proxy_path],
                        "allow": if is_active { json!([{ "path": proxy_path, "userSid": sid, "endpoint": endpoint }]) } else { json!([]) }
                    }
                }
            });
            compiled_proxies.push((generation, role.to_string(), listener_port, proxy_val));
        }
        compiled_proxies.sort_by_key(|(g, _, _, _)| *g);
        let active_entry = compiled_proxies.iter().find(|(_, r, _, _)| r == "active");
        let candidate_entry = compiled_proxies
            .iter()
            .find(|(_, r, _, _)| r == "candidate");
        let Some((active_gen, _, active_port, _)) = active_entry else {
            return Err(plan_err("候选代次必须晚于活动代次"));
        };
        if let Some((cand_gen, _, _, _)) = candidate_entry {
            if cand_gen <= active_gen {
                return Err(plan_err("候选代次必须晚于活动代次"));
            }
        }
        let browser_args = strict_browser_arguments(*active_port)?;
        let proxy_values: Vec<Value> = compiled_proxies.into_iter().map(|(_, _, _, v)| v).collect();

        groups.push(json!({
            "key": key,
            "identity": identity,
            "groupRoot": group_root,
            "chromePath": chrome_path,
            "chrome": {
                "version": chrome_version,
                "totalBytes": total_bytes,
                "files": files,
                "inventoryHash": inventory_hash,
                "executablePaths": executable_paths,
            },
            "proxies": proxy_values,
            "browserArgumentsDraft": browser_args,
            "browserRuns": [],
        }));
    }

    // 校验控制程序登记
    let controller_inputs = match root_obj.get("controllers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        _ => return Err(plan_err("控制程序登记必须是数组")),
    };
    let mut controllers: HashMap<String, Value> = HashMap::new();
    let mut program_hashes: HashMap<String, String> = HashMap::new();
    for ctrl in &controller_inputs {
        let c_obj = check_allowed_keys(
            ctrl,
            &["userSid", "dataDirectoryId", "path", "sha256"],
            "控制程序登记",
        )?;
        let sid = validate_user_sid(c_obj.get("userSid"))?;
        let data_dir_id = check_regex(
            c_obj.get("dataDirectoryId"),
            &uuid_re,
            "控制程序数据目录 ID",
        )?;
        let key = sha256_json(&json!([sid, data_dir_id]));
        if controllers.contains_key(&key) {
            return Err(plan_err("同一用户和数据目录只能登记一个控制程序"));
        }
        let path_str = validate_root_path(c_obj.get("path"))?;
        let lower_path = path_str.to_ascii_lowercase();
        if !lower_path.ends_with(".exe") {
            return Err(plan_err("控制程序必须是 exe"));
        }
        let sha = check_regex(c_obj.get("sha256"), &sha256_re, "控制程序 SHA-256")?;
        if protected_programs.contains(&lower_path) {
            return Err(plan_err("控制程序不能复用浏览器或代理程序路径"));
        }
        if let Some(prev) = program_hashes.get(&lower_path) {
            if prev != sha {
                return Err(plan_err("同一路径的控制程序哈希冲突"));
            }
        } else {
            program_hashes.insert(lower_path, sha.to_string());
        }
        controllers.insert(
            key.clone(),
            json!({
                "key": key,
                "userSid": sid,
                "dataDirectoryId": data_dir_id,
                "path": path_str,
                "sha256": sha,
            }),
        );
    }

    // 校验每个分组内的 browserRuns
    let mut accounts = HashSet::new();
    let mut run_tokens = HashSet::new();
    let mut run_counts: HashMap<String, usize> = HashMap::new();
    for (idx, group) in groups.iter_mut().enumerate() {
        let raw_runs = match registrations[idx].get("browserRuns") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => arr.clone(),
            _ => return Err(plan_err("浏览器运行登记必须是数组")),
        };
        let sid = group["identity"]["userSid"].as_str().unwrap_or("");
        let data_dir_id = group["identity"]["dataDirectoryId"].as_str().unwrap_or("");
        let ctrl_key = sha256_json(&json!([sid, data_dir_id]));
        let base_args: Vec<String> = group["browserArgumentsDraft"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let mut compiled_runs = Vec::with_capacity(raw_runs.len());
        for run in &raw_runs {
            let r_obj = check_allowed_keys(
                run,
                &["accountId", "runToken", "debugPort"],
                "浏览器运行登记",
            )?;
            let account_id = check_regex(r_obj.get("accountId"), &account_id_re, "账号 ID")?;
            let run_token = check_regex(r_obj.get("runToken"), &run_token_re, "运行 token")?;
            let debug_port =
                check_u64_range(r_obj.get("debugPort"), 1024, 65535, "CDP 端口")? as u16;
            if !controllers.contains_key(&ctrl_key) {
                return Err(plan_err("浏览器运行缺少所属用户和数据目录的控制程序登记"));
            }
            let acc_key = sha256_json(&json!([ctrl_key, account_id]));
            if !accounts.insert(acc_key) || !run_tokens.insert(run_token.to_string()) {
                return Err(plan_err("账号或运行 token 重复登记"));
            }
            if !reserved_ports.insert(debug_port) {
                return Err(plan_err("CDP 端口与代理入口或其它运行冲突"));
            }
            let count = run_counts.entry(ctrl_key.clone()).or_insert(0);
            *count += 1;
            if *count > 4 {
                return Err(plan_err("同一用户和数据目录最多登记四个浏览器运行"));
            }
            let mut args = base_args.clone();
            args.push("--remote-debugging-address=127.0.0.1".into());
            args.push(format!("--remote-debugging-port={debug_port}"));
            compiled_runs.push(json!({
                "accountId": account_id,
                "runToken": run_token,
                "controllerKey": ctrl_key,
                "endpoint": { "address": "127.0.0.1", "port": debug_port, "protocol": "tcp" },
                "browserArgumentsDraft": args,
            }));
        }
        compiled_runs.sort_by(|a, b| {
            a["runToken"]
                .as_str()
                .unwrap_or("")
                .cmp(b["runToken"].as_str().unwrap_or(""))
        });
        group["browserRuns"] = Value::Array(compiled_runs);
    }

    let mut ctrl_list: Vec<Value> = controllers.into_values().collect();
    ctrl_list.sort_by(|a, b| {
        a["key"]
            .as_str()
            .unwrap_or("")
            .cmp(b["key"].as_str().unwrap_or(""))
    });

    Ok(json!({
        "isolationModel": GROUP_PATH_MODEL,
        "kind": "offline_group_path_plan",
        "launchAuthorization": "not_issued",
        "installationId": installation_id,
        "programRoot": program_root,
        "groups": groups,
        "controllers": ctrl_list,
        "pendingChecks": [
            "complete_resource_registry",
            "caller_and_session_identity",
            "filesystem_links_acl_signatures_hashes",
            "disk_peak_and_update_layout",
            "port_inventory_and_reservation",
            "persistent_wfp_four_boundaries",
            "profile_lock_and_migration",
            "job_and_listener_ownership",
            "dynamic_wfp_commit",
            "cdp_initialization",
            "M1_ACCEPTANCE"
        ]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input() -> Value {
        let hash = "a".repeat(64);
        let sid = "S-1-5-21-100-200-300-1001";
        let dir_id = "00000000-0000-4000-8000-000000000002";
        json!({
            "isolationModel": GROUP_PATH_MODEL,
            "installationId": "00000000-0000-4000-8000-000000000001",
            "programRoot": r"C:\Program Files\GptAccountKeeper\runtimes",
            "controllers": [{
                "userSid": sid,
                "dataDirectoryId": dir_id,
                "path": r"C:\Keeper\keeper-app.exe",
                "sha256": hash
            }],
            "registrations": [{
                "userSid": sid,
                "dataDirectoryId": dir_id,
                "groupId": "grp_a",
                "chrome": {
                    "version": "155.0.8059.40",
                    "files": [
                        { "relativePath": "chrome.exe", "sizeBytes": 100, "sha256": hash },
                        { "relativePath": r"155.0.8059.40\chrome_crashpad_handler.exe", "sizeBytes": 300, "sha256": hash }
                    ]
                },
                "proxies": [{
                    "generation": 1,
                    "role": "active",
                    "listenerPort": 23001,
                    "sha256": hash,
                    "approvedAddress": "192.0.2.10",
                    "raw": {
                        "type": "vmess",
                        "server": "node.example",
                        "port": 443,
                        "tls": true,
                        "uuid": "test",
                        "network": "ws",
                        "ws-opts": { "path": "/ws" }
                    }
                }],
                "browserRuns": [{
                    "accountId": "acc_1",
                    "runToken": "run-00000000-0000-4000-8000-000000000001",
                    "debugPort": 24001
                }]
            }]
        })
    }

    #[test]
    fn compiles_group_path_plan_and_enforces_boundaries_and_conflicts() {
        let plan = compile_group_path_plan(&sample_input()).unwrap();
        assert_eq!(plan["launchAuthorization"], "not_issued");
        assert_eq!(
            plan["groups"][0]["proxies"][0]["proxyConfigDraft"]["proxies"][0]["servername"],
            "node.example"
        );
        assert_eq!(
            plan["groups"][0]["proxies"][0]["proxyConfigDraft"]["proxies"][0]["ws-opts"]["headers"]
                ["Host"],
            "node.example"
        );
        assert_eq!(
            plan["groups"][0]["browserRuns"][0]["endpoint"]["port"],
            24001
        );

        // 拒绝跳过证书校验与非法路径遍历
        let mut bad_cert = sample_input();
        bad_cert["registrations"][0]["proxies"][0]["raw"]["skip-cert-verify"] = json!(true);
        assert_eq!(
            compile_group_path_plan(&bad_cert).unwrap_err().code,
            CODE_STRICT_UNSUPPORTED
        );

        let mut bad_root = sample_input();
        bad_root["programRoot"] = json!(r"C:\a\..\lab");
        assert_eq!(
            compile_group_path_plan(&bad_root).unwrap_err().code,
            CODE_PLAN_INVALID
        );

        assert!(!get_strict_network_capabilities().available);
    }
}
